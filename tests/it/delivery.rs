//! Delivery, from the fake chat service to a fake agent tool.

use std::cell::RefCell;
use std::time::Duration;

use serde_json::json;
use switchboard::agent::AgentTool;
use switchboard::chat::{ChatService, Inbound, Message};
use switchboard::config::{self, Config};
use switchboard::delivery::Delivery;
use switchboard::tools::{Joined, Tools};

use crate::fake::{FakeService, message};

/// An agent tool that takes every wake at once, or, when `crashed`, never.
#[derive(Default)]
struct FakeAgent {
    wakes: RefCell<Vec<String>>,
    crashed: bool,
}

impl AgentTool for FakeAgent {
    async fn deliver(&self, wake: &str) -> bool {
        if self.crashed {
            std::future::pending::<()>().await;
        }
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

/// Join chat-123 as if at `at`.
fn join(joined: &Joined, at: &str) {
    joined
        .borrow_mut()
        .insert("chat-123".to_owned(), at.to_owned());
}

fn start<'a>(service: &'a FakeService, joined: &'a Joined) -> Delivery<'a, FakeService, FakeAgent> {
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
    delivery: &mut Delivery<'_, FakeService, FakeAgent>,
    service: &FakeService,
    chat_id: &str,
    message: Message,
) {
    service.push(chat_id, message);
    receive(delivery, service).await;
}

/// Hand the next message out of the fake service to delivery.
async fn receive(delivery: &mut Delivery<'_, FakeService, FakeAgent>, service: &FakeService) {
    let Inbound::Message { chat_id, message } = service.receive().await else {
        panic!("expected a message");
    };
    delivery.arrived(&chat_id, &message).await;
}

#[tokio::test]
async fn a_message_in_a_joined_chat_wakes_the_agent_once() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let joined = Joined::default();
    join(&joined, JOINED);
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
    let service = FakeService::new();
    service.add_chat("chat-123", None, true);
    let joined = Joined::default();
    let mut delivery = start(&service, &joined);
    let before = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", before).await;
    assert!(delivery.agent().delivered().is_empty());

    join(&joined, "2026-12-04T18:03:00Z");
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
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let joined = Joined::default();
    join(&joined, JOINED);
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
async fn joining_again_skips_what_came_while_left() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let joined = Joined::default();
    join(&joined, JOINED);
    let mut delivery = start(&service, &joined);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;

    joined.borrow_mut().remove("chat-123");
    service.push("chat-123", from_them("msg-left", "2026-12-04T18:02:00Z"));
    join(&joined, "2026-12-04T18:03:00Z");
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:04:00Z"));
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1", "msg-2"]);
}

#[tokio::test]
async fn a_chat_left_during_catch_up_does_not_wake() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let joined = Joined::default();
    join(&joined, JOINED);
    let mut delivery = start(&service, &joined);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:02:00Z"));

    // Leave while catch-up waits for the chat's history.
    let history_read = service.hold_next_call();
    let leave = async {
        joined.borrow_mut().remove("chat-123");
        history_read.notify_one();
    };
    tokio::join!(delivery.catch_up(), leave);
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

/// A session in the folder of `path`: its tools, each with a fake service of
/// its own, as each session has its own Linq listener.
fn session(path: &std::path::Path) -> Tools<FakeService> {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    Tools::new("linq", service, Config::load(path).unwrap())
}

async fn join_chat(tools: &Tools<FakeService>) {
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    tools.call("join", &chat).await.unwrap().unwrap();
}

/// A text sent now, reaching every session's listener.
async fn text_all(
    sessions: &mut [(&Tools<FakeService>, Delivery<'_, FakeService, FakeAgent>)],
    id: &str,
) {
    let sent = config::now();
    for (tools, delivery) in sessions {
        let text = Message {
            sent: sent.clone(),
            ..message(id, "hi")
        };
        arrive(delivery, tools.service(), "chat-123", text).await;
    }
}

fn delivery(tools: &Tools<FakeService>) -> Delivery<'_, FakeService, FakeAgent> {
    start(tools.service(), tools.joined())
}

#[tokio::test]
async fn of_two_sessions_in_a_folder_only_the_one_that_joined_is_woken() {
    let path = crate::config_file();
    let (joins, stays_out) = (session(&path), session(&path));
    join_chat(&joins).await;
    let mut sessions = [
        (&joins, delivery(&joins)),
        (&stays_out, delivery(&stays_out)),
    ];

    text_all(&mut sessions, "msg-1").await;

    assert_eq!(sessions[0].1.agent().delivered(), ["msg-1"]);
    assert!(sessions[1].1.agent().delivered().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[linq]\n");
}

#[tokio::test]
async fn two_sessions_joined_to_one_chat_are_both_woken() {
    let path = crate::config_file();
    let (first, second) = (session(&path), session(&path));
    join_chat(&first).await;
    join_chat(&second).await;
    let mut sessions = [(&first, delivery(&first)), (&second, delivery(&second))];

    text_all(&mut sessions, "msg-1").await;

    for (_, delivery) in &sessions {
        assert_eq!(delivery.agent().delivered(), ["msg-1"]);
    }
}

#[tokio::test]
async fn a_session_that_sends_without_joining_is_woken_by_the_reply() {
    let path = crate::config_file();
    let sender = session(&path);
    let mut sessions = [(&sender, delivery(&sender))];

    let text = json!({"provider": "linq", "chat_id": "chat-123", "text": "Stuck: which branch?"});
    sender.call("send", &text).await.unwrap().unwrap();
    text_all(&mut sessions, "msg-reply").await;

    assert_eq!(sessions[0].1.agent().delivered(), ["msg-reply"]);
}

#[tokio::test]
async fn a_text_sent_just_before_the_join_does_not_wake() {
    let path = crate::config_file();
    let tools = session(&path);
    let mut sessions = [(&tools, delivery(&tools))];
    // Sent a moment before the join, most likely in the same second.
    let before = from_them("msg-before", &config::now());
    tokio::time::sleep(Duration::from_millis(10)).await;
    join_chat(&tools).await;

    let (_, delivery) = &mut sessions[0];
    arrive(delivery, tools.service(), "chat-123", before).await;
    delivery.catch_up().await;
    text_all(&mut sessions, "msg-after").await;
    assert_eq!(sessions[0].1.agent().delivered(), ["msg-after"]);
}

#[tokio::test]
async fn an_old_message_seen_again_does_not_wake_again() {
    let path = crate::config_file();
    let tools = session(&path);
    join_chat(&tools).await;
    let mut sessions = [(&tools, delivery(&tools))];
    // More messages than a fixed-size memory of delivered ids would keep.
    let ids: Vec<String> = (0..250).map(|n| format!("msg-{n}")).collect();
    for id in &ids {
        text_all(&mut sessions, id).await;
    }
    let first = from_them("msg-0", &config::now());

    let (_, delivery) = &mut sessions[0];
    delivery.arrived("chat-123", &first).await;
    assert_eq!(delivery.agent().delivered(), ids);
}

#[tokio::test]
async fn a_restarted_session_receives_nothing_until_it_joins_again() {
    let path = crate::config_file();
    {
        let before = session(&path);
        join_chat(&before).await;
        let mut sessions = [(&before, delivery(&before))];
        text_all(&mut sessions, "msg-1").await;
        assert_eq!(sessions[0].1.agent().delivered(), ["msg-1"]);
    }

    // The restarted session finds msg-1 in the chat, and msg-2 sent while
    // it was down; msg-3 comes once it is up.
    let restarted = session(&path);
    let mut sessions = [(&restarted, delivery(&restarted))];
    for id in ["msg-1", "msg-2"] {
        let text = from_them(id, "2026-12-04T18:01:00Z");
        restarted.service().push("chat-123", text);
        receive(&mut sessions[0].1, restarted.service()).await;
    }
    sessions[0].1.catch_up().await;
    text_all(&mut sessions, "msg-3").await;
    assert!(sessions[0].1.agent().delivered().is_empty());

    // So the join comes after msg-3.
    tokio::time::sleep(Duration::from_millis(10)).await;
    join_chat(&restarted).await;
    sessions[0].1.catch_up().await;
    text_all(&mut sessions, "msg-4").await;
    assert_eq!(sessions[0].1.agent().delivered(), ["msg-4"]);
}
