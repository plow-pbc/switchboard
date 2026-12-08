//! `message.received` on a bare-mode push stream, against the fake chat
//! service, with tokio's clock paused so polls and heartbeats come at once.

use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use switchboard::config::Config;
use switchboard::mcp::{Mode, serve};
use switchboard::provider::Message;
use switchboard::tools::Tools;

use crate::config_file;
use crate::fake::{FakeProvider, message};
use crate::mcp::{Agent, connect, modern, with_server};

fn two_chats() -> FakeProvider {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    service
}

/// Open a stream with request id `id` and read its `active` notification.
async fn open_stream(agent: &mut Agent, id: &str) {
    let params = modern(json!({"name": "message.received", "arguments": {}}));
    let open = json!({"jsonrpc": "2.0", "id": id, "method": "events/stream", "params": params});
    agent.write(&open.to_string()).await;
    let active = next(agent, id).await;
    assert_eq!(active["params"]["heartbeatMs"], 30000);
}

/// The method and params of the stream `id`'s next notification.
async fn next(agent: &mut Agent, id: &str) -> Value {
    let line = agent.read().await.expect("a notification");
    assert_eq!(
        line["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], id,
        "{line}"
    );
    line
}

async fn call(agent: &mut Agent, name: &str, chat_id: &str) {
    let params = json!({"name": name, "arguments": {"provider": "linq", "chat_id": chat_id}});
    let reply = agent.request("tools/call", modern(params)).await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["resultType"], "complete");
}

#[tokio::test(start_paused = true)]
async fn a_new_message_from_someone_else_in_a_joined_chat_is_an_event() {
    with_server(Mode::Bare, two_chats(), async |mut agent, tools| {
        open_stream(&mut agent, "s").await;
        // After the session started, which no chat counts from before.
        let joined = "2099-12-04T18:00:00Z";
        tools.joined().join("chat-123", joined).unwrap();
        // Later in the second of the join: as text it sorts earlier, as a
        // time it isn't.
        let sent = joined.replace('Z', ".5Z");
        let service = tools.service();
        service.push(
            "chat-456",
            Message {
                sent: sent.clone(),
                ..message("unjoined", "hi")
            },
        );
        let mine = Message {
            from: "me".into(),
            sent: sent.clone(),
            ..message("mine", "hi")
        };
        service.push("chat-123", mine);
        service.push(
            "chat-123",
            Message {
                sent: sent.clone(),
                ..message("new", "hi")
            },
        );

        let event = next(&mut agent, "s").await;
        assert_eq!(event["method"], "notifications/events/event");
        assert_eq!(event["params"]["eventId"], "linq:chat-123:new");
        let data = json!({"provider": "linq", "chat_id": "chat-123", "message_id": "new",
            "from": "+1 555 0100", "sent": sent});
        assert_eq!(event["params"]["data"], data);
        let heartbeat = next(&mut agent, "s").await;
        assert_eq!(heartbeat["method"], "notifications/events/heartbeat");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_chat_left_while_its_history_is_read_sends_no_event() {
    with_server(Mode::Bare, two_chats(), async |mut agent, tools| {
        call(&mut agent, "join", "chat-123").await;
        open_stream(&mut agent, "s").await;
        let service = tools.service();
        let (calls, release) = (service.calls(), service.hold_next_call());
        service.push(
            "chat-123",
            Message {
                sent: "2999-01-01T00:00:00Z".into(),
                ..message("new", "hi")
            },
        );
        while service.calls() == calls {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        call(&mut agent, "leave", "chat-123").await;
        release.notify_one();
        assert_eq!(
            next(&mut agent, "s").await["method"],
            "notifications/events/heartbeat"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn one_stream_at_a_time_until_it_is_cancelled() {
    with_server(Mode::Bare, two_chats(), async |mut agent, _| {
        let refused =
            |name: &str, arguments: Value| modern(json!({"name": name, "arguments": arguments}));
        let unknown = agent
            .request("events/stream", refused("chat.left", json!({})))
            .await;
        assert_eq!(unknown["error"]["code"], -32023);
        let filtered = refused("message.received", json!({"chat_id": "chat-123"}));
        assert_eq!(
            agent.request("events/stream", filtered).await["error"]["code"],
            -32602
        );

        open_stream(&mut agent, "first").await;
        let second = agent
            .request("events/stream", refused("message.received", json!({})))
            .await;
        assert_eq!(second["error"]["code"], -32025);
        let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": "first"}});
        agent.write(&cancel.to_string()).await;
        // `next` checks that nothing more comes from the first stream.
        open_stream(&mut agent, "again").await;
        assert_eq!(
            next(&mut agent, "again").await["method"],
            "notifications/events/heartbeat"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_folder_s_saved_chats_are_polled_without_a_join() {
    let path = config_file();
    std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    let tools = Rc::new(Tools::new(
        "linq",
        two_chats(),
        Config::load(&path).unwrap(),
    ));
    let (mut agent, input, output) = connect();
    tokio::select! {
        served = serve(input, output, tools.clone(), Mode::Bare, |_, _| {}) => panic!("{served:?}"),
        () = async {
            open_stream(&mut agent, "s").await;
            // chat-456 is joined in another session in the folder.
            switchboard::config::save_joined(&path, "linq", "chat-456", Some(&switchboard::config::now())).unwrap();
            for chat_id in ["chat-123", "chat-456"] {
                let sent = "2999-01-01T00:00:00Z".into();
                tools.service().push(chat_id, Message { sent, ..message(chat_id, "hi") });
                let event = next(&mut agent, "s").await;
                assert_eq!(event["params"]["data"]["chat_id"], chat_id, "{event}");
            }
        } => {}
    }
}

#[tokio::test]
async fn board_offers_no_events_since_history_cant_poll_after_a_message() {
    let path = config_file();
    std::fs::write(&path, "[board]\n").unwrap();
    let tools = Tools::new("board", FakeProvider::new(), Config::load(&path).unwrap());
    let (mut agent, input, output) = connect();
    tokio::select! {
        served = serve(input, output, Rc::new(tools), Mode::Bare, |_, _| {}) => panic!("{served:?}"),
        () = async {
            let listed = agent.request("events/list", modern(json!({}))).await;
            assert_eq!(listed["result"]["events"], json!([]), "{listed}");
        } => {}
    }
}

#[tokio::test(start_paused = true)]
async fn no_stream_while_another_session_in_the_folder_receives() {
    with_server(Mode::Bare, two_chats(), async |mut agent, tools| {
        let state = tools.config().path().with_file_name(".switchboard");
        std::fs::create_dir_all(&state).unwrap();
        let other = std::fs::File::create(state.join("receiver.lock")).unwrap();
        other.lock().unwrap();
        let params = modern(json!({"name": "message.received", "arguments": {}}));
        let refused = agent.request("events/stream", params).await;
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains("Another switchboard session"), "{refused}");

        // Refused for good: this session never takes over.
        drop(other);
        let params = modern(json!({"name": "message.received", "arguments": {}}));
        let refused = agent.request("events/stream", params).await;
        assert_eq!(refused["error"]["code"], -32025, "{refused}");
    })
    .await;
}
