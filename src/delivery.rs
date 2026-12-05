//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a chat this
//! session has joined, sent no earlier than the chat was joined, and not
//! delivered since. It is recorded as delivered only once the agent tool has
//! taken it. The record is kept in memory: a restarted session receives
//! nothing until it joins again.

use std::collections::{BTreeMap, VecDeque};

use crate::agent::AgentTool;
use crate::chat::{ChatService, Inbound, Message, Page, instant};
use crate::tools::Joined;
use crate::wake;

/// How many of a chat's latest messages a catch-up reads.
const CATCH_UP_PAGE: usize = 50;
/// How many delivered message ids are kept per chat: more than a catch-up
/// reads, so a catch-up never repeats a message.
const REMEMBERED: usize = 200;
/// How many chats one lookup of whether a chat is a group reads per page.
const CHATS_PAGE: usize = 100;

/// What is kept about a joined chat.
struct Record {
    /// When the chat was joined, as an RFC 3339 timestamp. Joining again
    /// changes it and starts the record afresh.
    joined: String,
    /// The latest message ids delivered, oldest first.
    delivered: VecDeque<String>,
}

/// The delivery of one chat service's messages to one agent tool.
pub struct Delivery<'a, S, A> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: &'a S,
    /// The session's joined chats.
    joined: &'a Joined,
    agent: A,
    /// Keyed by chat id.
    records: BTreeMap<String, Record>,
}

impl<'a, S: ChatService, A: AgentTool> Delivery<'a, S, A> {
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
            records: BTreeMap::new(),
        }
    }

    pub fn agent(&self) -> &A {
        &self.agent
    }

    /// Catch up, then deliver messages as they arrive, until the process
    /// ends. Each `receive` runs to the end, never cancelled: it may be
    /// partway through downloading a message's attachments.
    pub async fn run(&mut self) {
        self.catch_up().await;
        loop {
            match self.service.receive().await {
                Inbound::Message { chat_id, message } => self.arrived(&chat_id, &message).await,
                Inbound::CatchUp => self.catch_up().await,
            }
        }
    }

    /// Read each joined chat's latest messages and deliver the ones sent
    /// since it was joined that weren't delivered, oldest first. This finds
    /// messages that arrived while the listener was starting, or missed by
    /// it, or late.
    pub async fn catch_up(&mut self) {
        let chat_ids: Vec<String> = self.joined.borrow().keys().cloned().collect();
        self.records.retain(|chat_id, _| chat_ids.contains(chat_id));
        for chat_id in chat_ids {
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

    /// When a chat was joined, or `None` if it isn't joined now. A record
    /// from an earlier join is started afresh.
    fn joined_at(&mut self, chat_id: &str) -> Option<String> {
        let joined = self.joined.borrow().get(chat_id)?.clone();
        let record = self
            .records
            .entry(chat_id.to_owned())
            .or_insert_with(|| Record {
                joined: joined.clone(),
                delivered: VecDeque::new(),
            });
        if record.joined != joined {
            *record = Record {
                joined: joined.clone(),
                delivered: VecDeque::new(),
            };
        }
        Some(joined)
    }

    /// Deliver a message, live or from a catch-up, if it wakes the agent.
    /// That is checked before the service is asked whether the chat is a
    /// group, since a catch-up sees mostly messages already delivered, and
    /// again last thing before the wake: the chat may have been left while a
    /// service call waited.
    pub async fn arrived(&mut self, chat_id: &str, message: &Message) {
        if !self.is_new(chat_id, message) {
            return;
        }
        let group = self.is_group(chat_id).await;
        if !self.is_new(chat_id, message) {
            return;
        }
        let wake = wake::render(&self.provider, chat_id, group, message);
        // Typing starts with the wake, as an ACP turn ends only after the
        // reply. A service may refuse it (Linq does in groups).
        let (taken, _) = tokio::join!(
            self.agent.deliver(&wake),
            self.service.start_typing(chat_id)
        );
        if taken {
            self.mark_delivered(chat_id, &message.id);
        }
    }

    /// Whether a message wakes the agent: it is from someone else, in a
    /// joined chat, sent no earlier than the join, and not delivered yet.
    fn is_new(&mut self, chat_id: &str, message: &Message) -> bool {
        let Some(joined) = self.joined_at(chat_id) else {
            return false;
        };
        let delivered = self.records[chat_id].delivered.contains(&message.id);
        message.from != "me" && instant(&message.sent) >= instant(&joined) && !delivered
    }

    fn mark_delivered(&mut self, chat_id: &str, message_id: &str) {
        if let Some(record) = self.records.get_mut(chat_id) {
            record.delivered.push_back(message_id.to_owned());
            if record.delivered.len() > REMEMBERED {
                record.delivered.pop_front();
            }
        }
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
