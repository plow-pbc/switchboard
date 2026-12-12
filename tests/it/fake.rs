//! An in-memory chat service for tests.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use tokio::sync::{Mutex, Notify, mpsc};

use switchboard::error::{Code, ToolError};
use switchboard::provider::{Attachment, Chat, Inbound, Listing, Message, Page, Provider};

pub struct FakeProvider {
    chats: RefCell<Vec<FakeChat>>,
    /// Returned by the next call of an action, instead of carrying it out.
    failure: RefCell<Option<ToolError>>,
    /// The next call of an action waits until this is notified.
    hold: RefCell<Option<Rc<Notify>>>,
    sent: Cell<usize>,
    /// How many times `list_chats`, `send`, `react`, `history` or `listen`
    /// was called.
    calls: Cell<usize>,
    /// Each `typing` call, as chat and whether it showed the indicator.
    typing: RefCell<Vec<(String, bool)>>,
    inbound: mpsc::UnboundedSender<Inbound>,
    received: Mutex<mpsc::UnboundedReceiver<Inbound>>,
}

struct FakeChat {
    chat: Chat,
    /// In arrival order, which the fake treats as time order: tests push
    /// messages oldest first.
    messages: Vec<Message>,
}

impl Default for FakeProvider {
    fn default() -> FakeProvider {
        let (inbound, received) = mpsc::unbounded_channel();
        FakeProvider {
            chats: RefCell::default(),
            failure: RefCell::default(),
            hold: RefCell::default(),
            sent: Cell::new(0),
            calls: Cell::new(0),
            typing: RefCell::default(),
            inbound,
            received: Mutex::new(received),
        }
    }
}

impl FakeProvider {
    pub fn new() -> FakeProvider {
        FakeProvider::default()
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

    /// A message arrives in `chat_id`: it joins the end of the chat's history
    /// and comes out of `receive`. Its id must be new in that chat.
    pub fn push(&self, chat_id: &str, message: Message) {
        self.with_chat(chat_id, |chat| chat.messages.push(message.clone()))
            .expect("push into a chat added with add_chat");
        let arrived = Inbound::Message {
            chat_id: chat_id.to_owned(),
            message,
        };
        self.inbound
            .send(arrived)
            .expect("the receiver lives in self");
    }

    /// The service says to catch up, as `receive`'s next item.
    pub fn catch_up(&self) {
        let _ = self.inbound.send(Inbound::CatchUp);
    }

    /// The next `list_chats`, `send`, `react`, `history` or `listen` fails
    /// with `error`.
    pub fn fail_next_call(&self, error: ToolError) {
        *self.failure.borrow_mut() = Some(error);
    }

    /// The next `list_chats`, `send`, `react`, `history` or `listen` waits
    /// until the returned `Notify` is notified.
    pub fn hold_next_call(&self) -> Rc<Notify> {
        let release = Rc::new(Notify::new());
        *self.hold.borrow_mut() = Some(release.clone());
        release
    }

    /// How many times `list_chats`, `send`, `react`, `history` or `listen`
    /// was called.
    pub fn calls(&self) -> usize {
        self.calls.get()
    }

    pub fn typing_calls(&self) -> Vec<(String, bool)> {
        self.typing.borrow().clone()
    }

    /// What every action does first: count the call, wait if held, fail if
    /// told to.
    async fn start_call(&self) -> Result<(), ToolError> {
        self.calls.set(self.calls.get() + 1);
        let hold = self.hold.borrow_mut().take();
        if let Some(release) = hold {
            release.notified().await;
        }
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

/// A message from someone else in the tests' usual form; a test changes the
/// fields it cares about with `Message { field, ..message(id, text) }`.
pub fn message(id: &str, text: &str) -> Message {
    Message {
        id: id.to_owned(),
        from: "+1 555 0100".to_owned(),
        sent: "2026-12-04T18:02:11Z".to_owned(),
        text: text.to_owned(),
        reply_to: None,
        files: Vec::new(),
        reactions: vec![],
    }
}

/// A page of history ending just before the message the cursor names (the
/// oldest one the previous page returned), so messages arriving meanwhile
/// don't shift it.
fn history_page(messages: &[Message], page: &Page) -> Listing<Message> {
    let end = match &page.cursor {
        None => messages.len(),
        Some(cursor) => messages
            .iter()
            .position(|m| &m.id == cursor)
            .expect("a cursor from an earlier page"),
    };
    let start = end.saturating_sub(page.limit);
    Listing {
        items: messages[start..end].to_vec(),
        next_cursor: (start > 0).then(|| messages[start].id.clone()),
    }
}

impl Provider for FakeProvider {
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError> {
        self.start_call().await?;
        // The cursor is the number of chats already listed.
        let chats = self.chats.borrow();
        let start = page.cursor.map_or(0, |cursor| cursor.parse().unwrap());
        let end = (start + page.limit).min(chats.len());
        Ok(Listing {
            items: chats[start..end].iter().map(|c| c.chat.clone()).collect(),
            next_cursor: (end < chats.len()).then(|| end.to_string()),
        })
    }

    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
        _effect: Option<&str>,
    ) -> Result<String, ToolError> {
        self.start_call().await?;
        self.with_chat(chat_id, |chat| {
            self.sent.set(self.sent.get() + 1);
            let id = format!("sent-{}", self.sent.get());
            chat.messages.push(Message {
                id: id.clone(),
                from: "me".to_owned(),
                sent: "2026-12-04T18:00:00Z".to_owned(),
                text: text.unwrap_or_default().to_owned(),
                reply_to: reply_to.map(str::to_owned),
                files: files.iter().cloned().map(Attachment::Downloaded).collect(),
                reactions: vec![],
            });
            id
        })
    }

    async fn react(
        &self,
        chat_id: &str,
        _message_id: &str,
        _emoji: &str,
        _remove: bool,
    ) -> Result<(), ToolError> {
        self.start_call().await?;
        self.with_chat(chat_id, |_| ())
    }

    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError> {
        self.start_call().await?;
        self.with_chat(chat_id, |chat| history_page(&chat.messages, &page))
    }

    /// Refused in a group, as Linq does.
    async fn typing(&self, chat_id: &str, on: bool) -> Result<(), ToolError> {
        self.typing.borrow_mut().push((chat_id.to_owned(), on));
        match self.with_chat(chat_id, |chat| chat.chat.group)? {
            true => Err(ToolError::new(Code::NotSupported, "No typing in groups.")),
            false => Ok(()),
        }
    }

    async fn listen(&self) -> Result<(), ToolError> {
        self.start_call().await
    }

    async fn receive(&self) -> Inbound {
        let mut received = self.received.lock().await;
        received.recv().await.expect("the sender lives in self")
    }
}
