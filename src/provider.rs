//! The provider plug point: everything switchboard needs from a chat
//! service such as iMessage (through Linq) or, later, Slack.
//!
//! Ids and paging cursors are the service's own opaque strings, passed
//! through unchanged.

pub(crate) mod board;
pub(crate) mod linq;

use std::path::PathBuf;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{Code, ToolError};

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
    pub reactions: Vec<Reaction>,
}

/// An emoji reaction on a message, and who left it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    pub emoji: String,
    /// The reactor's handle, or `"me"` for the connected account.
    pub from: String,
}

/// A reaction added to message `message_id`, whose text is `text` (empty if
/// it couldn't be read). `id` is unique to this reaction event and `sent` is
/// when the reaction was added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reacted {
    pub id: String,
    pub sent: String,
    pub reaction: Reaction,
    pub message_id: String,
    pub text: String,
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

/// The oldest `limit` items newer than the one whose id is `after`, oldest
/// first, reading pages with `read` (newest page first, each page oldest
/// first) back until `after` is found.
pub async fn newer_than<T>(
    after: &str,
    limit: usize,
    mut read: impl AsyncFnMut(Option<String>) -> Result<Listing<T>, ToolError>,
    id: impl Fn(&T) -> &str,
) -> Result<Vec<T>, ToolError> {
    // Everything read so far that is newer than `after`, oldest first.
    let mut newer = Vec::new();
    let mut cursor = None;
    loop {
        let mut page = read(cursor).await?;
        if let Some(index) = page.items.iter().position(|item| id(item) == after) {
            let mut found = page.items.split_off(index + 1);
            found.append(&mut newer);
            found.truncate(limit);
            return Ok(found);
        }
        page.items.append(&mut newer);
        newer = page.items;
        cursor = match page.next_cursor {
            Some(next) => Some(next),
            None => {
                let message = format!("No message {after} in this chat.");
                let error = ToolError::new(Code::NotFound, message);
                return Err(error.with_next("Use a message_id from history."));
            }
        };
    }
}

/// Something that arrived from the service on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inbound {
    /// A new message, its attachments already downloaded.
    Message { chat_id: String, message: Message },
    /// A reaction added to a message.
    Reaction { chat_id: String, reacted: Reacted },
    /// Messages may have been missed, so the caller reads recent history to
    /// catch up: the connection to the service was lost and is back, or may
    /// have stopped delivering without saying so.
    CatchUp,
}

/// A chat service. Each method is something another chat API, such as
/// Slack's, can also do; one the service can't returns `not_supported`.
#[allow(
    async_fn_in_trait,
    reason = "switchboard runs on one thread, so these futures never move between threads"
)]
pub trait Provider {
    /// The chats this account can see, in the service's own order.
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError>;

    /// Send text and/or files as one message, optionally as a reply and
    /// with an iMessage effect, and return the id of the chat message (never
    /// a file id). `text` is Markdown.
    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
        effect: Option<&str>,
    ) -> Result<String, ToolError>;

    /// Add an emoji reaction to a message, or remove our matching one.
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
    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError>;

    /// The oldest `limit` messages newer than the message `after`, oldest
    /// first. Fails with `not_found` if `after` isn't in the chat.
    async fn history_after(
        &self,
        chat_id: &str,
        after: &str,
        limit: usize,
    ) -> Result<Vec<Message>, ToolError> {
        let read = async |cursor| self.history(chat_id, Page { limit, cursor }).await;
        newer_than(after, limit, read, |message| &message.id).await
    }

    /// Show a typing indicator once, or with `on` false clear it; the
    /// service also clears it on its own.
    async fn typing(&self, chat_id: &str, on: bool) -> Result<(), ToolError>;

    /// Start receiving, if this service receives at all; once started, do
    /// nothing. Fails with `operation_failed` if it can't start.
    async fn listen(&self) -> Result<(), ToolError> {
        Ok(())
    }

    /// Wait for the next message or catch-up. The adapter owns its
    /// connection and reconnects on its own.
    async fn receive(&self) -> Inbound;
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};

    /// Write an executable script.
    pub(crate) fn write_script(script: &Path, body: &str) {
        // Written from a child shell, so this process never holds the script
        // open for writing. On Linux, another test's process started meanwhile
        // would inherit that handle until it runs, and running the script then
        // fails with "Text file busy".
        let write = "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"";
        let status = std::process::Command::new("sh")
            .args(["-c", write, "sh", body])
            .arg(script)
            .status()
            .unwrap();
        assert!(status.success(), "couldn't write {}", script.display());
    }

    /// A fresh, not yet created folder for test `name`.
    pub(crate) fn test_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("switchboard-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
    }
}
