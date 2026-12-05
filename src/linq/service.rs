//! The `linq` chat service: the REST client for actions and reads, and the
//! CLI's webhook listener for new messages.

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::Mutex;

use super::{Chat, Client, Error, Listener, Message, RemoteFile};
use crate::chat::{self, Attachment, ChatService, Inbound, Listing, Page};
use crate::error::{Code, ToolError};

/// How long to wait before starting the listener again after it exits, so a
/// CLI that fails at once doesn't spin.
const RESTART_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(5)
};

pub struct LinqService {
    client: Client,
    /// The Linq CLI to run for the listener: `linq`, or a fake in tests.
    program: String,
    listener: Mutex<Listener>,
    /// Where incoming attachments are saved.
    downloads: PathBuf,
}

impl LinqService {
    /// Connect with the Linq CLI's API key and start its webhook listener.
    pub async fn start(downloads: PathBuf) -> Result<LinqService, String> {
        let client = Client::from_cli_config().map_err(|error| error.to_string())?;
        LinqService::with(client, "linq", downloads).await
    }

    async fn with(
        client: Client,
        program: &str,
        downloads: PathBuf,
    ) -> Result<LinqService, String> {
        std::fs::create_dir_all(&downloads).map_err(|error| error.to_string())?;
        let listener = Listener::start(program)
            .await
            .map_err(|error| format!("couldn't start `{program} webhooks listen`: {error}"))?;
        Ok(LinqService {
            client,
            program: program.to_string(),
            listener: Mutex::new(listener),
            downloads,
        })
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
    async fn attachments(&self, chat_id: &str, message: &Message) -> Vec<Attachment> {
        let mut files = Vec::new();
        for (index, file) in message.files.iter().enumerate() {
            let path = self.download_path(chat_id, &message.id, index, file);
            files.push(if path.exists() {
                Attachment::Downloaded(path)
            } else {
                self.download(chat_id, &message.id, index, file).await
            });
        }
        files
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
            Ok(()) => self.client.download(&file.url, &path).await,
            Err(error) => Err(Error::Failed(error.to_string())),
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
        let (items, next_cursor) = self
            .client
            .list_chats(page.limit, page.cursor.as_deref())
            .await
            .map_err(tool_error)?;
        Ok(Listing { items, next_cursor })
    }

    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
    ) -> Result<String, ToolError> {
        let sent = self.client.send(chat_id, text, reply_to, files).await;
        sent.map_err(tool_error)
    }

    /// Linq reacts by message id alone, so `chat_id` is not used.
    async fn react(
        &self,
        _chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<(), ToolError> {
        let reacted = self.client.react(message_id, emoji, remove).await;
        reacted.map_err(tool_error)
    }

    async fn history(
        &self,
        chat_id: &str,
        page: Page,
    ) -> Result<Listing<chat::Message>, ToolError> {
        let (mut messages, next_cursor) = self
            .client
            .list_messages(chat_id, page.limit, page.cursor.as_deref())
            .await
            .map_err(tool_error)?;
        // Oldest first, whatever order Linq returns. Linq's timestamps share
        // one format, so they sort as text.
        messages.sort_by(|a, b| (&a.sent, &a.id).cmp(&(&b.sent, &b.id)));
        let mut items = Vec::new();
        for message in messages {
            let files = self.attachments(chat_id, &message).await;
            items.push(chat_message(message, files));
        }
        Ok(Listing { items, next_cursor })
    }

    async fn start_typing(&self, chat_id: &str) -> Result<(), ToolError> {
        self.client.start_typing(chat_id).await.map_err(tool_error)
    }

    /// When the listener's CLI exits, it is started again and the caller is
    /// told to catch up, since messages may have been missed meanwhile.
    async fn receive(&self) -> Inbound {
        let mut listener = self.listener.lock().await;
        loop {
            if let Some(received) = listener.next().await {
                let files = self.attachments(&received.chat_id, &received.message).await;
                let message = chat_message(received.message, files);
                let chat_id = received.chat_id;
                return Inbound::Message { chat_id, message };
            }
            tokio::time::sleep(RESTART_DELAY).await;
            match Listener::start(&self.program).await {
                Ok(restarted) => {
                    *listener = restarted;
                    return Inbound::Reconnected;
                }
                Err(error) => eprintln!("switchboard: couldn't restart the Linq listener: {error}"),
            }
        }
    }
}

fn chat_message(message: Message, files: Vec<Attachment>) -> chat::Message {
    chat::Message {
        id: message.id,
        from: message.from,
        sent: message.sent,
        text: message.text,
        reply_to: message.reply_to,
        files,
    }
}

fn tool_error(error: Error) -> ToolError {
    match error {
        Error::Failed(message) => ToolError::new(Code::OperationFailed, message),
        Error::OutcomeUnknown(message) => ToolError::new(Code::OutcomeUnknown, message)
            .with_next("Check history before trying again."),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::linq::client::tests::{client, fake_linq as fake_api};
    use crate::linq::listener::tests::{LISTENING, fake_linq_running, test_folder};

    /// A service on the fake API whose fake CLI runs `rest` (`$4` is the
    /// address it forwards to).
    async fn service(name: &str, api_url: &str, rest: &str) -> (LinqService, PathBuf) {
        let folder = test_folder(name);
        let program = fake_linq_running(&folder, rest);
        let downloads = folder.join("downloads");
        let service = LinqService::with(client(api_url), program.to_str().unwrap(), downloads)
            .await
            .unwrap();
        (service, folder)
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

        assert_eq!(service.receive().await, Inbound::Reconnected);

        // Reconnected comes only after the restarted CLI is listening.
        let runs = std::fs::read_to_string(folder.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 2, "started once, then restarted once");
    }

    #[tokio::test]
    async fn history_is_oldest_first_with_saved_attachments() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder) =
            service("history", &api.url, &format!("{LISTENING}\nsleep 5")).await;
        let photo = folder.join("downloads/chat-chat-123/msg-456-0-photo.jpg");
        std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
        std::fs::write(&photo, b"saved earlier").unwrap();

        let page = Page {
            limit: 20,
            cursor: None,
        };
        let history = service.history("chat-123", page).await.unwrap();

        let ids: Vec<&str> = history.items.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["msg-456", "msg-457"]);
        assert_eq!(history.items[0].files, [Attachment::Downloaded(photo)]);
    }

    #[tokio::test]
    async fn history_downloads_an_attachment_not_saved_yet() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder) = service(
            "history-download",
            &api.url,
            &format!("{LISTENING}\nsleep 5"),
        )
        .await;

        let page = Page {
            limit: 20,
            cursor: None,
        };
        let history = service.history("chat-123", page).await.unwrap();

        let photo = folder.join("downloads/chat-chat-123/msg-456-0-photo.jpg");
        assert_eq!(
            history.items[0].files,
            [Attachment::Downloaded(photo.clone())]
        );
        assert!(photo.exists());
    }

    #[tokio::test]
    async fn a_send_with_an_unknown_outcome_says_to_check_history() {
        let api = fake_api(StatusCode::BAD_GATEWAY).await;
        let (service, _) = service("send", &api.url, &format!("{LISTENING}\nsleep 5")).await;

        let error = service
            .send("chat-123", Some("hi"), None, &[])
            .await
            .unwrap_err();

        assert_eq!(error.code, Code::OutcomeUnknown);
        assert_eq!(
            error.next.as_deref(),
            Some("Check history before trying again.")
        );
    }
}
