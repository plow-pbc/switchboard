//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a chat the
//! folder has joined, sent no earlier than the chat counts from in this
//! session, and not delivered since. So does a reaction, if in a group it is
//! on one of the agent's own messages. It is recorded as delivered only once
//! the agent tool has taken it. The record is kept in memory: a restarted
//! session receives the folder's chats from when it started.

use std::collections::{BTreeMap, BTreeSet};

use crate::agent::AgentTool;
use crate::provider::{Inbound, Message, Page, Provider, Reaction, instant};
use crate::tools::Joined;
use crate::wake;

/// How many of a chat's latest messages a catch-up reads.
const CATCH_UP_PAGE: usize = 50;
/// How many chats one lookup of whether a chat is a group reads per page.
const CHATS_PAGE: usize = 100;

/// The delivery of one chat service's messages to one agent tool.
pub struct Delivery<'a, S, A> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: &'a S,
    /// The folder's joined chats.
    joined: &'a Joined,
    agent: A,
    /// The ids of the messages and reaction events delivered, by chat id. An
    /// id is unique within its chat, so a set outlives leaving and joining
    /// again.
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
            agent,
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
    /// attachments.
    pub async fn run(&mut self) {
        if !self.joined.to_catch_up().is_empty()
            && let Err(error) = self.service.listen().await
        {
            eprintln!("switchboard: can't receive yet: {}", error.message);
        }
        loop {
            match self.service.receive().await {
                Inbound::Message { chat_id, message } => self.arrived(&chat_id, &message).await,
                Inbound::Reaction {
                    chat_id,
                    id,
                    sent,
                    reaction,
                    message,
                } => {
                    let reacted = self.reacted(&chat_id, &id, &sent, &reaction, &message);
                    reacted.await;
                }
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
    /// That is checked before the service is asked whether the chat is a
    /// group, since a catch-up sees mostly messages already delivered, and
    /// again last thing before the wake: the chat may have been left while a
    /// service call waited.
    pub async fn arrived(&mut self, chat_id: &str, message: &Message) {
        let new =
            |delivery: &Self| delivery.is_new(chat_id, &message.id, &message.from, &message.sent);
        if !new(self) {
            return;
        }
        let group = self.is_group(chat_id).await;
        if !new(self) {
            return;
        }
        let wake = wake::render(&self.provider, chat_id, group, message);
        self.wake(chat_id, &message.id, &wake).await;
    }

    /// Deliver reaction event `id`, left on `message`, if it wakes the
    /// agent: in a group, only one on the agent's own message does.
    pub async fn reacted(
        &mut self,
        chat_id: &str,
        id: &str,
        sent: &str,
        reaction: &Reaction,
        message: &Message,
    ) {
        let new = |delivery: &Self| delivery.is_new(chat_id, id, &reaction.from, sent);
        if !new(self) {
            return;
        }
        if message.from != "me" && self.is_group(chat_id).await {
            return;
        }
        if !new(self) {
            return;
        }
        let wake = wake::reaction(&self.provider, chat_id, reaction, message);
        self.wake(chat_id, id, &wake).await;
    }

    /// Wake the agent, and once it has taken the wake record `id` delivered.
    async fn wake(&mut self, chat_id: &str, id: &str, wake: &str) {
        if self.agent.deliver(wake).await {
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
