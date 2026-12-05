//! An in-memory chat service for tests.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use tokio::sync::{Mutex, mpsc};

use crate::chat::{Attachment, Chat, ChatService, Inbound, Listing, Message, Page};
use crate::error::{Code, ToolError};

pub struct FakeService {
    chats: RefCell<Vec<FakeChat>>,
    /// Returned by the next call of an action, instead of carrying it out.
    failure: RefCell<Option<ToolError>>,
    sent: Cell<usize>,
    inbound: mpsc::UnboundedSender<Inbound>,
    received: Mutex<mpsc::UnboundedReceiver<Inbound>>,
}

struct FakeChat {
    chat: Chat,
    /// Oldest first.
    messages: Vec<Message>,
}

impl Default for FakeService {
    fn default() -> FakeService {
        let (inbound, received) = mpsc::unbounded_channel();
        FakeService {
            chats: RefCell::default(),
            failure: RefCell::default(),
            sent: Cell::new(0),
            inbound,
            received: Mutex::new(received),
        }
    }
}

impl FakeService {
    pub fn new() -> FakeService {
        FakeService::default()
    }

    pub fn add_chat(&self, id: &str, title: Option<&str>, group: bool) {
        let chat = Chat {
            id: id.to_owned(),
            title: title.map(str::to_owned),
            group,
        };
        self.chats.borrow_mut().push(FakeChat {
            chat,
            messages: Vec::new(),
        });
    }

    /// A message arrives in `chat_id`: it joins the chat's history and comes
    /// out of `receive`.
    pub fn push(&self, chat_id: &str, message: Message) {
        let mut chats = self.chats.borrow_mut();
        let chat = chats
            .iter_mut()
            .find(|c| c.chat.id == chat_id)
            .expect("push into a chat added with add_chat");
        chat.messages.push(message.clone());
        let arrived = Inbound::Message {
            chat_id: chat_id.to_owned(),
            message,
        };
        self.inbound
            .send(arrived)
            .expect("the receiver lives in self");
    }

    /// The next `list_chats`, `send`, `react` or `history` fails with `error`.
    pub fn fail_next_call(&self, error: ToolError) {
        *self.failure.borrow_mut() = Some(error);
    }

    fn take_failure(&self) -> Result<(), ToolError> {
        match self.failure.borrow_mut().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Run `f` on the chat with this id, or say it doesn't exist.
    fn with_chat<T>(
        &self,
        chat_id: &str,
        f: impl FnOnce(&mut FakeChat) -> T,
    ) -> Result<T, ToolError> {
        let mut chats = self.chats.borrow_mut();
        match chats.iter_mut().find(|c| c.chat.id == chat_id) {
            Some(chat) => Ok(f(chat)),
            None => Err(
                ToolError::new(Code::NotFound, format!("No chat with id {chat_id}."))
                    .with_next("Find the chat's id with list_chats."),
            ),
        }
    }
}

/// The fake's cursors are counts of items already returned.
fn skipped(page: &Page) -> Result<usize, ToolError> {
    match &page.cursor {
        None => Ok(0),
        Some(cursor) => cursor.parse().map_err(|_| {
            ToolError::new(Code::InvalidArgument, format!("Unknown cursor {cursor}."))
        }),
    }
}

impl ChatService for FakeService {
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError> {
        self.take_failure()?;
        let start = skipped(&page)?;
        let chats = self.chats.borrow();
        let end = chats.len().min(start + page.limit);
        let items = chats.get(start..end).unwrap_or_default();
        Ok(Listing {
            items: items.iter().map(|c| c.chat.clone()).collect(),
            next_cursor: (end < chats.len()).then(|| end.to_string()),
        })
    }

    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
    ) -> Result<String, ToolError> {
        self.take_failure()?;
        let id = format!("sent-{}", self.sent.get() + 1);
        let message = Message {
            id: id.clone(),
            from: "me".to_owned(),
            sent: "2026-12-04T18:00:00Z".to_owned(),
            text: text.unwrap_or_default().to_owned(),
            reply_to: reply_to.map(str::to_owned),
            files: files.iter().cloned().map(Attachment::Downloaded).collect(),
        };
        self.with_chat(chat_id, |chat| chat.messages.push(message))?;
        self.sent.set(self.sent.get() + 1);
        Ok(id)
    }

    async fn react(
        &self,
        chat_id: &str,
        message_id: &str,
        _emoji: &str,
        _remove: bool,
    ) -> Result<(), ToolError> {
        self.take_failure()?;
        let found = self.with_chat(chat_id, |chat| {
            chat.messages.iter().any(|m| m.id == message_id)
        })?;
        match found {
            true => Ok(()),
            false => Err(ToolError::new(
                Code::NotFound,
                format!("No message with id {message_id} in chat {chat_id}."),
            )),
        }
    }

    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError> {
        self.take_failure()?;
        let skip = skipped(&page)?;
        self.with_chat(chat_id, |chat| {
            let end = chat.messages.len().saturating_sub(skip);
            let start = end.saturating_sub(page.limit);
            Listing {
                items: chat.messages[start..end].to_vec(),
                next_cursor: (start > 0).then(|| (skip + end - start).to_string()),
            }
        })
    }

    async fn start_typing(&self, _chat_id: &str) -> Result<(), ToolError> {
        Err(ToolError::new(
            Code::NotSupported,
            "This chat service has no typing indicator.",
        ))
    }

    async fn receive(&self) -> Inbound {
        let mut received = self.received.lock().await;
        received.recv().await.expect("the sender lives in self")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, text: &str) -> Message {
        Message {
            id: id.to_owned(),
            from: "+1 555 0100".to_owned(),
            sent: "2026-12-04T18:02:11Z".to_owned(),
            text: text.to_owned(),
            reply_to: None,
            files: Vec::new(),
        }
    }

    fn page(limit: usize, cursor: Option<&str>) -> Page {
        Page {
            limit,
            cursor: cursor.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn typing_is_not_supported_and_returns_at_once() {
        let service = FakeService::new();
        let error = service.start_typing("chat-123").await.unwrap_err();
        assert_eq!(error.code, Code::NotSupported);
    }

    #[tokio::test]
    async fn the_same_message_id_in_two_chats_is_two_messages() {
        let service = FakeService::new();
        service.add_chat("chat-1", None, false);
        service.add_chat("chat-2", None, false);
        service.push("chat-1", message("msg-1", "first"));
        service.push("chat-2", message("msg-1", "second"));

        for (chat_id, text) in [("chat-1", "first"), ("chat-2", "second")] {
            let Inbound::Message {
                chat_id: from_chat,
                message,
            } = service.receive().await
            else {
                panic!("expected a message");
            };
            assert_eq!((from_chat.as_str(), message.text.as_str()), (chat_id, text));
            let history = service.history(chat_id, page(20, None)).await.unwrap();
            assert_eq!(history.items, [message]);
        }
    }

    #[tokio::test]
    async fn chats_page_in_order() {
        let service = FakeService::new();
        for id in ["chat-1", "chat-2", "chat-3"] {
            service.add_chat(id, None, false);
        }
        let first = service.list_chats(page(2, None)).await.unwrap();
        let ids: Vec<_> = first.items.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["chat-1", "chat-2"]);
        let rest = service
            .list_chats(page(2, first.next_cursor.as_deref()))
            .await
            .unwrap();
        let ids: Vec<_> = rest.items.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["chat-3"]);
        assert_eq!(rest.next_cursor, None);
    }

    #[tokio::test]
    async fn history_pages_go_back_in_time_each_oldest_first() {
        let service = FakeService::new();
        service.add_chat("chat-123", None, false);
        for id in ["msg-1", "msg-2", "msg-3"] {
            service.push("chat-123", message(id, "hi"));
        }
        let newest = service.history("chat-123", page(2, None)).await.unwrap();
        let ids: Vec<_> = newest.items.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["msg-2", "msg-3"]);
        let older = service
            .history("chat-123", page(2, newest.next_cursor.as_deref()))
            .await
            .unwrap();
        let ids: Vec<_> = older.items.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["msg-1"]);
        assert_eq!(older.next_cursor, None);
    }

    #[tokio::test]
    async fn a_sent_message_shows_in_history_from_me() {
        let service = FakeService::new();
        service.add_chat("chat-123", None, false);
        let id = service
            .send("chat-123", Some("hello"), None, &[])
            .await
            .unwrap();
        let history = service.history("chat-123", page(20, None)).await.unwrap();
        assert_eq!(history.items[0].id, id);
        assert_eq!(history.items[0].from, "me");
    }

    #[tokio::test]
    async fn a_queued_failure_fails_the_next_call_only() {
        let service = FakeService::new();
        service.add_chat("chat-123", None, false);
        service.fail_next_call(ToolError::new(Code::OutcomeUnknown, "Timed out."));
        let error = service.send("chat-123", Some("hi"), None, &[]).await;
        assert_eq!(error.unwrap_err().code, Code::OutcomeUnknown);
        assert!(
            service
                .send("chat-123", Some("hi"), None, &[])
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_unknown_chat_or_message_is_not_found() {
        let service = FakeService::new();
        service.add_chat("chat-123", None, false);
        let error = service
            .history("chat-999", page(20, None))
            .await
            .unwrap_err();
        assert_eq!(error.code, Code::NotFound);
        let error = service
            .react("chat-123", "msg-999", "👍", false)
            .await
            .unwrap_err();
        assert_eq!(error.code, Code::NotFound);
    }
}
