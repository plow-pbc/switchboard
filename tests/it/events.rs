//! MCP Events in bare mode: `message.received` on a push stream, against
//! the fake chat service, with tokio's clock paused so the stream's polls
//! and heartbeats come at once.

use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use switchboard::chat::Message;
use switchboard::config::{self, Config};
use switchboard::mcp::{Mode, serve};
use switchboard::tools::Tools;

use crate::fake::{FakeService, message};
use crate::linq_tools;
use crate::mcp::{Agent, connect, modern, with_server_in};

/// Two chats; the agent joins `chat-123` only.
fn two_chats() -> FakeService {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    service
}

/// A message sent now, after the test joined its chat.
fn from_them(id: &str) -> Message {
    Message {
        sent: config::now(),
        ..message(id, "hi")
    }
}

fn open_stream(id: &str) -> String {
    let params = modern(json!({"name": "message.received", "arguments": {}}));
    json!({"jsonrpc": "2.0", "id": id, "method": "events/stream", "params": params}).to_string()
}

fn cancel(id: &str) -> String {
    let params = json!({"requestId": id});
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params}).to_string()
}

async fn join(agent: &mut Agent, chat_id: &str) {
    let join = json!({"name": "join", "arguments": {"provider": "linq", "chat_id": chat_id}});
    let reply = agent.request("tools/call", modern(join)).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
}

/// The next notification, checked to belong to the stream `id`.
async fn notification(agent: &mut Agent, id: &str) -> Value {
    let line = agent.read().await.expect("a notification");
    assert_eq!(
        line["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], id,
        "{line}"
    );
    line
}

#[tokio::test(start_paused = true)]
async fn a_joined_chats_new_message_from_someone_else_is_an_event() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, tools| {
        join(&mut agent, "chat-123").await;
        tools.service().push("chat-123", from_them("before"));
        agent.write(&open_stream("s")).await;
        let active = notification(&mut agent, "s").await;
        assert_eq!(active["method"], "notifications/events/active");
        assert_eq!(active["params"]["heartbeatMs"], 30000);

        tools.service().push("chat-456", from_them("unjoined"));
        tools.service().push(
            "chat-123",
            Message {
                from: "me".into(),
                ..from_them("mine")
            },
        );
        tools.service().push("chat-123", from_them("new"));
        let event = notification(&mut agent, "s").await;
        assert_eq!(event["method"], "notifications/events/event");
        let params = &event["params"];
        assert_eq!(params["name"], "message.received");
        assert_eq!(params["eventId"], "linq:chat-123:new");
        assert_eq!(
            params["data"],
            json!({"provider": "linq", "chat_id": "chat-123", "message_id": "new",
                "from": "+1 555 0100", "sent": params["timestamp"]})
        );

        // Nothing else qualifies, so the next line is a heartbeat.
        let heartbeat = notification(&mut agent, "s").await;
        assert_eq!(heartbeat["method"], "notifications/events/heartbeat");
        assert_eq!(heartbeat["params"]["cursor"], Value::Null);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chat_joined_while_streaming_sends_its_new_messages() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, tools| {
        agent.write(&open_stream("s")).await;
        notification(&mut agent, "s").await;
        join(&mut agent, "chat-456").await;
        tools.service().push("chat-456", from_them("first"));
        let event = notification(&mut agent, "s").await;
        assert_eq!(event["params"]["eventId"], "linq:chat-456:first");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_stream_ends_and_another_may_open() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, tools| {
        join(&mut agent, "chat-123").await;
        agent.write(&open_stream("first")).await;
        notification(&mut agent, "first").await;
        let second = agent
            .request("events/stream", modern(json!({"name": "message.received"})))
            .await;
        assert_eq!(second["error"]["code"], -32025);

        agent.write(&cancel("first")).await;
        tools.service().push("chat-123", from_them("after-cancel"));
        agent.write(&open_stream("again")).await;
        let active = notification(&mut agent, "again").await;
        assert_eq!(active["method"], "notifications/events/active");
        // The first stream sent nothing more, and the new one started after
        // the message: the next line is the new stream's heartbeat.
        let heartbeat = notification(&mut agent, "again").await;
        assert_eq!(heartbeat["method"], "notifications/events/heartbeat");
    })
    .await;
}

#[tokio::test]
async fn a_stream_is_refused_for_an_unknown_event_or_any_argument() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, _| {
        let list = agent.request("events/list", modern(json!({}))).await;
        let events = list["result"]["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["name"], "message.received");
        assert_eq!(events[0]["delivery"], json!(["push"]));

        let unknown = agent
            .request("events/stream", modern(json!({"name": "chat.left"})))
            .await;
        assert_eq!(unknown["error"]["code"], -32023);
        let arguments = json!({"name": "message.received", "arguments": {"chat_id": "chat-123"}});
        let refused = agent.request("events/stream", modern(arguments)).await;
        assert_eq!(refused["error"]["code"], -32602);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_end_of_input_ends_an_open_stream() {
    let (mut agent, input, output) = connect();
    let tools = Rc::new(linq_tools(two_chats()));
    let client = async {
        agent.write(&open_stream("s")).await;
        notification(&mut agent, "s").await;
        agent.close().await;
        // No final reply: the output just ends.
        assert_eq!(agent.read().await, None);
    };
    let (served, ()) = tokio::join!(serve(input, output, tools, Mode::Bare, |_| {}), client);
    served.unwrap();
}

#[tokio::test]
async fn a_folder_without_a_chat_service_lists_no_events() {
    let (mut agent, input, output) = connect();
    let config = Config::load(&crate::temp_dir().join(config::FILE_NAME)).unwrap();
    let tools = Rc::new(Tools::new("linq", FakeService::new(), config));
    let client = async {
        let list = agent.request("events/list", modern(json!({}))).await;
        assert_eq!(list["result"]["events"], json!([]));
        let refused = agent
            .request("events/stream", modern(json!({"name": "message.received"})))
            .await;
        assert_eq!(refused["error"]["code"], -32023);
        agent.close().await;
    };
    let (served, ()) = tokio::join!(serve(input, output, tools, Mode::Bare, |_| {}), client);
    served.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_message_later_in_the_second_of_the_join_is_an_event() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, tools| {
        agent.write(&open_stream("s")).await;
        notification(&mut agent, "s").await;
        join(&mut agent, "chat-456").await;
        let joined = tools
            .config()
            .borrow()
            .joined_at("linq", "chat-456")
            .unwrap()
            .to_owned();
        // Half a second after the whole-second join time.
        let sent = joined.replace('Z', ".5Z");
        tools.service().push(
            "chat-456",
            Message {
                sent,
                ..message("first", "hi")
            },
        );
        let event = notification(&mut agent, "s").await;
        assert_eq!(event["params"]["eventId"], "linq:chat-456:first");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chat_left_while_its_history_is_read_sends_no_event() {
    with_server_in(Mode::Bare, two_chats(), async |mut agent, tools| {
        join(&mut agent, "chat-123").await;
        agent.write(&open_stream("s")).await;
        notification(&mut agent, "s").await;
        let service = tools.service();
        let calls = service.calls();
        let release = service.hold_next_call();
        service.push("chat-123", from_them("new"));
        while service.calls() == calls {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let leave =
            json!({"name": "leave", "arguments": {"provider": "linq", "chat_id": "chat-123"}});
        agent.request("tools/call", modern(leave)).await;
        release.notify_one();
        let next = notification(&mut agent, "s").await;
        assert_eq!(next["method"], "notifications/events/heartbeat");
    })
    .await;
}
