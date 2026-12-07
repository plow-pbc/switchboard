//! Delivery, from the fake chat service to a fake agent tool.

use std::cell::RefCell;
use std::time::Duration;

use serde_json::json;
use switchboard::agent::AgentTool;
use switchboard::config::{self, Config};
use switchboard::delivery::Delivery;
use switchboard::provider::{Inbound, Message, Provider};
use switchboard::tools::{Joined, Tools};

use crate::fake::{FakeProvider, message};

/// An agent tool that takes every wake at once.
#[derive(Default)]
struct FakeAgent {
    wakes: RefCell<Vec<String>>,
}

impl AgentTool for FakeAgent {
    async fn deliver(&self, wake: &str) -> bool {
        self.wakes.borrow_mut().push(wake.to_owned());
        true
    }
}

impl FakeAgent {
    /// The ids of the messages delivered, in order.
    fn delivered(&self) -> Vec<String> {
        let wakes = self.wakes.borrow();
        let ids = wakes.iter().map(|wake| {
            let start = wake.find("message_id=\"").unwrap() + "message_id=\"".len();
            let length = wake[start..].find('"').unwrap();
            wake[start..start + length].to_owned()
        });
        ids.collect()
    }
}

const JOINED: &str = "2026-12-04T18:00:00Z";

/// The joins of a session that started at `started`, in a folder of its
/// own whose config has chat-123 saved, if `saved`.
fn joins(started: &str, saved: bool) -> Joined {
    let path = crate::config_file();
    if saved {
        std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    }
    Joined::new(&path, "linq", started)
}

fn start<'a>(
    service: &'a FakeProvider,
    joined: &'a Joined,
) -> Delivery<'a, FakeProvider, FakeAgent> {
    Delivery::new("linq", service, joined, FakeAgent::default())
}

fn from_them(id: &str, sent: &str) -> Message {
    let sent = sent.to_owned();
    Message {
        sent,
        ..message(id, "hi")
    }
}

fn from_me(id: &str, sent: &str) -> Message {
    let from = "me".to_owned();
    Message {
        from,
        ..from_them(id, sent)
    }
}

/// Push a message into the fake service and hand it to delivery as it arrives.
async fn arrive(
    delivery: &mut Delivery<'_, FakeProvider, FakeAgent>,
    service: &FakeProvider,
    chat_id: &str,
    message: Message,
) {
    service.push(chat_id, message);
    receive(delivery, service).await;
}

/// Hand the next message out of the fake service to delivery.
async fn receive(delivery: &mut Delivery<'_, FakeProvider, FakeAgent>, service: &FakeProvider) {
    let Inbound::Message { chat_id, message } = service.receive().await else {
        panic!("expected a message");
    };
    delivery.arrived(&chat_id, &message).await;
}

#[tokio::test]
async fn a_message_in_a_joined_chat_wakes_the_agent_once() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);

    // It comes in live, again live, and in history. The fake refuses
    // typing, as Linq does in groups; the wake still goes.
    let hello = from_them("msg-456", "2026-12-04T18:02:11Z");
    arrive(&mut delivery, &service, "chat-123", hello.clone()).await;
    delivery.arrived("chat-123", &hello).await;
    delivery.catch_up().await;
    assert_eq!(
        *delivery.agent().wakes.borrow(),
        [
            "<switchboard provider=\"linq\" chat_id=\"chat-123\" message_id=\"msg-456\" from=\"+1 555 0100\" group=\"false\" sent=\"2026-12-04T18:02:11Z\">\n  <text>hi</text>\n</switchboard>"
        ]
    );
}

#[tokio::test]
async fn an_unjoined_chat_is_skipped_and_a_joined_one_wakes() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, true);
    let joined = joins(JOINED, false);
    let mut delivery = start(&service, &joined);
    let before = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", before).await;
    assert!(delivery.agent().delivered().is_empty());

    joined.join("chat-123", "2026-12-04T18:03:00Z").unwrap();
    arrive(
        &mut delivery,
        &service,
        "chat-123",
        from_them("msg-2", "2026-12-04T18:04:00Z"),
    )
    .await;
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-2"]);
    assert!(delivery.agent().wakes.borrow()[0].contains(" group=\"true\" "));
}

#[tokio::test]
async fn catch_up_delivers_what_was_missed_oldest_first() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);

    // Arrived while switchboard was down, some late. msg-j1 and msg-j2 are
    // in the second of the join: as text, "…00.5Z" would sort before
    // "…00Z" and so before the join.
    let missed = [
        from_them("msg-before-join", "2026-12-04T17:59:00Z"),
        from_them("msg-j2", "2026-12-04T18:00:00.5Z"),
        from_them("msg-j1", "2026-12-04T18:00:00Z"),
        from_them("msg-c", "2026-12-04T18:03:00Z"),
        from_them("msg-b", "2026-12-04T18:02:00Z"),
        from_them("msg-a2", "2026-12-04T18:01:00Z"),
        from_them("msg-a1", "2026-12-04T18:01:00Z"),
        from_me("msg-mine", "2026-12-04T18:04:00Z"),
    ];
    for message in &missed {
        service.push("chat-123", message.clone());
    }
    delivery.catch_up().await;
    let in_order = ["msg-j1", "msg-j2", "msg-a1", "msg-a2", "msg-b", "msg-c"];
    assert_eq!(delivery.agent().delivered(), in_order);

    // Running catches up again, then takes the same messages live: none is
    // delivered twice.
    let running = tokio::time::timeout(Duration::from_millis(10), delivery.run());
    assert!(running.await.is_err(), "run never ends");
    assert_eq!(delivery.agent().delivered(), in_order);

    // A late message older than ones delivered still arrives.
    arrive(
        &mut delivery,
        &service,
        "chat-123",
        from_them("msg-late", "2026-12-04T18:02:30Z"),
    )
    .await;
    assert_eq!(delivery.agent().delivered().last().unwrap(), "msg-late");
}

#[tokio::test]
async fn joining_a_saved_chat_again_keeps_when_it_counts_from() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);
    service.push("chat-123", from_them("msg-1", "2026-12-04T18:01:00Z"));

    joined.join("chat-123", "2026-12-04T18:03:00Z").unwrap();
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

#[tokio::test]
async fn a_chat_another_session_leaves_is_no_longer_caught_up() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let path = crate::config_file();
    std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    let joined = Joined::new(&path, "linq", JOINED);
    let mut delivery = start(&service, &joined);

    // Another session leaves, and later joins again: msg-left, sent in
    // between, is still in the chat's history.
    let other = Joined::new(&path, "linq", JOINED);
    other.leave("chat-123").unwrap();
    service.push("chat-123", from_them("msg-left", "2026-12-04T18:02:00Z"));
    delivery.catch_up().await;
    other.join("chat-123", "2026-12-04T18:03:00Z").unwrap();
    delivery.catch_up().await;
    assert!(delivery.agent().delivered().is_empty());
}

#[tokio::test]
async fn joining_again_skips_what_came_while_left() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;

    joined.leave("chat-123").unwrap();
    let left = from_them("msg-left", "2026-12-04T18:02:00Z");
    arrive(&mut delivery, &service, "chat-123", left.clone()).await;
    joined.join("chat-123", "2026-12-04T18:03:00Z").unwrap();
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:04:00Z"));
    delivery.catch_up().await;
    // Sent while left, and late: still not delivered.
    delivery.arrived("chat-123", &left).await;
    assert_eq!(delivery.agent().delivered(), ["msg-1", "msg-2"]);
}

#[tokio::test]
async fn a_chat_left_during_catch_up_does_not_wake() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:02:00Z"));

    // Leave while catch-up waits for the chat's history.
    let history_read = service.hold_next_call();
    let leave = async {
        joined.leave("chat-123").unwrap();
        history_read.notify_one();
    };
    tokio::join!(delivery.catch_up(), leave);
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

/// A session of `provider` in the folder of `path`: its tools, each with a
/// fake service of its own, as each session has its own listener.
fn session(provider: &str, path: &std::path::Path) -> Tools<FakeProvider> {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    Tools::new(provider, service, Config::load(path).unwrap())
}

async fn join_chat(tools: &Tools<FakeProvider>, chat_id: &str) {
    let chat = json!({"provider": tools.provider(), "chat_id": chat_id});
    tools.call("join", &chat).await.unwrap().unwrap();
}

/// A text sent now in `chat_id`, reaching every session's listener.
async fn text_all(
    sessions: &mut [(&Tools<FakeProvider>, Delivery<'_, FakeProvider, FakeAgent>)],
    chat_id: &str,
    id: &str,
) {
    let sent = config::now();
    for (tools, delivery) in sessions {
        let text = Message {
            sent: sent.clone(),
            ..message(id, "hi")
        };
        arrive(delivery, tools.service(), chat_id, text).await;
    }
}

fn delivery(tools: &Tools<FakeProvider>) -> Delivery<'_, FakeProvider, FakeAgent> {
    Delivery::new(
        tools.provider(),
        tools.service(),
        tools.joined(),
        FakeAgent::default(),
    )
}

#[tokio::test]
async fn every_session_in_the_folder_receives_its_saved_chats() {
    let path = crate::config_file();
    let (first, second) = (session("linq", &path), session("linq", &path));
    join_chat(&first, "chat-123").await;
    let mut sessions = [(&first, delivery(&first)), (&second, delivery(&second))];

    text_all(&mut sessions, "chat-123", "msg-1").await;
    // The second joins chat-456 while the first is already listening.
    join_chat(&second, "chat-456").await;
    text_all(&mut sessions, "chat-456", "msg-2").await;

    let delivered = sessions.map(|(_, delivery)| delivery.agent().delivered());
    assert_eq!(delivered, [["msg-1", "msg-2"], ["msg-1", "msg-2"]]);
    let config = std::fs::read_to_string(&path).unwrap();
    assert_eq!(config, "[linq]\njoined = [\"chat-123\", \"chat-456\"]\n");
}

#[tokio::test]
async fn a_session_that_sends_without_joining_is_not_woken_by_the_reply() {
    let path = crate::config_file();
    let sender = session("linq", &path);
    let mut sessions = [(&sender, delivery(&sender))];

    let text = json!({"provider": "linq", "chat_id": "chat-123", "text": "Stuck: which branch?"});
    sender.call("send", &text).await.unwrap().unwrap();
    text_all(&mut sessions, "chat-123", "msg-reply").await;

    assert!(sessions[0].1.agent().delivered().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[linq]\n");
}

#[tokio::test]
async fn a_text_sent_just_before_the_join_does_not_wake() {
    let path = crate::config_file();
    let tools = session("linq", &path);
    let mut sessions = [(&tools, delivery(&tools))];
    // Sent a moment before the join, most likely in the same second.
    let before = from_them("msg-before", &config::now());
    tokio::time::sleep(Duration::from_millis(10)).await;
    join_chat(&tools, "chat-123").await;

    let (_, delivery) = &mut sessions[0];
    arrive(delivery, tools.service(), "chat-123", before).await;
    delivery.catch_up().await;
    text_all(&mut sessions, "chat-123", "msg-after").await;
    assert_eq!(sessions[0].1.agent().delivered(), ["msg-after"]);
}

#[tokio::test]
async fn an_old_message_seen_again_does_not_wake_again() {
    let path = crate::config_file();
    let tools = session("linq", &path);
    join_chat(&tools, "chat-123").await;
    let mut sessions = [(&tools, delivery(&tools))];
    // More messages than a fixed-size memory of delivered ids would keep.
    let ids: Vec<String> = (0..250).map(|n| format!("msg-{n}")).collect();
    for id in &ids {
        text_all(&mut sessions, "chat-123", id).await;
    }
    let first = from_them("msg-0", &config::now());

    let (_, delivery) = &mut sessions[0];
    delivery.arrived("chat-123", &first).await;
    assert_eq!(delivery.agent().delivered(), ids);
}

#[tokio::test]
async fn a_restarted_session_receives_the_saved_chats_from_its_start() {
    for provider in ["linq", "board"] {
        let path = crate::config_file();
        std::fs::write(&path, format!("[{provider}]\n")).unwrap();
        {
            let before = session(provider, &path);
            join_chat(&before, "chat-123").await;
            let mut sessions = [(&before, delivery(&before))];
            text_all(&mut sessions, "chat-123", "msg-1").await;
            assert_eq!(sessions[0].1.agent().delivered(), ["msg-1"], "{provider}");
        }

        // msg-2 was sent while no session ran.
        let down = from_them("msg-2", &config::now());
        tokio::time::sleep(Duration::from_millis(10)).await;
        let restarted = session(provider, &path);
        let mut sessions = [(&restarted, delivery(&restarted))];
        // msg-1 and msg-2 are in the chat's history, and also come late.
        for message in [from_them("msg-1", "2026-12-04T18:01:00Z"), down] {
            restarted.service().push("chat-123", message);
            receive(&mut sessions[0].1, restarted.service()).await;
        }
        sessions[0].1.catch_up().await;
        text_all(&mut sessions, "chat-123", "msg-3").await;
        assert_eq!(sessions[0].1.agent().delivered(), ["msg-3"], "{provider}");
    }
}

#[tokio::test]
async fn a_leave_list_chats_sees_ends_catch_up_even_after_a_rejoin_elsewhere() {
    let path = crate::config_file();
    let (tools, other) = (session("linq", &path), session("linq", &path));
    join_chat(&tools, "chat-123").await;
    let mut delivery = delivery(&tools);

    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    other.call("leave", &chat).await.unwrap().unwrap();
    let listed = tools.call("list_chats", &json!({})).await.unwrap().unwrap();
    assert_eq!(listed["chats"][0]["joined"], false);
    let left = from_them("msg-left", &config::now());
    tools.service().push("chat-123", left);
    tokio::time::sleep(Duration::from_millis(10)).await;
    other.call("join", &chat).await.unwrap().unwrap();

    delivery.catch_up().await;
    assert!(delivery.agent().delivered().is_empty());
}

#[tokio::test]
async fn a_chat_another_session_saved_counts_from_this_session_s_own_join() {
    let path = crate::config_file();
    let tools = session("linq", &path);
    let mut delivery = delivery(&tools);
    switchboard::config::save_joined(&path, "linq", "chat-456", true).unwrap();
    let early = from_them("msg-early", &config::now());
    tools.service().push("chat-456", early);
    tokio::time::sleep(Duration::from_millis(10)).await;

    join_chat(&tools, "chat-456").await;
    delivery.catch_up().await;
    assert!(delivery.agent().delivered().is_empty());
}

#[tokio::test]
async fn a_file_that_can_t_be_read_for_a_moment_changes_nothing() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let path = crate::config_file();
    let saved = "[linq]\njoined = [\"chat-123\"]\n";
    std::fs::write(&path, saved).unwrap();
    let joined = Joined::new(&path, "linq", JOINED);
    let mut delivery = start(&service, &joined);

    // Half written, say by an editor.
    std::fs::write(&path, "[linq\n").unwrap();
    delivery.catch_up().await;
    std::fs::write(&path, saved).unwrap();
    service.push("chat-123", from_them("msg-1", "2026-12-04T18:01:00Z"));
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}
