//! MCP Events in bare mode: one event type, `message.received`, delivered on
//! a push stream (an `events/stream` request).
//!
//! The stream polls. Every few seconds it reads each joined chat's messages
//! newer than the newest one it has seen, so it needs no listener and leaves
//! nothing behind when it ends. Nothing is replayed: a message that arrives
//! while no stream is open is read with `history`.

use std::cell::Cell;
use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::chat::{ChatService, Message, Page, instant};
use crate::error::Code;
use crate::mcp::{INVALID_PARAMS, RpcError};
use crate::tools::Tools;

/// The extension's name in capabilities.
pub const EXTENSION: &str = "io.modelcontextprotocol/events";

/// The one event type.
const MESSAGE_RECEIVED: &str = "message.received";

/// What a client is told the event is.
const DESCRIPTION: &str =
    "A new incoming message in a joined chat (ids only); read it with history.";

/// How often an open stream reads the joined chats.
const POLL: Duration = Duration::from_secs(5);
/// How long, in milliseconds, a stream stays silent before it says it is
/// still there.
const HEARTBEAT_MS: u64 = 30_000;
/// The most messages one poll reads from a chat; more wait for the next.
const PER_POLL: usize = 50;

const NOT_FOUND: i64 = -32023;
const RESOURCE_EXHAUSTED: i64 = -32025;

/// The `events/list` result: no events without a chat service.
pub fn list<S: ChatService>(tools: &Tools<S>) -> Value {
    if !has_service(tools) {
        return json!({"events": []});
    }
    let string = json!({"type": "string"});
    let payload = json!({
        "type": "object",
        "properties": {
            "provider": string, "chat_id": string, "message_id": string, "from": string,
            "sent": {"type": "string", "format": "date-time"},
        },
        "required": ["provider", "chat_id", "message_id", "from", "sent"],
    });
    json!({"events": [{
        "name": MESSAGE_RECEIVED,
        "description": DESCRIPTION,
        "delivery": ["push"],
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        "payloadSchema": payload,
    }]})
}

fn has_service<S: ChatService>(tools: &Tools<S>) -> bool {
    tools
        .config()
        .borrow()
        .providers()
        .contains(&tools.provider())
}

/// Run the push stream that the `events/stream` request `id` opened,
/// sending its notifications on `replies`, until the server drops it. Only
/// one stream is open at a time, tracked by `streaming`. Returns only the
/// error that refuses a stream.
pub async fn stream<S: ChatService>(
    tools: &Tools<S>,
    streaming: &Cell<bool>,
    id: &Value,
    params: &Value,
    replies: &UnboundedSender<Value>,
) -> RpcError {
    if params["name"] != MESSAGE_RECEIVED || !has_service(tools) {
        let name = params["name"].as_str().unwrap_or_default();
        let error = RpcError::new(NOT_FOUND, format!("Unknown event {name}."));
        return error.with_data(json!({"kind": "event"}));
    }
    let no_arguments = match &params["arguments"] {
        Value::Null => true,
        Value::Object(arguments) => arguments.is_empty(),
        _ => false,
    };
    if !no_arguments {
        return RpcError::new(
            INVALID_PARAMS,
            format!("{MESSAGE_RECEIVED} takes no arguments."),
        );
    }
    if streaming.get() {
        let error = RpcError::new(RESOURCE_EXHAUSTED, "Only one events stream at a time.");
        return error.with_data(json!({"limit": "subscriptions", "max": 1}));
    }
    let _open = Open::new(streaming);

    let notify = |method: &str, mut params: Value| {
        params["_meta"] = json!({"io.modelcontextprotocol/subscriptionId": id});
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        replies.send(notification).ok();
    };
    // The stream starts from now: the first poll only finds where each
    // joined chat ends.
    let mut newest = HashMap::new();
    new_messages(tools, &mut newest).await;
    let active = json!({"cursor": null, "truncated": false, "heartbeatMs": HEARTBEAT_MS});
    notify("notifications/events/active", active);
    let mut last_sent = Instant::now();
    let mut ticks = interval_at(Instant::now() + POLL, POLL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        for (chat_id, message) in new_messages(tools, &mut newest).await {
            if !wakes(tools, &chat_id, &message) {
                continue;
            }
            notify(
                "notifications/events/event",
                event(tools.provider(), &chat_id, &message),
            );
            last_sent = Instant::now();
        }
        if last_sent.elapsed() >= Duration::from_millis(HEARTBEAT_MS) {
            notify("notifications/events/heartbeat", json!({"cursor": null}));
            last_sent = Instant::now();
        }
    }
}

/// Marks the stream open until it is dropped, which is how a cancelled
/// stream ends.
struct Open<'a>(&'a Cell<bool>);

impl<'a> Open<'a> {
    fn new(streaming: &'a Cell<bool>) -> Open<'a> {
        streaming.set(true);
        Open(streaming)
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// The messages that arrived in joined chats since the newest one seen in
/// each (by chat id in `newest`), oldest first.
async fn new_messages<S: ChatService>(
    tools: &Tools<S>,
    newest: &mut HashMap<String, String>,
) -> Vec<(String, Message)> {
    let joined = tools
        .config()
        .borrow()
        .joined_chats(tools.provider())
        .to_vec();
    newest.retain(|chat_id, _| joined.contains(chat_id));
    let mut found = Vec::new();
    for chat_id in joined {
        let service = tools.service();
        let read = match newest.get(&chat_id) {
            Some(last) => service.history_after(&chat_id, last, PER_POLL).await,
            // A chat joined since the last poll: its latest page, which
            // `wakes` trims to what came since the join.
            None => {
                let page = Page {
                    limit: PER_POLL,
                    cursor: None,
                };
                service.history(&chat_id, page).await.map(|page| page.items)
            }
        };
        let messages = match read {
            Ok(messages) => messages,
            // The newest message seen is gone: find the end again.
            Err(error) if error.code == Code::NotFound => {
                newest.remove(&chat_id);
                continue;
            }
            // Try again on the next poll.
            Err(_) => continue,
        };
        if let Some(last) = messages.last() {
            newest.insert(chat_id.clone(), last.id.clone());
        }
        found.extend(
            messages
                .into_iter()
                .map(|message| (chat_id.clone(), message)),
        );
    }
    found.sort_by_key(|(_, message)| instant(&message.sent));
    found
}

/// Delivery's rule, checked just before the event is sent, since the chat
/// may have been left or joined again while history was read: the chat is
/// joined, and the message is from someone else, sent no earlier than the
/// join. A chat added to `switchboard.toml` by hand has no join time.
fn wakes<S: ChatService>(tools: &Tools<S>, chat_id: &str, message: &Message) -> bool {
    let config = tools.config().borrow();
    let provider = tools.provider();
    let since_join = match config.joined_at(provider, chat_id) {
        Some(joined) => instant(&message.sent) >= instant(joined),
        None => true,
    };
    config.is_joined(provider, chat_id) && message.from != "me" && since_join
}

/// One `message.received` occurrence. A message id is unique only within
/// its chat, so the event id adds the chat's.
fn event(provider: &str, chat_id: &str, message: &Message) -> Value {
    json!({
        "eventId": format!("{provider}:{chat_id}:{}", message.id),
        "name": MESSAGE_RECEIVED,
        "timestamp": message.sent,
        "data": {
            "provider": provider,
            "chat_id": chat_id,
            "message_id": message.id,
            "from": message.from,
            "sent": message.sent,
        },
        "cursor": null,
    })
}
