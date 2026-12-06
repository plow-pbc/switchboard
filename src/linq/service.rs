//! The `linq` chat service: the REST client for actions and reads, and, from
//! the session's first join, the CLI's webhook listener for new messages.

use std::cell::{Cell, OnceCell as Lazy};
use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::{Mutex, Notify, OnceCell};
use tokio::time::Instant;

use super::client::Client;
use super::listener::Listener;
use super::message::{Received, RemoteFile};
use crate::chat::{
    Attachment, Chat, ChatService, Inbound, Listing, Message, Page, instant, newer_than,
};
use crate::error::{Code, ToolError};

/// How long to wait before starting the listener again after it exits, so a
/// CLI that fails at once doesn't spin.
const RESTART_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(5)
};

/// How often to catch up while the listener runs. Linq's relay can stop
/// forwarding events while the CLI stays connected, and then only reading
/// history finds new messages, so a missed one arrives within this long.
const CATCH_UP_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(120)
};

pub struct LinqService {
    /// Made at first use, so a session starts even when the Linq CLI isn't
    /// logged in, and each Linq action then says so.
    client: Lazy<Client>,
    /// The Linq CLI to run for the listener: `linq`, or a fake in tests.
    /// None when only the REST API is used: then nothing is received.
    program: Option<String>,
    /// Set once `listen` has started it.
    listener: OnceCell<Mutex<Listener>>,
    /// Notified when the listener starts.
    started: Notify,
    /// Where incoming attachments are saved.
    downloads: PathBuf,
    /// When `receive` next says to catch up, if no message comes first.
    catch_up_at: Cell<Instant>,
}

impl LinqService {
    /// Linq through the Linq CLI's API key; `listen` starts its webhook
    /// listener.
    pub fn receiving(downloads: PathBuf) -> Result<LinqService, String> {
        LinqService::with(Lazy::new(), Some("linq"), downloads)
    }

    /// Linq through the Linq CLI's API key, never listening: actions and
    /// reads work, and `receive` never returns.
    pub fn connect(downloads: PathBuf) -> Result<LinqService, String> {
        LinqService::with(Lazy::new(), None, downloads)
    }

    fn with(
        client: Lazy<Client>,
        program: Option<&str>,
        downloads: PathBuf,
    ) -> Result<LinqService, String> {
        std::fs::create_dir_all(&downloads).map_err(|error| error.to_string())?;
        Ok(LinqService {
            client,
            program: program.map(str::to_owned),
            listener: OnceCell::new(),
            started: Notify::new(),
            downloads,
            catch_up_at: Cell::new(Instant::now() + CATCH_UP_EVERY),
        })
    }

    /// The REST client, made with the Linq CLI's API key the first time
    /// it's needed. Fails with `operation_failed` until the CLI is logged in.
    fn client(&self) -> Result<&Client, ToolError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = Client::from_cli_config()?;
        Ok(self.client.get_or_init(|| client))
    }

    /// Where an attachment of a message is saved: one folder per chat, since
    /// message ids are only unique within a chat. Ids and file names come
    /// from Linq, so path separators are replaced to keep files inside
    /// `downloads`.
    fn download_path(
        &self,
        chat_id: &str,
        message_id: &str,
        index: usize,
        file: &RemoteFile,
    ) -> PathBuf {
        let safe = |name: String| name.replace(['/', '\\'], "_");
        let folder = safe(format!("chat-{chat_id}"));
        let name = safe(format!("{message_id}-{index}-{}", file.filename));
        self.downloads.join(folder).join(name)
    }

    /// A message's attachments, downloading any not saved yet: a message
    /// first read from history may never have come in live. A download that
    /// fails leaves that attachment unavailable.
    async fn attachments(
        &self,
        chat_id: &str,
        message_id: &str,
        files: &[RemoteFile],
    ) -> Vec<Attachment> {
        let mut attachments = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let path = self.download_path(chat_id, message_id, index, file);
            attachments.push(if path.exists() {
                Attachment::Downloaded(path)
            } else {
                self.download(chat_id, message_id, index, file).await
            });
        }
        attachments
    }

    /// One page of a chat's messages, oldest first whatever order Linq
    /// returns, with attachments not yet downloaded.
    async fn messages(
        &self,
        chat_id: &str,
        page: Page,
    ) -> Result<Listing<(Message, Vec<RemoteFile>)>, ToolError> {
        let mut listing = self.client()?.list_messages(chat_id, page).await?;
        listing
            .items
            .sort_by_key(|(message, _)| (instant(&message.sent), message.id.clone()));
        Ok(listing)
    }

    async fn download(
        &self,
        chat_id: &str,
        message_id: &str,
        index: usize,
        file: &RemoteFile,
    ) -> Attachment {
        let path = self.download_path(chat_id, message_id, index, file);
        let folder = path.parent().expect("a download path has a folder");
        let downloaded = match std::fs::create_dir_all(folder) {
            Ok(()) => match self.client() {
                Ok(client) => client.download(&file.url, &path).await,
                Err(error) => Err(error),
            }
            .map_err(|error| error.message),
            Err(error) => Err(error.to_string()),
        };
        match downloaded {
            Ok(()) => Attachment::Downloaded(path),
            Err(error) => {
                eprintln!("switchboard: couldn't download an attachment: {error}");
                Attachment::Unavailable
            }
        }
    }
}

impl ChatService for LinqService {
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError> {
        self.client()?.list_chats(page).await
    }

    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
        effect: Option<&str>,
    ) -> Result<String, ToolError> {
        self.client()?
            .send(chat_id, text, reply_to, files, effect)
            .await
    }

    /// Linq reacts by message id alone, so `chat_id` is not used.
    async fn react(
        &self,
        _chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<(), ToolError> {
        self.client()?.react(message_id, emoji, remove).await
    }

    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError> {
        let listing = self.messages(chat_id, page).await?;
        let mut items = Vec::new();
        for (mut message, files) in listing.items {
            message.files = self.attachments(chat_id, &message.id, &files).await;
            items.push(message);
        }
        Ok(Listing {
            items,
            next_cursor: listing.next_cursor,
        })
    }

    /// Reads back without downloading, then downloads attachments only for
    /// the messages returned.
    async fn history_after(
        &self,
        chat_id: &str,
        after: &str,
        limit: usize,
    ) -> Result<Vec<Message>, ToolError> {
        let read = async |cursor| self.messages(chat_id, Page { limit, cursor }).await;
        let found = newer_than(after, limit, read, |(message, _)| &message.id).await?;
        let mut items = Vec::new();
        for (mut message, files) in found {
            message.files = self.attachments(chat_id, &message.id, &files).await;
            items.push(message);
        }
        Ok(items)
    }

    async fn start_typing(&self, chat_id: &str) -> Result<(), ToolError> {
        self.client()?.start_typing(chat_id).await
    }

    /// Returns once the CLI says its subscription is live. Two calls at once
    /// start one listener; a failed start is tried again by the next call.
    async fn listen(&self) -> Result<(), ToolError> {
        let Some(program) = &self.program else {
            return Ok(());
        };
        if self.listener.initialized() {
            return Ok(());
        }
        // Signed out, the listener would start but nothing could be read.
        self.client()?;
        let start = async || match Listener::start(program).await {
            Ok(listener) => Ok(Mutex::new(listener)),
            Err(error) => {
                let message = format!("Couldn't start `{program} webhooks listen`: {error}.");
                let error = ToolError::new(Code::OperationFailed, message);
                Err(error.with_next(
                    "Check that the Linq CLI is installed, then run `linq signup` for a new \
                     account or `linq login --token YOUR_API_TOKEN` (replacing YOUR_API_TOKEN) \
                     for an existing one.",
                ))
            }
        };
        self.listener.get_or_try_init(start).await?;
        // The first `receive` after this catches up at once.
        self.catch_up_at.set(Instant::now());
        self.started.notify_one();
        Ok(())
    }

    /// Waits until `listen` has started the listener. Once it has, the
    /// caller is told to catch up at once, and again every `CATCH_UP_EVERY`
    /// and whenever the CLI exits and is started again, since messages may
    /// have been missed meanwhile.
    async fn receive(&self) -> Inbound {
        let listener = loop {
            match self.listener.get() {
                Some(listener) => break listener,
                None => self.started.notified().await,
            }
        };
        let mut listener = listener.lock().await;
        loop {
            // `next` only waits on a channel and the CLI, so the timer can
            // cut it short without losing a message. The timer goes first, so
            // the catch-up due once the listener starts comes first.
            let received = tokio::select! {
                biased;
                () = tokio::time::sleep_until(self.catch_up_at.get()) => {
                    self.catch_up_at.set(Instant::now() + CATCH_UP_EVERY);
                    return Inbound::CatchUp;
                }
                received = listener.next() => received,
            };
            if let Some(Received {
                chat_id,
                mut message,
                files,
            }) = received
            {
                message.files = self.attachments(&chat_id, &message.id, &files).await;
                return Inbound::Message { chat_id, message };
            }
            tokio::time::sleep(RESTART_DELAY).await;
            let program = self.program.as_deref().expect("a listener has a program");
            match Listener::start(program).await {
                Ok(restarted) => {
                    *listener = restarted;
                    return Inbound::CatchUp;
                }
                Err(error) => eprintln!("switchboard: couldn't restart the Linq listener: {error}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use std::cell::RefCell;

    use super::*;
    use crate::agent::AgentTool;
    use crate::config::{self, Config};
    use crate::delivery::Delivery;
    use crate::linq::client::tests::{client, fake_linq as fake_api};
    use crate::linq::listener::tests::{LISTENING, fake_linq_running, test_folder};
    use crate::tools::{Joined, Tools};

    /// A service on the fake API whose fake CLI runs `rest` (`$4` is the
    /// address it forwards to), its listener not started.
    fn idle_service(name: &str, api_url: &str, rest: &str) -> (LinqService, PathBuf) {
        let folder = test_folder(name);
        let program = fake_linq_running(&folder, rest);
        let downloads = folder.join("downloads");
        let program = Some(program.to_str().unwrap());
        let client = Lazy::from(client(api_url));
        let service = LinqService::with(client, program, downloads).unwrap();
        (service, folder)
    }

    /// The same, listening, with the catch-up due once it starts taken.
    async fn service(name: &str, api_url: &str, rest: &str) -> (LinqService, PathBuf) {
        let (service, folder) = idle_service(name, api_url, rest);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);
        (service, folder)
    }

    /// The tools of a session in `folder` over `service`.
    fn tools(service: LinqService, folder: &std::path::Path) -> Tools<LinqService> {
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, "[linq]\n").unwrap();
        Tools::new("linq", service, Config::load(&path).unwrap())
    }

    #[tokio::test]
    async fn the_listener_starts_on_the_first_join_only() {
        let api = fake_api(StatusCode::OK).await;
        let rest = format!("echo started >> runs\n{LISTENING}\nsleep 5");
        let (service, folder) = idle_service("first-join", &api.url, &rest);
        let tools = tools(service, &folder);
        let runs = || std::fs::read_to_string(folder.join("runs")).unwrap_or_default();

        let history = json!({"provider": "linq", "chat_id": "chat-123"});
        for (tool, arguments) in [("list_chats", json!({})), ("history", history)] {
            let result = tools.call(tool, &arguments).await.unwrap();
            assert!(result.is_ok(), "{tool}: {result:?}");
        }
        assert_eq!(runs(), "", "no join, no listener");

        // Sending joins, as does joining another chat.
        let sent = json!({"provider": "linq", "chat_id": "chat-123", "text": "hi"});
        assert!(tools.call("send", &sent).await.unwrap().is_ok());
        let chat = json!({"provider": "linq", "chat_id": "chat-456"});
        assert!(tools.call("join", &chat).await.unwrap().is_ok());
        assert_eq!(runs().lines().count(), 1, "started once");
        // What was sent while it started is caught up at once.
        let received = tokio::time::timeout(CATCH_UP_EVERY / 5, tools.service().receive());
        assert_eq!(received.await, Ok(Inbound::CatchUp));
    }

    #[tokio::test]
    async fn a_join_whose_listener_cant_start_fails_and_joins_nothing() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder) = idle_service("cant-listen", &api.url, "exit 1");
        let tools = tools(service, &folder);

        let chat = json!({"provider": "linq", "chat_id": "chat-123"});
        let error = tools.call("join", &chat).await.unwrap().unwrap_err();

        assert_eq!(error.code, Code::OperationFailed);
        assert!(tools.joined().borrow().is_empty());
    }

    #[tokio::test]
    async fn a_received_message_arrives_with_its_attachments_downloaded() {
        let api = fake_api(StatusCode::OK).await;
        let event = json!({
            "event_type": "message.received",
            "data": {
                "id": "msg-1",
                "chat": {"id": "chat-123"},
                "sender_handle": {"handle": "+15555550100"},
                "parts": [
                    {"type": "text", "value": "photo attached"},
                    {"type": "media", "url": format!("{}/cdn/photo.jpg", api.url), "filename": "photo.jpg"},
                    {"type": "media", "url": "http://127.0.0.1:1/gone.jpg", "filename": "gone.jpg"},
                ],
                "sent_at": "2026-12-04T18:02:11Z",
            },
        });
        let forward = format!("{LISTENING}\ncurl -s --data-binary '{event}' \"$4\"\nsleep 5");
        let (service, folder) = service("receive", &api.url, &forward).await;

        let Inbound::Message { chat_id, message } = service.receive().await else {
            panic!("expected a message");
        };

        assert_eq!(chat_id, "chat-123");
        assert_eq!(message.text, "photo attached");
        let photo = folder.join("downloads/chat-chat-123/msg-1-0-photo.jpg");
        assert_eq!(
            message.files,
            [
                Attachment::Downloaded(photo.clone()),
                Attachment::Unavailable
            ]
        );
        assert!(photo.exists());
    }

    #[tokio::test]
    async fn the_same_message_id_in_two_chats_keeps_two_attachments() {
        let api = fake_api(StatusCode::OK).await;
        let event = |chat_id: &str| {
            json!({
                "event_type": "message.received",
                "data": {
                    "id": "msg-1",
                    "chat": {"id": chat_id},
                    "parts": [{"type": "media", "url": format!("{}/cdn/photo.jpg", api.url), "filename": "photo.jpg"}],
                    "sent_at": "2026-12-04T18:02:11Z",
                },
            })
        };
        let forward = format!(
            "{LISTENING}\ncurl -s --data-binary '{}' \"$4\"\ncurl -s --data-binary '{}' \"$4\"\nsleep 5",
            event("chat-123"),
            event("chat-124"),
        );
        let (service, _) = service("two-chats", &api.url, &forward).await;

        let mut paths = Vec::new();
        for _ in 0..2 {
            let Inbound::Message { message, .. } = service.receive().await else {
                panic!("expected a message");
            };
            let [Attachment::Downloaded(path)] = &message.files[..] else {
                panic!("expected one downloaded attachment");
            };
            paths.push(path.clone());
        }

        assert_ne!(paths[0], paths[1]);
        assert!(paths.iter().all(|path| path.exists()));
    }

    #[tokio::test]
    async fn an_exited_listener_is_restarted_once_it_is_listening() {
        let api = fake_api(StatusCode::OK).await;
        // Each run subscribes, says so, then exits.
        let rest = format!("sleep 0.1\necho subscribed >> runs\n{LISTENING}\nexit 1");
        let (service, folder) = service("restart", &api.url, &rest).await;

        assert_eq!(service.receive().await, Inbound::CatchUp);

        // CatchUp comes only after the restarted CLI is listening.
        let runs = std::fs::read_to_string(folder.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 2, "started once, then restarted once");
    }

    /// An agent tool that takes every wake and keeps it.
    #[derive(Default)]
    struct Agent(RefCell<Vec<String>>);

    impl AgentTool for Agent {
        async fn deliver(&self, wake: &str) -> bool {
            self.0.borrow_mut().push(wake.to_owned());
            true
        }
    }

    #[tokio::test]
    async fn a_message_the_listener_never_forwards_is_caught_up_once() {
        let api = fake_api(StatusCode::OK).await;
        let listen = format!("{LISTENING}\nsleep 5");
        let (service, _) = service("periodic-catch-up", &api.url, &listen).await;
        let joined = Joined::default();
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", &service, &joined, &agent);
        // Joined after delivery's startup catch-ups: msg-456, already in the
        // chat's history, stands for a message the listener never forwards.
        let join = async {
            tokio::time::sleep(CATCH_UP_EVERY / 5).await;
            let at = "2026-12-04T18:00:00Z".to_owned();
            joined.borrow_mut().insert("chat-123".to_owned(), at);
        };

        let three_catch_ups = CATCH_UP_EVERY * 3 + CATCH_UP_EVERY / 2;
        let ran = tokio::time::timeout(three_catch_ups, async {
            tokio::join!(delivery.run(), join);
        });
        assert!(ran.await.is_err(), "delivery runs until stopped");

        let wakes = agent.0.borrow();
        assert_eq!(wakes.len(), 1, "delivered once: {wakes:?}");
        assert!(wakes[0].contains("message_id=\"msg-456\""), "{}", wakes[0]);
        // Only the new message needed the chat list, to tell if it's a group.
        let seen = api.seen.lock().unwrap();
        let chat_lists = seen.iter().filter(|r| r.path.starts_with("/v3/chats?"));
        assert_eq!(chat_lists.count(), 1);
    }

    #[tokio::test]
    async fn history_after_downloads_only_the_messages_it_returns() {
        let api = fake_api(StatusCode::OK).await;
        let listen = format!("{LISTENING}\nsleep 5");
        let (service, folder) = service("history-after", &api.url, &listen).await;

        // msg-456, which has a photo, is the anchor; msg-457 is newer.
        let newer = service.history_after("chat-123", "msg-456", 20).await;

        let ids: Vec<String> = newer.unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["msg-457"]);
        let photo = folder.join("downloads/chat-chat-123/msg-456-0-photo.jpg");
        assert!(!photo.exists());
        let seen = api.seen.lock().unwrap();
        assert!(!seen.iter().any(|request| request.path.starts_with("/cdn/")));
    }

    #[tokio::test]
    async fn history_is_oldest_first_with_its_attachments_saved() {
        let api = fake_api(StatusCode::OK).await;
        for (name, saved_earlier) in [("history-saved", true), ("history-download", false)] {
            let listen = format!("{LISTENING}\nsleep 5");
            let (service, folder) = service(name, &api.url, &listen).await;
            let photo = folder.join("downloads/chat-chat-123/msg-456-0-photo.jpg");
            if saved_earlier {
                std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
                std::fs::write(&photo, b"saved earlier").unwrap();
            }

            let page = Page {
                limit: 20,
                cursor: None,
            };
            let history = service.history("chat-123", page).await.unwrap();

            let ids: Vec<&str> = history.items.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, ["msg-456", "msg-457"]);
            let files = [Attachment::Downloaded(photo.clone())];
            assert_eq!(history.items[0].files, files, "{name}");
            assert!(photo.exists(), "{name}");
        }
    }
}
