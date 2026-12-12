//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a chat the
//! folder has joined, sent no earlier than the chat counts from in this
//! session, and not delivered since. It is recorded as delivered only once
//! the agent tool has taken it. The record is kept in memory: a restarted
//! session receives the folder's chats from when it started. A reaction
//! added wakes the agent the same way.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use tokio::sync::{Mutex, mpsc};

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
const RETRYING: &str = "aren't connected yet; retrying. Call history to check for missed messages.";

/// The delivery of one chat service's messages to one agent tool.
pub struct Delivery<'a, S, A> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: &'a S,
    /// The folder's joined chats.
    joined: &'a Joined,
    agent: Rc<A>,
    /// Held while the agent tool is given a wake, which it takes one at a
    /// time.
    turn: Rc<Mutex<()>>,
    /// The ids of the messages and reactions delivered, by chat id. An id is
    /// unique within its chat, so a set outlives leaving and joining again.
    delivered: BTreeMap<String, BTreeSet<String>>,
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
            agent: Rc::new(agent),
            turn: Rc::default(),
            delivered: BTreeMap::new(),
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
    /// telling the agent first and at the end. Notices queue for the agent
    /// in order, and nothing waits for one to be taken.
    pub async fn run(&mut self) {
        let (tell, mut told) = mpsc::unbounded_channel();
        let (agent, turn) = (self.agent.clone(), self.turn.clone());
        let provider = self.provider.clone();
        let notices = async move {
            while let Some(news) = told.recv().await {
                let _turn = turn.lock().await;
                let notice = format!("switchboard: incoming {provider} messages {news}");
                agent.deliver(&notice).await;
            }
        };
        tokio::join!(notices, self.listen_then_receive(tell));
    }

    /// `run`'s listening and receiving, telling the agent through `tell`.
    async fn listen_then_receive(&mut self, tell: mpsc::UnboundedSender<&str>) {
        let mut failed = 0;
        while !self.joined.saved().is_empty()
            && let Err(error) = self.service.listen().await
        {
            eprintln!("switchboard: can't receive yet: {}", error.message);
            failed += 1;
            if failed == 1 {
                let _ = tell.send(RETRYING);
            }
            if failed == LISTEN_TRIES {
                let _ = tell.send("gave up connecting; call join to retry.");
                break;
            }
            tokio::time::sleep(LISTEN_RETRY).await;
        }
        if (1..LISTEN_TRIES).contains(&failed) && !self.joined.saved().is_empty() {
            let _ = tell.send("are connected.");
        }
        loop {
            match self.service.receive().await {
                Inbound::Message { chat_id, message } => self.arrived(&chat_id, &message).await,
                Inbound::Reaction { chat_id, reaction } => self.reacted(&chat_id, &reaction).await,
                Inbound::CatchUp => self.catch_up().await,
            }
        }
    }

    /// Read each caught-up chat's latest messages and deliver the ones sent
    /// since it counts from that weren't delivered, oldest first. This finds
    /// messages that arrived while the listener was starting, or missed by
    /// it, or late.
    pub async fn catch_up(&mut self) {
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

    /// Deliver a message, live or from a catch-up, if it wakes the agent.
    pub async fn arrived(&mut self, chat_id: &str, message: &Message) {
        let render = |provider: &str, group| wake::render(provider, chat_id, group, message);
        let (id, from, sent) = (&message.id, &message.from, &message.sent);
        self.wake(chat_id, id, from, sent, render).await;
    }

    /// Deliver a reaction added, live, if it wakes the agent.
    pub async fn reacted(&mut self, chat_id: &str, reaction: &Reaction) {
        let render = |provider: &str, group| wake::reaction(provider, chat_id, group, reaction);
        // With its message's id, as an event id is unique within its chat only.
        let id = &format!("{}/{}", reaction.message_id, reaction.id);
        self.wake(chat_id, id, &reaction.from, &reaction.sent, render)
            .await;
    }

    /// Wake the agent with what `render` gives if `id` wakes it, and record
    /// it delivered once the agent tool has taken it. That is checked before
    /// the service is asked whether the chat is a group, since a catch-up sees
    /// mostly messages already delivered, and again last thing before the
    /// wake: the chat may have been left while a service call waited.
    async fn wake(
        &mut self,
        chat_id: &str,
        id: &str,
        from: &str,
        sent: &str,
        render: impl FnOnce(&str, bool) -> String,
    ) {
        if !self.is_new(chat_id, id, from, sent) {
            return;
        }
        let group = self.is_group(chat_id).await;
        let text = render(&self.provider, group);
        let _turn = self.turn.lock().await;
        if self.is_new(chat_id, id, from, sent) && self.agent.deliver(&text).await {
            let ids = self.delivered.entry(chat_id.to_owned()).or_default();
            ids.insert(id.to_owned());
        }
    }

    /// Whether `id`, from `from` at `sent`, wakes the agent: it is from
    /// someone else, in a joined chat, no earlier than the chat counts from,
    /// and not delivered yet.
    fn is_new(&self, chat_id: &str, id: &str, from: &str, sent: &str) -> bool {
        let Some(since) = self.joined.since(chat_id) else {
            return false;
        };
        let delivered = self.delivered.get(chat_id);
        let delivered = delivered.is_some_and(|ids| ids.contains(id));
        from != "me" && instant(sent) >= instant(&since) && !delivered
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
