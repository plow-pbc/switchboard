//! The chat-service plug point: everything switchboard needs from a chat
//! service such as iMessage (through Linq) or, later, Slack.
//!
//! Ids and paging cursors are the service's own opaque strings, passed
//! through unchanged.

use std::path::PathBuf;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::ToolError;

/// Which page of a list to read: at most `limit` items, starting where an
/// earlier page's `next_cursor` left off (or at the start).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub limit: usize,
    pub cursor: Option<String>,
}

/// One page of a list, and the cursor for the next page when there is one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chat {
    pub id: String,
    pub title: Option<String>,
    pub group: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Unique within its chat only.
    pub id: String,
    /// The sender's handle, or `"me"` for the connected account.
    pub from: String,
    /// When it was sent, as an RFC 3339 timestamp.
    pub sent: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub files: Vec<Attachment>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attachment {
    /// Downloaded to this local path.
    Downloaded(PathBuf),
    /// Not downloaded, or the download failed.
    Unavailable,
}

/// The instant an RFC 3339 timestamp names, so `…:12.5Z` and `…:12Z` compare
/// by time rather than as text. One that can't be read counts as the earliest.
pub fn instant(timestamp: &str) -> OffsetDateTime {
    OffsetDateTime::parse(timestamp, &Rfc3339).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Something that arrived from the service on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inbound {
    /// A new message, its attachments already downloaded.
    Message { chat_id: String, message: Message },
    /// The connection to the service was lost and is back: messages may
    /// have been missed, so the caller reads recent history to catch up.
    Reconnected,
}

/// A chat service. Each method's doc ends with how a Slack adapter would
/// implement it, to keep the trait free of anything one service can't do.
///
/// A method the service can't carry out returns a `not_supported` error.
#[allow(
    async_fn_in_trait,
    reason = "switchboard runs on one thread, so these futures never move between threads"
)]
pub trait ChatService {
    /// The chats this account can see, in the service's own order.
    ///
    /// Slack: `conversations.list` with `types=public_channel,private_channel,mpim,im`,
    /// passing `cursor` through.
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError>;

    /// Send text and/or files as one message, optionally as a reply, and
    /// return the id of the chat message (never a file id).
    ///
    /// Slack: upload each file (`files.getUploadURLExternal`, then
    /// `files.completeUploadExternal`), then `chat.postMessage` with the text,
    /// the files and `thread_ts` set to `reply_to`; returns the message's `ts`.
    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
    ) -> Result<String, ToolError>;

    /// Add an emoji reaction to a message, or remove our matching one.
    ///
    /// Slack: `reactions.add` or `reactions.remove` with `channel`,
    /// `timestamp` and the emoji's Slack name.
    async fn react(
        &self,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<(), ToolError>;

    /// One page of a chat's messages, newest page first, each page oldest
    /// message first. Attachments are downloaded if they weren't already;
    /// one that can't be is `Unavailable`.
    ///
    /// Slack: `conversations.history` passing `cursor` through, the page
    /// reversed to oldest first.
    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError>;

    /// Show a typing indicator once; the service clears it on its own.
    ///
    /// Slack: unsupported (the Web API has no typing indicator for apps), so
    /// it returns `not_supported` at once.
    async fn start_typing(&self, chat_id: &str) -> Result<(), ToolError>;

    /// Wait for the next message or reconnect. The adapter owns its
    /// connection and reconnects on its own.
    ///
    /// Slack: Socket Mode `message` events, downloading each file's
    /// `url_private` before handing the message over; `Reconnected` after the
    /// socket reconnects.
    async fn receive(&self) -> Inbound;
}
