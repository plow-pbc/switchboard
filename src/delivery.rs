//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a chat the
//! folder has joined, sent no earlier than the chat counts from in this
//! session, and not delivered since. It is recorded as delivered only once
//! the agent tool has taken it. The record is kept in memory: a restarted
//! session receives the folder's chats from when it started. A reaction
//! added wakes the agent the same way. Wakes queue in the order they
//! arrive, so receiving never waits for the agent to take one.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use tokio::sync::Notify;

use crate::agent::AgentTool;
use crate::provider::{Inbound, Message, Page, Provider, Reaction, instant};
use crate::tools::Joined;
use crate::wake;

/// How many of a chat's latest messages a catch-up reads.
const CATCH_UP_PAGE: usize = 50;
/// How many chats one lookup of whether a chat is a group reads per page.
const CHATS_PAGE: usize = 100;
/// How many times to try listening at startup, and how long apart.
const LISTEN_TRIES: usize = 5;
const LISTEN_RETRY: Duration = Duration::from_secs(60);

/// The delivery of one chat service's messages to one agent tool.
pub struct Delivery<'a, S, A> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: &'a S,
    /// The folder's joined chats.
    joined: &'a Joined,
    agent: A,
    /// The chat and id of each message and reaction queued, being given to
    /// the agent, or delivered, and whether it came again while queued or
    /// being given. An id is unique within its chat, so this outlives leaving
    /// and joining again.
    seen: RefCell<BTreeMap<(String, String), bool>>,
    /// The wakes not yet given to the agent, oldest first: each one's text,
    /// and the chat, id and time sent of a message or reaction's.
    queued: RefCell<VecDeque<(String, Option<[String; 3]>)>>,
    /// Notified when a wake is queued.
    ready: Notify,
}

impl<'a, S: Provider, A: AgentTool> Delivery<'a, S, A> {
    pub fn new(
        provider: impl Into<String>,
        service: &'a S,
        joined: &'a Joined,
        agent: A,
    ) -> Delivery<'a, S, A> {
        Delivery {
            provider: provider.into(),
            service,
            joined,
            agent,
            seen: RefCell::default(),
            queued: RefCell::default(),
            ready: Notify::new(),
        }
    }

    pub fn agent(&self) -> &A {
        &self.agent
    }

    /// Start listening if the folder has joined chats (else, or if that
    /// fails, `join` starts it), then deliver messages as they arrive and
    /// catch up when the service says to, which it does once it listens,
    /// until the process ends. Each `receive` runs to the end, never
    /// cancelled: it may be partway through downloading a message's
    /// attachments. Listening that fails is tried `LISTEN_TRIES` times,
    /// telling the agent if it gives up. Meanwhile the queue is given to the
    /// agent.
    pub async fn run(&mut self) {
        let this = &*self;
        let give = async {
            loop {
                this.give().await;
                this.ready.notified().await;
            }
        };
        tokio::join!(give, this.receive());
    }

    async fn receive(&self) {
        let mut failed = 0;
        while !self.joined.saved().is_empty()
            && let Err(error) = self.service.listen().await
        {
            eprintln!("switchboard: can't receive yet: {}", error.message);
            failed += 1;
            if failed == LISTEN_TRIES {
                let notice = format!(
                    "switchboard: couldn't start receiving {} messages. Call join to retry.",
                    self.provider
                );
                self.queued.borrow_mut().push_back((notice, None));
                self.ready.notify_one();
                break;
            }
            tokio::time::sleep(LISTEN_RETRY).await;
        }
        loop {
            match self.service.receive().await {
                Inbound::Message { chat_id, message } => self.arrived(&chat_id, &message).await,
                Inbound::Reaction { chat_id, reaction } => self.reacted(&chat_id, &reaction).await,
                Inbound::CatchUp => self.catch_up().await,
            }
        }
    }

    /// Read each caught-up chat's latest messages and queue the ones sent
    /// since it counts from that weren't delivered, oldest first. This finds
    /// messages that arrived while the listener was starting, or missed by
    /// it, or late.
    pub async fn catch_up(&self) {
        for chat_id in self.joined.to_catch_up() {
            let page = Page {
                limit: CATCH_UP_PAGE,
                cursor: None,
            };
            let mut messages = match self.service.history(&chat_id, page).await {
                Ok(listing) => listing.items,
                Err(error) => {
                    eprintln!("switchboard: can't catch up {chat_id}: {}", error.message);
                    continue;
                }
            };
            messages.sort_by_key(|m| (instant(&m.sent), m.id.clone()));
            for message in &messages {
                self.arrived(&chat_id, message).await;
            }
        }
    }

    /// Queue a message, live or from a catch-up, if it wakes the agent.
    pub async fn arrived(&self, chat_id: &str, message: &Message) {
        let render = |provider: &str, group| wake::render(provider, chat_id, group, message);
        let (id, from, sent) = (&message.id, &message.from, &message.sent);
        self.wake(chat_id, id, from, sent, render).await;
    }

    /// Queue a reaction added, live, if it wakes the agent.
    pub async fn reacted(&self, chat_id: &str, reaction: &Reaction) {
        let render = |provider: &str, group| wake::reaction(provider, chat_id, group, reaction);
        // With its message's id, as an event id is unique within its chat only.
        let id = &format!("{}/{}", reaction.message_id, reaction.id);
        self.wake(chat_id, id, &reaction.from, &reaction.sent, render)
            .await;
    }

    /// Queue what `render` gives if `id`, from `from` at `sent`, wakes the
    /// agent: it is from someone else, counts in its chat, and wasn't seen
    /// before. That is checked before the service is asked whether the chat
    /// is a group, since a catch-up sees mostly messages already delivered.
    async fn wake(
        &self,
        chat_id: &str,
        id: &str,
        from: &str,
        sent: &str,
        render: impl FnOnce(&str, bool) -> String,
    ) {
        if from == "me" || !self.counts(chat_id, sent) {
            return;
        }
        let key = (chat_id.to_owned(), id.to_owned());
        if let Some(again) = self.seen.borrow_mut().get_mut(&key) {
            *again = true;
            return;
        }
        self.seen.borrow_mut().insert(key, false);
        let group = self.is_group(chat_id).await;
        let text = render(&self.provider, group);
        let of = [chat_id, id, sent].map(str::to_owned);
        self.queued.borrow_mut().push_back((text, Some(of)));
        self.ready.notify_one();
    }

    /// Give the queued wakes to the agent one at a time. One the agent tool
    /// takes stays seen, as delivered. Whether it still counts is checked
    /// again last thing before: the chat may have been left since. One the
    /// agent didn't take is forgotten, so it can come again, unless it
    /// already came again while queued: then it's queued once more.
    pub async fn give(&self) {
        loop {
            let Some((text, of)) = self.queued.borrow_mut().pop_front() else {
                return;
            };
            let Some([chat_id, id, sent]) = of else {
                self.agent.deliver(&text).await;
                continue;
            };
            let counts = self.counts(&chat_id, &sent);
            if counts && self.agent.deliver(&text).await {
                continue;
            }
            let key = (chat_id.clone(), id.clone());
            if self.seen.borrow_mut().remove(&key) == Some(true) && counts {
                self.seen.borrow_mut().insert(key, false);
                self.queued
                    .borrow_mut()
                    .push_back((text, Some([chat_id, id, sent])));
            }
        }
    }

    /// Whether a message sent at `sent` counts in `chat_id`: the chat is
    /// joined and the message no earlier than it counts from.
    fn counts(&self, chat_id: &str, sent: &str) -> bool {
        let since = self.joined.since(chat_id);
        since.is_some_and(|since| instant(sent) >= instant(&since))
    }

    /// Whether a chat is a group, from the service's chat list. A chat the
    /// list doesn't show, or a list that fails, counts as not a group.
    async fn is_group(&self, chat_id: &str) -> bool {
        let mut cursor = None;
        loop {
            let page = Page {
                limit: CHATS_PAGE,
                cursor,
            };
            let Ok(listing) = self.service.list_chats(page).await else {
                return false;
            };
            if let Some(chat) = listing.items.iter().find(|chat| chat.id == chat_id) {
                return chat.group;
            }
            let Some(next) = listing.next_cursor else {
                return false;
            };
            cursor = Some(next);
        }
    }
}
