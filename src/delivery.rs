//! Delivery: waking the agent with each incoming message once, in order.
//!
//! A message wakes the agent when it is from someone else, in a joined
//! chat, sent at or after the chat was joined, and not delivered before. It
//! is recorded as delivered only once the agent tool has taken it, and the
//! record is saved to a file, so a restart catches up without repeats and a
//! crash before the agent takes a message repeats it rather than losing it.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::agent::AgentTool;
use crate::chat::{ChatService, Inbound, Message, Page};
use crate::error::{Code, ToolError};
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
struct JoinedChat {
    /// When it was joined, as an RFC 3339 timestamp: older messages never wake.
    joined: String,
    /// The latest message ids delivered, oldest first.
    delivered: VecDeque<String>,
}

/// The delivery of one chat service's messages to one agent tool.
pub struct Delivery<'a, S, A> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: &'a S,
    agent: A,
    /// Where `joined` is saved.
    path: PathBuf,
    /// Keyed by chat id.
    joined: RefCell<BTreeMap<String, JoinedChat>>,
    /// Messages that arrived in each chat not joined since switchboard
    /// started.
    unread: RefCell<BTreeMap<String, usize>>,
    /// Whether each chat looked up so far is a group.
    groups: RefCell<BTreeMap<String, bool>>,
}

impl<'a, S: ChatService, A: AgentTool> Delivery<'a, S, A> {
    /// Start with the joined chats saved at `path`; no file means none.
    pub fn load(
        provider: impl Into<String>,
        service: &'a S,
        agent: A,
        path: &Path,
    ) -> Result<Delivery<'a, S, A>, String> {
        let joined = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| format!("can't parse {}: {e}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("can't read {}: {e}", path.display())),
        };
        Ok(Delivery {
            provider: provider.into(),
            service,
            agent,
            path: path.to_owned(),
            joined: RefCell::new(joined),
            unread: RefCell::default(),
            groups: RefCell::default(),
        })
    }

    pub fn agent(&self) -> &A {
        &self.agent
    }

    /// Wake the agent with a chat's messages sent from `at` (an RFC 3339
    /// timestamp, usually [`now`]) on, and clear its unread count. Joining a
    /// joined chat changes nothing.
    pub fn join(&self, chat_id: &str, at: &str) -> Result<(), ToolError> {
        self.unread.borrow_mut().remove(chat_id);
        if self.joined.borrow().contains_key(chat_id) {
            return Ok(());
        }
        let chat = JoinedChat {
            joined: at.to_owned(),
            delivered: VecDeque::new(),
        };
        self.joined.borrow_mut().insert(chat_id.to_owned(), chat);
        self.save()
            .map_err(|message| ToolError::new(Code::OperationFailed, message))
    }

    /// Stop waking the agent with a chat's messages.
    pub fn leave(&self, chat_id: &str) -> Result<(), ToolError> {
        if self.joined.borrow_mut().remove(chat_id).is_none() {
            return Ok(());
        }
        self.save()
            .map_err(|message| ToolError::new(Code::OperationFailed, message))
    }

    pub fn unread(&self, chat_id: &str) -> usize {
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

    /// Read each joined chat's latest messages and deliver the ones that
    /// wake the agent and weren't delivered, oldest first. This finds
    /// messages that arrived while switchboard was down or arrived late.
    pub async fn catch_up(&self) {
        let chat_ids: Vec<String> = self.joined.borrow().keys().cloned().collect();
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
            messages.sort_by(|a, b| (&a.sent, &a.id).cmp(&(&b.sent, &b.id)));
            for message in &messages {
                self.deliver_if_new(&chat_id, message).await;
            }
        }
    }

    /// Deliver a message that just arrived, or count it unread when its
    /// chat isn't joined.
    pub async fn arrived(&self, chat_id: &str, message: &Message) {
        let joined = self.joined.borrow().contains_key(chat_id);
        if !joined && message.from != "me" {
            *self
                .unread
                .borrow_mut()
                .entry(chat_id.to_owned())
                .or_default() += 1;
        }
        self.deliver_if_new(chat_id, message).await;
    }

    async fn deliver_if_new(&self, chat_id: &str, message: &Message) {
        if !self.wakes(chat_id, message) {
            return;
        }
        let group = self.is_group(chat_id).await;
        let wake = wake::render(&self.provider, chat_id, group, message);
        self.agent.deliver(&wake).await;
        self.mark_delivered(chat_id, &message.id);
        // Typing is a courtesy: a service that refuses it (Linq does in
        // groups) must not hold up the next wake.
        self.service.start_typing(chat_id).await.ok();
    }

    fn wakes(&self, chat_id: &str, message: &Message) -> bool {
        let joined = self.joined.borrow();
        joined.get(chat_id).is_some_and(|chat| {
            message.from != "me"
                && message.sent >= chat.joined
                && !chat.delivered.contains(&message.id)
        })
    }

    fn mark_delivered(&self, chat_id: &str, message_id: &str) {
        if let Some(chat) = self.joined.borrow_mut().get_mut(chat_id) {
            chat.delivered.push_back(message_id.to_owned());
            if chat.delivered.len() > REMEMBERED {
                chat.delivered.pop_front();
            }
        }
        // The message is with the agent: if the record isn't saved, a
        // restart shows it again.
        if let Err(message) = self.save() {
            eprintln!("switchboard: {message}");
        }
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

    /// Save the joined chats through a temporary file, so a failed save
    /// leaves the old record whole.
    fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string(&*self.joined.borrow())
            .expect("a map of strings and string lists is valid JSON");
        let temp = self.path.with_extension("tmp");
        let written = fs::write(&temp, text).and_then(|()| fs::rename(&temp, &self.path));
        written.map_err(|e| format!("Couldn't save {}: {e}.", self.path.display()))
    }
}

/// The current time as an RFC 3339 timestamp in UTC, such as
/// `2026-12-04T18:02:11Z`: the form chat services stamp messages with.
pub fn now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    timestamp(seconds)
}

/// Format seconds since 1970 as RFC 3339, turning days into a date with
/// Howard Hinnant's `civil_from_days`, which counts in 400-year eras of
/// 146,097 days, each year starting in March so leap days fall last.
fn timestamp(seconds: u64) -> String {
    let (days, second) = (seconds / 86_400, seconds % 86_400);
    let days = days + 719_468; // from 0000-03-01 instead of 1970-01-01
    let (era, day_of_era) = (days / 146_097, days % 146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = (month_from_march + 2) % 12 + 1;
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    let (hour, minute, second) = (second / 3_600, second % 3_600 / 60, second % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::timestamp;

    #[test]
    fn timestamps_are_rfc_3339() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(951_868_799), "2000-02-29T23:59:59Z");
        assert_eq!(timestamp(1_796_407_331), "2026-12-04T18:02:11Z");
    }
}
