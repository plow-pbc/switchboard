//! Delivery, from the fake chat service to a fake agent tool.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use switchboard::agent::AgentTool;
use switchboard::chat::{ChatService, Inbound, Message};
use switchboard::config::{self, Config};
use switchboard::delivery::Delivery;

use crate::fake::FakeService;

/// An agent tool that takes every wake at once, or, when `crashed`, never.
#[derive(Default)]
struct FakeAgent {
    wakes: RefCell<Vec<String>>,
    crashed: bool,
}

impl AgentTool for FakeAgent {
    async fn deliver(&self, wake: &str) {
        if self.crashed {
            std::future::pending::<()>().await;
        }
        self.wakes.borrow_mut().push(wake.to_owned());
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

/// A fresh folder for a test, with a `switchboard.toml` joining `joined`.
fn folder(test: &str, joined: &[&str]) -> (PathBuf, RefCell<Config>) {
    let dir = std::env::temp_dir().join(format!(
        "switchboard-delivery-{test}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(config::FILE_NAME);
    std::fs::write(&path, format!("[linq]\njoined = {joined:?}\n")).unwrap();
    (dir, RefCell::new(Config::load(&path).unwrap()))
}

/// switchboard starting, or starting again after a restart.
fn start<'a>(
    service: &'a FakeService,
    config: &'a RefCell<Config>,
    dir: &Path,
) -> Delivery<'a, FakeService, FakeAgent> {
    let path = dir.join("delivered.json");
    Delivery::load("linq", service, config, FakeAgent::default(), &path).unwrap()
}

fn message(id: &str, from: &str, sent: &str) -> Message {
    Message {
        id: id.to_owned(),
        from: from.to_owned(),
        sent: sent.to_owned(),
        text: "hi".to_owned(),
        reply_to: None,
        files: Vec::new(),
    }
}

fn from_them(id: &str, sent: &str) -> Message {
    message(id, "+1 555 0100", sent)
}

/// Push a message into the fake service and hand it to delivery as it arrives.
async fn arrive(
    delivery: &Delivery<'_, FakeService, FakeAgent>,
    service: &FakeService,
    chat_id: &str,
    message: Message,
) {
    service.push(chat_id, message);
    receive(delivery, service).await;
}

/// Hand the next message out of the fake service to delivery.
async fn receive(delivery: &Delivery<'_, FakeService, FakeAgent>, service: &FakeService) {
    let Inbound::Message { chat_id, message } = service.receive().await else {
        panic!("expected a message");
    };
    delivery.arrived(&chat_id, &message).await;
}

#[tokio::test]
async fn a_message_in_a_joined_chat_wakes_the_agent_once() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (dir, config) = folder("once", &["chat-123"]);
    let delivery = start(&service, &config, &dir);

    // It comes in live, again live, and in history. The fake refuses
    // typing, as Linq does in groups; the wake still goes.
    let hello = from_them("msg-456", "2026-12-04T18:02:11Z");
    arrive(&delivery, &service, "chat-123", hello.clone()).await;
    delivery.arrived("chat-123", &hello).await;
    delivery.catch_up().await;
    assert_eq!(
        *delivery.agent().wakes.borrow(),
        [
            "<switchboard provider=\"linq\" chat_id=\"chat-123\" message_id=\"msg-456\" from=\"+1 555 0100\" group=\"false\" sent=\"2026-12-04T18:02:11Z\">\n  <text>hi</text>\n</switchboard>"
        ]
    );

    let restarted = start(&service, &config, &dir);
    restarted.catch_up().await;
    assert!(restarted.agent().delivered().is_empty());
}

#[tokio::test]
async fn an_unjoined_chat_counts_unread_until_joined() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, true);
    let (dir, config) = folder("unread", &[]);
    let delivery = start(&service, &config, &dir);
    for id in ["msg-1", "msg-2"] {
        arrive(
            &delivery,
            &service,
            "chat-123",
            from_them(id, "2026-12-04T18:01:00Z"),
        )
        .await;
    }
    arrive(
        &delivery,
        &service,
        "chat-123",
        message("msg-3", "me", "2026-12-04T18:02:00Z"),
    )
    .await;
    assert_eq!(delivery.unread("chat-123"), 2);
    assert!(delivery.agent().delivered().is_empty());
    assert_eq!(
        start(&service, &config, &dir).unread("chat-123"),
        0,
        "a restart resets it"
    );

    config.borrow_mut().join("linq", "chat-123").unwrap();
    assert_eq!(delivery.unread("chat-123"), 0);
    arrive(
        &delivery,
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
    let (dir, config) = folder("crash", &["chat-123"]);
    let crashed = FakeAgent {
        crashed: true,
        ..FakeAgent::default()
    };
    let path = dir.join("delivered.json");
    let delivery = Delivery::load("linq", &service, &config, crashed, &path).unwrap();
    let hello = from_them("msg-456", "2026-12-04T18:02:11Z");
    let delivering = arrive(&delivery, &service, "chat-123", hello);
    let taken = tokio::time::timeout(Duration::from_millis(10), delivering).await;
    assert!(taken.is_err(), "the agent never takes it");
    drop(delivery);

    let restarted = start(&service, &config, &dir);
    restarted.catch_up().await;
    assert_eq!(restarted.agent().delivered(), ["msg-456"]);
}

#[tokio::test]
async fn catch_up_delivers_what_was_missed_oldest_first() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let (dir, config) = folder("catch-up", &["chat-123"]);
    let delivery = start(&service, &config, &dir);
    // The first message seen sets when the chat counts as joined.
    arrive(
        &delivery,
        &service,
        "chat-123",
        from_them("msg-first", "2026-12-04T18:00:00Z"),
    )
    .await;

    // Arrived while switchboard was down, some late.
    let missed = [
        from_them("msg-before-join", "2026-12-04T17:59:00Z"),
        from_them("msg-c", "2026-12-04T18:03:00Z"),
        from_them("msg-b", "2026-12-04T18:02:00Z"),
        from_them("msg-a2", "2026-12-04T18:01:00Z"),
        from_them("msg-a1", "2026-12-04T18:01:00Z"),
        message("msg-mine", "me", "2026-12-04T18:04:00Z"),
    ];
    for message in &missed {
        service.push("chat-123", message.clone());
    }
    delivery.catch_up().await;
    let in_order = ["msg-first", "msg-a1", "msg-a2", "msg-b", "msg-c"];
    assert_eq!(delivery.agent().delivered(), in_order);

    // Running catches up again, then takes the same messages live: none is
    // delivered twice.
    let running = tokio::time::timeout(Duration::from_millis(10), delivery.run());
    assert!(running.await.is_err(), "run never ends");
    assert_eq!(delivery.agent().delivered(), in_order);

    // A late message older than ones delivered still arrives.
    arrive(
        &delivery,
        &service,
        "chat-123",
        from_them("msg-late", "2026-12-04T18:02:30Z"),
    )
    .await;
    assert_eq!(delivery.agent().delivered().last().unwrap(), "msg-late");
}
