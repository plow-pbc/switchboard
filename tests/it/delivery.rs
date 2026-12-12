//! Delivery, from the fake chat service to a fake agent tool.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use serde_json::json;
use switchboard::agent::AgentTool;
use switchboard::config::{self, Config};
use switchboard::delivery::Delivery;
use switchboard::error::{Code, ToolError};
use switchboard::provider::{Inbound, Message, Provider, Reaction};
use switchboard::tools::{Joined, Tools};
use tokio::sync::Notify;

use crate::fake::{FakeProvider, message};

/// An agent tool that takes every wake at once, but one it holds.
#[derive(Default)]
struct FakeAgent {
    wakes: RefCell<Vec<String>>,
    /// The next wake is taken once this is notified.
    hold: RefCell<Option<Rc<Notify>>>,
}

impl AgentTool for FakeAgent {
    async fn deliver(&self, wake: &str) -> bool {
        let hold = self.hold.borrow_mut().take();
        if let Some(release) = hold {
            release.notified().await;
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
    delivery.give().await;
}

#[tokio::test]
async fn a_message_in_a_joined_chat_wakes_the_agent_once() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let joined = joins(JOINED, true);
    let mut delivery = start(&service, &joined);

    // It comes in live, again live, and in history.
    let hello = from_them("msg-456", "2026-12-04T18:02:11Z");
    arrive(&mut delivery, &service, "chat-123", hello.clone()).await;
    delivery.arrived("chat-123", &hello).await;
    delivery.give().await;
    delivery.catch_up().await;
    delivery.give().await;
    assert_eq!(
        *delivery.agent().wakes.borrow(),
        [
            "<switchboard provider=\"linq\" chat_id=\"chat-123\" message_id=\"msg-456\" from=\"+1 555 0100\" group=\"false\" sent=\"2026-12-04T18:02:11Z\">\n  <text>hi</text>\n</switchboard>"
        ]
    );
    assert!(service.typing_calls().is_empty(), "no reply may come");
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
    delivery.give().await;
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
    delivery.give().await;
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
    let delivery = start(&service, &joined);
    service.push("chat-123", from_them("msg-1", "2026-12-04T18:01:00Z"));

    joined.join("chat-123", "2026-12-04T18:03:00Z").unwrap();
    delivery.catch_up().await;
    delivery.give().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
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
    delivery.give().await;
    // Sent while left, and late: still not delivered.
    delivery.arrived("chat-123", &left).await;
    delivery.give().await;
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
    delivery.give().await;
    assert_eq!(delivery.agent().delivered(), ["msg-1"]);
}

/// A session in the folder of `path`: its tools, each with a fake service of
/// its own, as each session has its own listener.
fn session(path: &std::path::Path) -> Tools<FakeProvider> {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    Tools::new("linq", service, Config::load(path).unwrap())
}

async fn join_chat(tools: &Tools<FakeProvider>, chat_id: &str) {
    let chat = json!({"provider": "linq", "chat_id": chat_id});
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
    start(tools.service(), tools.joined())
}

#[tokio::test]
async fn every_session_in_the_folder_receives_its_saved_chats() {
    let path = crate::config_file();
    let (first, second) = (session(&path), session(&path));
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
async fn a_session_that_sends_or_reacts_without_joining_is_not_woken_by_the_reply() {
    let text = json!({"provider": "linq", "chat_id": "chat-123", "text": "Stuck: which branch?"});
    let react =
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": "👍"});
    for (tool, arguments) in [("send", text), ("react", react)] {
        let path = crate::config_file();
        let sender = session(&path);
        let mut sessions = [(&sender, delivery(&sender))];

        sender.call(tool, &arguments).await.unwrap().unwrap();
        text_all(&mut sessions, "chat-123", "msg-reply").await;

        assert!(sessions[0].1.agent().delivered().is_empty(), "{tool}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[linq]\n",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn a_text_sent_just_before_the_join_does_not_wake() {
    // Whether another session in the folder saved the chat after this one
    // started: either way the chat counts from this session's own join.
    for saved_elsewhere in [false, true] {
        let path = crate::config_file();
        let tools = session(&path);
        let mut sessions = [(&tools, delivery(&tools))];
        if saved_elsewhere {
            switchboard::config::save_joined(&path, "linq", "chat-123", true).unwrap();
        }
        // Sent a moment before the join, most likely in the same second.
        let before = from_them("msg-before", &config::now());
        tokio::time::sleep(Duration::from_millis(10)).await;
        join_chat(&tools, "chat-123").await;

        let (_, delivery) = &mut sessions[0];
        arrive(delivery, tools.service(), "chat-123", before).await;
        delivery.catch_up().await;
        delivery.give().await;
        text_all(&mut sessions, "chat-123", "msg-after").await;
        let delivered = sessions[0].1.agent().delivered();
        assert_eq!(
            delivered,
            ["msg-after"],
            "saved elsewhere: {saved_elsewhere}"
        );
    }
}

#[tokio::test]
async fn an_old_message_seen_again_does_not_wake_again() {
    let path = crate::config_file();
    let tools = session(&path);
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
    delivery.give().await;
    assert_eq!(delivery.agent().delivered(), ids);
}

#[tokio::test]
async fn a_restarted_session_receives_the_saved_chats_from_its_start() {
    let path = crate::config_file();
    {
        let before = session(&path);
        join_chat(&before, "chat-123").await;
        let mut sessions = [(&before, delivery(&before))];
        text_all(&mut sessions, "chat-123", "msg-1").await;
        assert_eq!(sessions[0].1.agent().delivered(), ["msg-1"]);
    }

    // msg-2 was sent while no session ran.
    let down = from_them("msg-2", &config::now());
    tokio::time::sleep(Duration::from_millis(10)).await;
    let restarted = session(&path);
    let mut sessions = [(&restarted, delivery(&restarted))];
    // msg-1 and msg-2 are in the chat's history, and also come late.
    for message in [from_them("msg-1", "2026-12-04T18:01:00Z"), down] {
        restarted.service().push("chat-123", message);
        receive(&mut sessions[0].1, restarted.service()).await;
    }
    sessions[0].1.catch_up().await;
    sessions[0].1.give().await;
    text_all(&mut sessions, "chat-123", "msg-3").await;
    assert_eq!(sessions[0].1.agent().delivered(), ["msg-3"]);
}

#[tokio::test]
async fn a_leave_list_chats_sees_ends_catch_up_even_after_a_rejoin_elsewhere() {
    let path = crate::config_file();
    let (tools, other) = (session(&path), session(&path));
    join_chat(&tools, "chat-123").await;
    let delivery = delivery(&tools);

    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    other.call("leave", &chat).await.unwrap().unwrap();
    let listed = tools.call("list_chats", &json!({})).await.unwrap().unwrap();
    assert_eq!(listed["chats"][0]["joined"], false);
    let left = from_them("msg-left", &config::now());
    tools.service().push("chat-123", left);
    tokio::time::sleep(Duration::from_millis(10)).await;
    other.call("join", &chat).await.unwrap().unwrap();

    delivery.catch_up().await;
    delivery.give().await;
    assert!(delivery.agent().delivered().is_empty());
}

#[tokio::test]
async fn each_reaction_added_by_someone_else_wakes_once() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, true);
    let joined = joins(JOINED, true);
    let delivery = start(&service, &joined);
    let reacted = |id: &str, from: &str, sent: &str| Reaction {
        id: id.to_owned(),
        from: from.to_owned(),
        sent: sent.to_owned(),
        emoji: "👍".to_owned(),
        message_id: format!("msg-{id}"),
        // Quoted to 80 characters, escaped.
        text: format!("{}<bc", "a".repeat(78)),
    };
    let (them, at) = ("+1 555 0100", "2026-12-04T18:05:00Z");

    // Delivered once, though the event comes twice; not the agent's own, nor
    // one from before the join.
    let like = reacted("1", them, at);
    let early = reacted("3", them, "2026-12-04T17:00:00Z");
    for reaction in [&like, &like, &reacted("2", "me", at), &early] {
        delivery.reacted("chat-123", reaction).await;
        delivery.give().await;
    }

    let wake = format!(
        "<switchboard provider=\"linq\" chat_id=\"chat-123\" message_id=\"msg-1\" from=\"+1 555 0100\" group=\"true\" reaction=\"👍\">{}&lt;b</switchboard>\nThis is a reaction to the message quoted, not a message: no reply is needed unless it changes what you are doing. To reply, use send (chat_id chat-123); text written here is not sent.\nIf you'll reply, call typing on this chat first, alone, before any other work; not alongside send.",
        "a".repeat(78)
    );
    assert_eq!(*delivery.agent().wakes.borrow(), [wake]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_start_is_tried_up_to_five_times_then_told() {
    let gave_up = "switchboard: couldn't start receiving linq messages. Call join to retry.";
    for (failures, listens, notices) in [(1, 2, vec![]), (5, 5, vec![gave_up])] {
        let service = FakeProvider::new();
        service.add_chat("chat-123", None, false);
        let joined = joins(JOINED, true);
        let mut delivery = start(&service, &joined);
        let started = tokio::time::Instant::now();
        let failing = async {
            for n in 0..failures {
                service.fail_next_call(ToolError::new(Code::OperationFailed, "no tunnel"));
                // Halfway to the next try.
                tokio::time::sleep_until(started + Duration::from_secs(60 * n + 30)).await;
            }
        };
        let running = tokio::time::timeout(Duration::from_secs(600), delivery.run());
        assert!(tokio::join!(failing, running).1.is_err(), "run never ends");
        assert_eq!(*delivery.agent().wakes.borrow(), notices);
        assert_eq!(service.calls(), listens, "listens only: no history read");
    }
}

#[tokio::test(start_paused = true)]
async fn receiving_goes_on_while_the_agent_holds_a_wake() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    let joined = joins(JOINED, true);
    joined.join("chat-456", JOINED).unwrap();
    let mut delivery = start(&service, &joined);
    let release = Rc::new(Notify::new());
    *delivery.agent().hold.borrow_mut() = Some(release.clone());
    let wait = || tokio::time::sleep(Duration::from_secs(1));

    let driving = async {
        // msg-1 is held by the agent while the rest arrive and a catch-up
        // sees all three again.
        service.push("chat-123", from_them("msg-1", "2026-12-04T18:01:00Z"));
        service.push("chat-456", from_them("msg-x", "2026-12-04T18:02:00Z"));
        service.push("chat-123", from_them("msg-2", "2026-12-04T18:03:00Z"));
        service.catch_up();
        wait().await;
        // The listen, a group lookup for each wake queued, none for a
        // duplicate, and the catch-up's two histories.
        assert_eq!(service.calls(), 6);

        // Left while queued: skipped, and not recorded, so a rejoin's
        // catch-up offers it again.
        joined.leave("chat-456").unwrap();
        release.notify_one();
        wait().await;
        joined.join("chat-456", JOINED).unwrap();
        service.catch_up();
        wait().await;
    };
    let running = tokio::time::timeout(Duration::from_secs(10), delivery.run());
    assert!(tokio::join!(running, driving).0.is_err(), "run never ends");
    assert_eq!(delivery.agent().delivered(), ["msg-1", "msg-2", "msg-x"]);
}
