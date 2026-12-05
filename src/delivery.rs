//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a chat joined
//! in `switchboard.toml`, sent no earlier than the chat was joined, and not
//! delivered since. It is recorded as delivered only once the agent tool has
//! taken it, and the record is saved to a file, so a restart catches up
//! without repeats and a crash before the agent takes a message repeats it
//! rather than losing it.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::AgentTool;
use crate::chat::{ChatService, Inbound, Message, Page, instant};
use crate::config::{self, Config};
use crate::wake;

/// How many of a chat's latest messages a catch-up reads.
const CATCH_UP_PAGE: usize = 50;
/// How many delivered message ids are kept per chat: more than a catch-up
/// reads, so a catch-up never repeats a message.
const REMEMBERED: usize = 200;
/// How many chats one lookup of whether a chat is a group reads per page.
const CHATS_PAGE: usize = 100;

/// What is saved about a joined chat.
#[derive(Serialize, Deserialize)]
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
    /// Which chats are joined.
    config: &'a RefCell<Config>,
    agent: A,
    /// Where `records` is saved.
    path: PathBuf,
    /// Keyed by chat id.
    records: RefCell<BTreeMap<String, Record>>,
    /// Messages that arrived in each chat not joined since switchboard
    /// started.
    unread: RefCell<BTreeMap<String, usize>>,
    /// Whether each chat looked up so far is a group.
    groups: RefCell<BTreeMap<String, bool>>,
}

impl<'a, S: ChatService, A: AgentTool> Delivery<'a, S, A> {
    /// Start with the records saved at `path`; no file means none.
    pub fn load(
        provider: impl Into<String>,
        service: &'a S,
        config: &'a RefCell<Config>,
        agent: A,
        path: &Path,
    ) -> Result<Delivery<'a, S, A>, String> {
        let records = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("can't parse {}: {e}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("can't read {}: {e}", path.display())),
        };
        Ok(Delivery {
            provider: provider.into(),
            service,
            config,
            agent,
            path: path.to_owned(),
            records: RefCell::new(records),
            unread: RefCell::default(),
            groups: RefCell::default(),
        })
    }

    pub fn agent(&self) -> &A {
        &self.agent
    }

    /// Messages that arrived in a chat while it wasn't joined; none once
    /// it is.
    pub fn unread(&self, chat_id: &str) -> usize {
        if self.is_joined(chat_id) {
            return 0;
        }
        self.unread.borrow().get(chat_id).copied().unwrap_or(0)
    }

    /// Catch up, then deliver messages as they arrive, until the process
    /// ends. Each `receive` runs to the end, never cancelled: it may be
    /// partway through downloading a message's attachments.
    pub async fn run(&self) {
        self.catch_up().await;
        loop {
            match self.service.receive().await {
                Inbound::Message { chat_id, message } => self.arrived(&chat_id, &message).await,
                Inbound::Reconnected => self.catch_up().await,
            }
        }
    }

    /// Read each joined chat's latest messages and deliver the ones sent
    /// since it was joined that weren't delivered, oldest first. This finds
    /// messages that arrived while switchboard was down or arrived late.
    pub async fn catch_up(&self) {
        let chat_ids = self.config.borrow().joined_chats(&self.provider).to_vec();
        self.records
            .borrow_mut()
            .retain(|chat_id, _| chat_ids.contains(chat_id));
        // Record every chat's join time before waiting on anything, so a chat
        // joined by hand counts from now, not from when its turn comes.
        for chat_id in &chat_ids {
            self.joined_at(chat_id);
        }
        self.save_or_warn();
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
                self.deliver_if_new(&chat_id, message).await;
            }
        }
    }

    /// Deliver a message that just arrived, or count it unread when its
    /// chat isn't joined.
    pub async fn arrived(&self, chat_id: &str, message: &Message) {
        if self.is_joined(chat_id) {
            self.deliver_if_new(chat_id, message).await;
        } else if message.from != "me" {
            *self
                .unread
                .borrow_mut()
                .entry(chat_id.to_owned())
                .or_default() += 1;
        }
    }

    fn is_joined(&self, chat_id: &str) -> bool {
        self.config.borrow().is_joined(&self.provider, chat_id)
    }

    /// When a chat was joined, or `None` if it isn't joined now. A record
    /// from an earlier join is started afresh. A chat added to
    /// `switchboard.toml` by hand counts as joined from when delivery first
    /// sees it.
    fn joined_at(&self, chat_id: &str) -> Option<String> {
        let config = self.config.borrow();
        if !config.is_joined(&self.provider, chat_id) {
            return None;
        }
        self.unread.borrow_mut().remove(chat_id);
        let joined = config.joined_at(&self.provider, chat_id);
        let mut records = self.records.borrow_mut();
        let record = records.entry(chat_id.to_owned()).or_insert_with(|| Record {
            joined: joined.map_or_else(config::now, str::to_owned),
            delivered: VecDeque::new(),
        });
        if let Some(joined) = joined.filter(|joined| *joined != record.joined) {
            *record = Record {
                joined: joined.to_owned(),
                delivered: VecDeque::new(),
            };
        }
        Some(record.joined.clone())
    }

    /// Deliver a message if it wakes the agent. Whether its chat is still
    /// joined is checked last thing before the wake: the chat may have been
    /// left while an earlier wake or a service call waited.
    async fn deliver_if_new(&self, chat_id: &str, message: &Message) {
        let group = self.is_group(chat_id).await;
        let Some(joined) = self.joined_at(chat_id) else {
            return;
        };
        let delivered = self.records.borrow()[chat_id]
            .delivered
            .contains(&message.id);
        if message.from == "me" || instant(&message.sent) < instant(&joined) || delivered {
            return;
        }
        let wake = wake::render(&self.provider, chat_id, group, message);
        self.agent.deliver(&wake).await;
        self.mark_delivered(chat_id, &message.id);
        // Typing is a courtesy: a service that refuses it (Linq does in
        // groups) must not hold up the next wake.
        self.service.start_typing(chat_id).await.ok();
    }

    fn mark_delivered(&self, chat_id: &str, message_id: &str) {
        if let Some(record) = self.records.borrow_mut().get_mut(chat_id) {
            record.delivered.push_back(message_id.to_owned());
            if record.delivered.len() > REMEMBERED {
                record.delivered.pop_front();
            }
        }
        // The message is with the agent: if the record isn't saved, a
        // restart shows it again.
        self.save_or_warn();
    }

    /// Whether a chat is a group, from the service's chat list. A chat the
    /// list doesn't show, or a list that fails, counts as not a group.
    async fn is_group(&self, chat_id: &str) -> bool {
        let mut cursor = None;
        loop {
            if let Some(&group) = self.groups.borrow().get(chat_id) {
                return group;
            }
            let page = Page {
                limit: CHATS_PAGE,
                cursor,
            };
            let Ok(listing) = self.service.list_chats(page).await else {
                return false;
            };
            let mut groups = self.groups.borrow_mut();
            for chat in listing.items {
                groups.insert(chat.id, chat.group);
            }
            cursor = match listing.next_cursor {
                Some(next) => Some(next),
                None => return groups.get(chat_id).copied().unwrap_or(false),
            };
        }
    }

    /// Save the records through a temporary file, so a failed save leaves
    /// the old file whole. Delivery goes on either way.
    fn save_or_warn(&self) {
        let text = serde_json::to_string(&*self.records.borrow())
            .expect("a map of strings and string lists is valid JSON");
        let temp = self.path.with_extension("tmp");
        let written = fs::write(&temp, text).and_then(|()| fs::rename(&temp, &self.path));
        if let Err(e) = written {
            eprintln!("switchboard: couldn't save {}: {e}", self.path.display());
        }
    }
}
