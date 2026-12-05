//! Delivery, from the fake chat service to a fake agent tool.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use switchboard::agent::AgentTool;
use switchboard::chat::{ChatService, Inbound, Message};
use switchboard::config::Config;
use switchboard::delivery::{Delivery, Unread};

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

/// A fresh `switchboard.toml` with no chats joined, no unread counts, and
/// where delivery saves its record next to it.
fn setup() -> (RefCell<Config>, Unread, PathBuf) {
    let path = crate::config_file();
    let record = path.with_file_name("delivered.json");
    let config = RefCell::new(Config::load(&path).unwrap());
    (config, Unread::default(), record)
}

fn join(config: &RefCell<Config>, at: &str) {
    config.borrow_mut().join("linq", "chat-123", at).unwrap();
}

/// switchboard starting, or starting again after a restart.
fn start<'a>(
    service: &'a FakeService,
    config: &'a RefCell<Config>,
    unread: &'a Unread,
    record: &Path,
) -> Delivery<'a, FakeService, FakeAgent> {
    let agent = FakeAgent::default();
    Delivery::load("linq", service, config, unread, agent, record).unwrap()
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
    let (config, unread, record) = setup();
    join(&config, JOINED);
    let mut delivery = start(&service, &config, &unread, &record);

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

    let mut restarted = start(&service, &config, &unread, &record);
    restarted.catch_up().await;
    assert!(restarted.agent().delivered().is_empty());
}

#[tokio::test]
async fn an_unjoined_chat_counts_unread_and_a_joined_one_wakes() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, true);
    let (config, unread, record) = setup();
    let mut delivery = start(&service, &config, &unread, &record);
    for id in ["msg-1", "msg-2"] {
        arrive(
            &mut delivery,
            &service,
            "chat-123",
            from_them(id, "2026-12-04T18:01:00Z"),
        )
        .await;
    }
    arrive(
        &mut delivery,
        &service,
        "chat-123",
        from_me("msg-3", "2026-12-04T18:02:00Z"),
    )
    .await;
    assert_eq!(unread.borrow()["chat-123"], 2);
    assert!(delivery.agent().delivered().is_empty());

    join(&config, "2026-12-04T18:03:00Z");
    arrive(
        &mut delivery,
        &service,
        "chat-123",
        from_them("msg-4", "2026-12-04T18:04:00Z"),
    )
    .await;
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-4"]);
    assert!(delivery.agent().wakes.borrow()[0].contains(" group=\"true\" "));
}

#[tokio::test]
async fn a_crash_before_the_agent_takes_a_message_repeats_it() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (config, unread, record) = setup();
    join(&config, JOINED);
    let crashed = FakeAgent {
        crashed: true,
        ..FakeAgent::default()
    };
    let mut delivery =
        Delivery::load("linq", &service, &config, &unread, crashed, &record).unwrap();
    let hello = from_them("msg-456", "2026-12-04T18:02:11Z");
    let delivering = arrive(&mut delivery, &service, "chat-123", hello);
    let taken = tokio::time::timeout(Duration::from_millis(10), delivering).await;
    assert!(taken.is_err(), "the agent never takes it");
    drop(delivery);

    let mut restarted = start(&service, &config, &unread, &record);
    restarted.catch_up().await;
    assert_eq!(restarted.agent().delivered(), ["msg-456"]);
}

#[tokio::test]
async fn catch_up_delivers_what_was_missed_oldest_first() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (config, unread, record) = setup();
    join(&config, JOINED);
    let mut delivery = start(&service, &config, &unread, &record);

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
async fn messages_since_a_join_reach_a_switchboard_started_later() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (config, unread, record) = setup();
    join(&config, JOINED);
    service.push("chat-123", from_them("msg-1", "2026-12-04T18:01:00Z"));

    let mut delivery = start(&service, &config, &unread, &record);
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

#[tokio::test]
async fn joining_again_skips_what_came_while_left() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (config, unread, record) = setup();
    join(&config, JOINED);
    let mut delivery = start(&service, &config, &unread, &record);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;

    config.borrow_mut().leave("linq", "chat-123").unwrap();
    service.push("chat-123", from_them("msg-left", "2026-12-04T18:02:00Z"));
    join(&config, "2026-12-04T18:03:00Z");
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:04:00Z"));
    delivery.catch_up().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1", "msg-2"]);
}

#[tokio::test]
async fn a_chat_left_during_catch_up_does_not_wake() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (config, unread, record) = setup();
    join(&config, JOINED);
    let mut delivery = start(&service, &config, &unread, &record);
    let first = from_them("msg-1", "2026-12-04T18:01:00Z");
    arrive(&mut delivery, &service, "chat-123", first).await;
    service.push("chat-123", from_them("msg-2", "2026-12-04T18:02:00Z"));

    // Leave while catch-up waits for the chat's history.
    let history_read = service.hold_next_call();
    let leave = async {
        config.borrow_mut().leave("linq", "chat-123").unwrap();
        history_read.notify_one();
    };
    tokio::join!(delivery.catch_up(), leave);
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

#[tokio::test]
async fn a_chat_joined_by_hand_counts_from_when_catch_up_starts() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let path = crate::config_file();
    std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    let config = RefCell::new(Config::load(&path).unwrap());
    let unread = Unread::default();
    let record = path.with_file_name("delivered.json");
    let mut delivery = start(&service, &config, &unread, &record);

    // A message sent once catch-up has started arrives a second later,
    // while catch-up still waits for history; delivery takes it after.
    let history_read = service.hold_next_call();
    let late_arrival = async {
        let sent = switchboard::config::now();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        service.push("chat-123", from_them("msg-1", &sent));
        history_read.notify_one();
    };
    tokio::join!(delivery.catch_up(), late_arrival);
    receive(&mut delivery, &service).await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}
