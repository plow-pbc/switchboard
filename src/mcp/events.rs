//! MCP Events in bare mode: `message.received` on a push stream, which polls
//! each joined chat's history every few seconds, so it needs no listener.
//! Nothing is replayed: the agent reads what it missed with `history`.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::error::Code;
use crate::mcp::{INVALID_PARAMS, RpcError, rpc_error};
use crate::provider::{Message, Page, Provider, instant};
use crate::tools::Tools;

pub const EXTENSION: &str = "io.modelcontextprotocol/events";

const MESSAGE_RECEIVED: &str = "message.received";

const DESCRIPTION: &str =
    "A new incoming message in a joined chat (ids only); read it with history.";
const POLL: Duration = Duration::from_secs(5);
/// The longest a stream stays silent.
const HEARTBEAT_MS: u64 = 30_000;
/// The most messages one poll reads from a chat; the rest wait.
const PER_POLL: usize = 50;

const NOT_FOUND: i64 = -32023;
const RESOURCE_EXHAUSTED: i64 = -32025;

/// The `events/list` result: no events without a chat service.
pub fn list<S: Provider>(tools: &Tools<S>) -> Value {
    if !has_service(tools) {
        return json!({"events": []});
    }
    let string = json!({"type": "string"});
    let fields = json!({"provider": string, "chat_id": string, "message_id": string,
        "from": string, "sent": {"type": "string", "format": "date-time"}});
    json!({"events": [{
        "name": MESSAGE_RECEIVED,
        "description": DESCRIPTION,
        "delivery": ["push"],
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
        "payloadSchema": {"type": "object", "properties": fields,
            "required": ["provider", "chat_id", "message_id", "from", "sent"]},
    }]})
}

/// Board isn't polled: each poll would run its CLI for every joined chat.
fn has_service<S: Provider>(tools: &Tools<S>) -> bool {
    tools.provider() != "board" && tools.config().providers().contains(&tools.provider())
}

/// A session's hold on its folder's receiver lock, tried once and kept for
/// the session's life: `None` if another process held it.
pub type Receiver = OnceCell<Option<io::Result<File>>>;

/// Run the push stream that the `events/stream` request `id` opened,
/// sending its notifications on `replies`, until the server drops it. Only
/// one stream is open at a time, tracked by `streaming`, and only while
/// this session is the folder's `receiver`. Returns only the error that
/// refuses a stream.
pub async fn stream<S: Provider>(
    tools: &Tools<S>,
    streaming: &Cell<bool>,
    receiver: &Receiver,
    id: &Value,
    params: &Value,
    replies: &UnboundedSender<Value>,
) -> RpcError {
    if params["name"] != MESSAGE_RECEIVED || !has_service(tools) {
        let name = params["name"].as_str().unwrap_or_default();
        let mut error = rpc_error(NOT_FOUND, format!("Unknown event {name}."));
        error["data"] = json!({"kind": "event"});
        return error;
    }
    let arguments = &params["arguments"];
    if !(arguments.is_null() || *arguments == json!({})) {
        return rpc_error(INVALID_PARAMS, "message.received takes no arguments.");
    }
    if streaming.get() {
        let mut error = rpc_error(RESOURCE_EXHAUSTED, "Only one events stream at a time.");
        error["data"] = json!({"limit": "subscriptions", "max": 1});
        return error;
    }
    let path = tools.config().path();
    if receiver
        .get_or_init(|| crate::session::receiver_lock(path))
        .is_none()
    {
        let message =
            "Another switchboard session in this folder receives its messages: poll with history.";
        return rpc_error(RESOURCE_EXHAUSTED, message);
    }
    streaming.set(true);
    let _open = Open(streaming);

    let notify = |method: &str, mut params: Value| {
        params["_meta"] = json!({"io.modelcontextprotocol/subscriptionId": id});
        let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
        replies.send(notification).ok();
    };
    let provider = tools.provider();
    // The first poll only finds where each chat ends.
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
            // Delivery's rule, checked now since the chat may have been left
            // while history was read.
            let since = tools.joined().since(&chat_id);
            let since_join = since.is_some_and(|at| instant(&message.sent) >= instant(&at));
            if message.from == "me" || !since_join {
                continue;
            }
            // A message id is unique only within its chat.
            let event = json!({
                "eventId": format!("{provider}:{chat_id}:{}", message.id),
                "name": MESSAGE_RECEIVED,
                "timestamp": message.sent,
                "data": {"provider": provider, "chat_id": chat_id, "message_id": message.id,
                    "from": message.from, "sent": message.sent},
                "cursor": null,
            });
            notify("notifications/events/event", event);
            last_sent = Instant::now();
        }
        if last_sent.elapsed() >= Duration::from_millis(HEARTBEAT_MS) {
            notify("notifications/events/heartbeat", json!({"cursor": null}));
            last_sent = Instant::now();
        }
    }
}

/// Marks the stream closed when it is dropped, which is how one ends.
struct Open<'a>(&'a Cell<bool>);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// The messages that arrived in joined chats since the newest one seen in
/// each (by chat id in `newest`), oldest first.
async fn new_messages<S: Provider>(
    tools: &Tools<S>,
    newest: &mut HashMap<String, String>,
) -> Vec<(String, Message)> {
    let joined = tools.joined().saved();
    newest.retain(|chat_id, _| joined.contains(chat_id));
    let mut found = Vec::new();
    for chat_id in joined {
        let service = tools.service();
        let latest = Page {
            limit: PER_POLL,
            cursor: None,
        };
        let read = match newest.get(&chat_id) {
            Some(last) => service.history_after(&chat_id, last, PER_POLL).await,
            // Newly joined: the latest page, trimmed to the join when sent.
            None => service
                .history(&chat_id, latest)
                .await
                .map(|page| page.items),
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
        found.extend(messages.into_iter().map(|m| (chat_id.clone(), m)));
    }
    found.sort_by_key(|(_, message)| instant(&message.sent));
    found
}
