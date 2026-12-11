//! A small client for Linq's partner REST API (v3).
//!
//! Every call is made once and never retried, since a retried send can reach a
//! phone twice: when a call may have reached Linq but no clear answer came
//! back, the caller gets an `outcome_unknown` error instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use super::markdown;
use super::message::{Handle, LinqMessage, RemoteFile, TAPBACKS};
use crate::error::{Code, ToolError};
use crate::provider::{Chat, Listing, Message, Page};

const BASE_URL: &str = "https://api.linqapp.com/api/partner";
const TIMEOUT: Duration = Duration::from_secs(30);

/// Linq did not act on the request: it was refused (4xx), never sent, or a
/// file to send couldn't be uploaded. Also any failed read.
fn failed(message: impl Into<String>) -> ToolError {
    ToolError::new(Code::OperationFailed, message)
}

/// Linq may or may not have acted on the request (5xx, timeout, or an
/// unreadable answer). Don't resend without checking first.
fn outcome_unknown(message: impl Into<String>) -> ToolError {
    ToolError::new(Code::OutcomeUnknown, message)
}

const WEBHOOKS: [&str; 2] = ["v3", "webhook-subscriptions"];

/// What a webhook call fails with while Linq can't resolve a new host yet.
pub const UNRESOLVED: &str = "Linq can't resolve the webhook host yet.";

/// A webhook subscription switchboard created. Holds its signing secret, so
/// it deliberately doesn't implement `Debug`.
#[derive(Deserialize)]
pub struct Subscription {
    pub id: String,
    #[serde(rename = "signing_secret")]
    pub secret: String,
}

/// Holds the API key, so it deliberately doesn't implement `Debug`.
pub struct Client {
    http: reqwest::Client,
    base_url: Url,
    api_key: String,
}

impl Client {
    /// A client using the API key the Linq CLI saved with `linq login`, in
    /// `profile` or else the CLI's current profile.
    pub fn from_cli_config(profile: Option<&str>) -> Result<Client, ToolError> {
        let home = std::env::home_dir()
            .ok_or_else(|| failed("no home folder to find the Linq CLI config in"))?;
        let api_key = read_api_key(&home.join(".linq/config.json"), profile)?;
        Ok(Client::new(BASE_URL, api_key, TIMEOUT))
    }

    pub(super) fn new(base_url: &str, api_key: String, timeout: Duration) -> Client {
        // One attempt per call: no protocol-level retries and no redirects,
        // either of which could repeat a send. Tests use a plain-HTTP local
        // server; against Linq, every request (uploads too) must be HTTPS.
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .https_only(base_url.starts_with("https:"))
            .build()
            .expect("the HTTP client settings are valid");
        Client {
            http,
            base_url: Url::parse(base_url).expect("the base URL is valid"),
            api_key,
        }
    }

    /// Send Markdown text and/or files as one message, optionally as a reply
    /// and with an iMessage effect, and return the new message's id. Each
    /// file is uploaded first; the message itself is one POST with an
    /// idempotency key.
    pub async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
        effect: Option<&str>,
    ) -> Result<String, ToolError> {
        let url = self.url(&["v3", "chats", chat_id, "messages"])?;
        let mut parts = Vec::new();
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            let (text, decorations) = markdown::format(text);
            let mut part = json!({"type": "text", "value": text});
            if !decorations.is_empty() {
                part["text_decorations"] = json!(decorations);
            }
            parts.push(part);
        }
        for path in files {
            let attachment_id = self.upload(path).await.map_err(|error| {
                failed(format!(
                    "couldn't upload {}: {}",
                    path.display(),
                    error.message
                ))
            })?;
            parts.push(json!({"type": "media", "attachment_id": attachment_id}));
        }

        let idempotency_key = Uuid::new_v4().to_string();
        let mut message = json!({"parts": parts, "idempotency_key": idempotency_key});
        if let Some(reply_to) = reply_to {
            message["reply_to"] = json!({"message_id": reply_to});
        }
        if let Some(name) = effect {
            let bubble = ["slam", "loud", "gentle", "invisible"].contains(&name);
            let kind = if bubble { "bubble" } else { "screen" };
            message["effect"] = json!({"type": kind, "name": name});
        }
        let request = self.http.post(url).json(&json!({"message": message}));

        #[derive(Deserialize)]
        struct Sent {
            message: SentMessage,
        }
        #[derive(Deserialize)]
        struct SentMessage {
            id: String,
        }
        let sent: Sent = read_json(self.call(request).await?).await?;
        Ok(sent.message.id)
    }

    /// Add an emoji reaction to a message, or remove our matching one. The
    /// six iMessage tapback emoji become tapbacks; any other is sent as a
    /// custom emoji.
    pub async fn react(
        &self,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<(), ToolError> {
        let operation = if remove { "remove" } else { "add" };
        let body = match tapback(emoji) {
            Some(tapback) => json!({"operation": operation, "type": tapback}),
            None => json!({"operation": operation, "type": "custom", "custom_emoji": emoji}),
        };
        let request = self
            .http
            .post(self.url(&["v3", "messages", message_id, "reactions"])?)
            .json(&body);
        self.call(request).await?;
        Ok(())
    }

    /// Show a typing indicator in a chat, or with `on` false clear it. Linq
    /// clears it on its own after about 90 seconds.
    pub async fn typing(&self, chat_id: &str, on: bool) -> Result<(), ToolError> {
        let url = self.url(&["v3", "chats", chat_id, "typing"])?;
        let request = match on {
            true => self.http.post(url),
            false => self.http.delete(url),
        };
        self.call(request).await?;
        Ok(())
    }

    /// The account's webhook subscriptions, as `(id, target_url)` pairs.
    pub async fn webhooks(&self) -> Result<Vec<(String, String)>, ToolError> {
        #[derive(Deserialize)]
        struct List {
            subscriptions: Vec<Listed>,
        }
        #[derive(Deserialize)]
        struct Listed {
            id: String,
            target_url: String,
        }
        let request = self.http.get(self.url(&WEBHOOKS)?);
        let list: List = read_json(self.call(request).await?).await?;
        let pairs = list.subscriptions.into_iter();
        Ok(pairs.map(|w| (w.id, w.target_url)).collect())
    }

    /// Subscribe `target_url` to new messages and reactions. Linq gives the
    /// signing secret only now.
    pub async fn create_webhook(&self, target_url: &str) -> Result<Subscription, ToolError> {
        let events = ["message.received", "reaction.added"];
        let body = json!({"target_url": target_url, "subscribed_events": events});
        let request = self.http.post(self.url(&WEBHOOKS)?).json(&body);
        read_json(self.call_targeting(request).await?).await
    }

    /// Send subscription `id`'s deliveries to `target_url`, keeping its secret.
    pub async fn point_webhook(&self, id: &str, target_url: &str) -> Result<(), ToolError> {
        let url = self.url(&[WEBHOOKS[0], WEBHOOKS[1], id])?;
        let request = self.http.put(url).json(&json!({"target_url": target_url}));
        self.call_targeting(request).await?;
        Ok(())
    }

    /// `call` for a request that sets a subscription's target URL, which
    /// Linq refuses while it can't resolve the URL's host. A subscription
    /// Linq doesn't have is `NotFound`.
    async fn call_targeting(&self, request: RequestBuilder) -> Result<Response, ToolError> {
        let response = self.answer(request).await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Err(ToolError::new(
                Code::NotFound,
                "Linq has no such subscription.",
            ));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            if body.contains("failed to resolve host") {
                return Err(failed(UNRESOLVED).with_next(
                    "Retry join once the host resolves; a new tunnel's can take a minute or two.",
                ));
            }
            return Err(refused(status, &body));
        }
        Ok(response)
    }

    pub async fn delete_webhook(&self, id: &str) -> Result<(), ToolError> {
        let url = self.url(&[WEBHOOKS[0], WEBHOOKS[1], id])?;
        self.call(self.http.delete(url)).await?;
        Ok(())
    }

    /// One page of the chats this account can see, most recent activity
    /// first.
    pub async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError> {
        let rows = self.get_page(&["v3", "chats"], "chats", page).await?;
        let chats = rows
            .items
            .into_iter()
            .filter_map(|row| serde_json::from_value::<LinqChat>(row).ok()?.into_chat());
        Ok(Listing {
            items: chats.collect(),
            next_cursor: rows.next_cursor,
        })
    }

    /// One page of a chat's messages, in the order Linq returns them, each
    /// with its attachments still on Linq's servers.
    pub async fn list_messages(
        &self,
        chat_id: &str,
        page: Page,
    ) -> Result<Listing<(Message, Vec<RemoteFile>)>, ToolError> {
        let path = ["v3", "chats", chat_id, "messages"];
        let rows = self.get_page(&path, "messages", page).await?;
        let messages = rows.items.into_iter().filter_map(|row| {
            serde_json::from_value::<LinqMessage>(row)
                .ok()?
                .into_message()
        });
        Ok(Listing {
            items: messages.collect(),
            next_cursor: rows.next_cursor,
        })
    }

    /// The text of message `message_id`'s first part, if Linq gives the
    /// message, it is in chat `chat_id` and that part is text.
    /// Given up on after 3 seconds, so it can't hold up the messages behind it.
    pub async fn message_text(&self, chat_id: &str, message_id: &str) -> Option<String> {
        let url = self.url(&["v3", "messages", message_id]).ok()?;
        let request = self.http.get(url).timeout(Duration::from_secs(3));
        let message: LinqMessage = read_json(self.call(request).await.ok()?).await.ok()?;
        (message.chat_id.as_deref() == Some(chat_id)).then_some(())?;
        message.into_first_part_text()
    }

    /// Read one page of a list, its rows still to be decoded one by one so
    /// an unreadable row is skipped alone. A read changes nothing, so it
    /// fails rather than leaving the outcome unknown.
    async fn get_page(
        &self,
        path: &[&str],
        rows: &str,
        page: Page,
    ) -> Result<Listing<Value>, ToolError> {
        let mut request = self
            .http
            .get(self.url(path)?)
            .query(&[("limit", page.limit)]);
        if let Some(cursor) = page.cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let read = async { read_json::<Value>(self.call(request).await?).await };
        let mut answer = read.await.map_err(|error| failed(error.message))?;
        let Some(Value::Array(items)) = answer.get_mut(rows).map(Value::take) else {
            return Err(failed(format!("Linq's answer has no list of {rows}")));
        };
        let next_cursor = answer["next_cursor"].as_str().map(String::from);
        Ok(Listing { items, next_cursor })
    }

    /// Save an attachment to `path`. Its link is public, so no API key goes
    /// with it.
    pub async fn download(&self, url: &str, path: &Path) -> Result<(), ToolError> {
        let unreadable = |error: reqwest::Error| failed(error.without_url().to_string());
        let response = self.http.get(url).send().await.map_err(unreadable)?;
        if !response.status().is_success() {
            let status = response.status();
            return Err(failed(format!("the download was refused with {status}")));
        }
        let bytes = response.bytes().await.map_err(unreadable)?;
        // Write beside the file and rename, so a failed write never leaves a
        // partial file at `path` that looks downloaded. The temporary name is
        // unique, so two downloads to the same path never share one.
        let mut partial = path.as_os_str().to_owned();
        partial.push(format!(".{}.part", Uuid::new_v4()));
        let save = async {
            tokio::fs::write(&partial, bytes).await?;
            tokio::fs::rename(&partial, path).await
        };
        let saved = save.await;
        if saved.is_err() {
            let _ = tokio::fs::remove_file(&partial).await;
        }
        saved.map_err(|error| failed(error.to_string()))
    }

    /// Upload one file to Linq's storage and return its attachment id.
    async fn upload(&self, path: &Path) -> Result<String, ToolError> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|error| failed(error.to_string()))?;
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let request = self
            .http
            .post(self.url(&["v3", "attachments"])?)
            .json(&json!({
                "filename": filename,
                "content_type": content_type(path),
                "size_bytes": bytes.len(),
            }));

        #[derive(Deserialize)]
        struct Slot {
            attachment_id: String,
            upload_url: String,
            required_headers: HashMap<String, String>,
        }
        let slot: Slot = read_json(self.call(request).await?).await?;

        // The upload URL is presigned storage, not Linq's API: no API key, and
        // the signed headers exactly as given.
        let mut put = self.http.put(&slot.upload_url).body(bytes);
        for (name, value) in &slot.required_headers {
            put = put.header(name, value);
        }
        // The error would otherwise show the signed upload URL.
        let response = put
            .send()
            .await
            .map_err(|error| failed(error.without_url().to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!(
                "the upload was refused with {}",
                response.status()
            )));
        }
        Ok(slot.attachment_id)
    }

    /// The API URL for these path segments. Each segment is escaped, and
    /// segments a URL would drop are refused, so an id can't change which
    /// endpoint is called.
    fn url(&self, segments: &[&str]) -> Result<Url, ToolError> {
        if segments
            .iter()
            .any(|segment| ["", ".", ".."].contains(segment))
        {
            return Err(failed("an id can't be empty, \".\" or \"..\""));
        }
        let mut url = self.base_url.clone();
        url.path_segments_mut()
            .expect("the base URL is http(s)")
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// Make one API request and sort out what its failure means.
    async fn call(&self, request: RequestBuilder) -> Result<Response, ToolError> {
        let response = self.answer(request).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(refused(status, &response.text().await.unwrap_or_default()));
        }
        Ok(response)
    }

    /// Make one API request, failing if Linq gave no clear answer. A 4xx
    /// answer is returned for the caller to read.
    async fn answer(&self, request: RequestBuilder) -> Result<Response, ToolError> {
        let response = request
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    failed(format!("couldn't reach Linq: {error}"))
                } else {
                    outcome_unknown(format!("no answer from Linq: {error}"))
                }
            })?;
        let status = response.status();
        if status.is_server_error() {
            return Err(outcome_unknown(format!("Linq answered {status}")));
        }
        Ok(response)
    }
}

/// Linq refused a request. Its answer can quote what was sent, so only its
/// error code is passed on.
fn refused(status: StatusCode, body: &str) -> ToolError {
    let answer: Option<Value> = serde_json::from_str(body).ok();
    match answer.and_then(|answer| answer["error"]["code"].as_i64()) {
        Some(code) => failed(format!("Linq answered {status} (Linq error {code})")),
        None => failed(format!("Linq answered {status}")),
    }
}

#[derive(Deserialize)]
struct LinqChat {
    id: Option<String>,
    display_name: Option<String>,
    is_group: Option<bool>,
    handles: Option<Vec<Handle>>,
}

impl LinqChat {
    fn into_chat(self) -> Option<Chat> {
        let others: Vec<String> = self
            .handles
            .into_iter()
            .flatten()
            .filter(|handle| handle.is_me != Some(true))
            .filter_map(|handle| handle.handle)
            .collect();
        let title = self
            .display_name
            .filter(|name| !name.is_empty())
            .or_else(|| (!others.is_empty()).then(|| others.join(", ")));
        Some(Chat {
            id: self.id?,
            title,
            group: self.is_group.unwrap_or(false),
        })
    }
}

/// Linq accepted the request, so an answer we can't read leaves the outcome
/// unknown rather than failed.
async fn read_json<T: DeserializeOwned>(response: Response) -> Result<T, ToolError> {
    response
        .json()
        .await
        .map_err(|error| outcome_unknown(format!("unreadable answer from Linq: {error}")))
}

const SIGNED_OUT: &str = "no Linq API key found: run `linq signup` for a new account, \
     or `linq login --token YOUR_API_TOKEN` (replacing YOUR_API_TOKEN) for an existing one";

/// Read the API key of `profile`, or else of the current profile, from the
/// Linq CLI's config file.
fn read_api_key(path: &Path, profile: Option<&str>) -> Result<String, ToolError> {
    let not_logged_in = || match profile {
        Some(name) => failed(format!(
            "no Linq API key in profile \"{name}\": run `linq profile create {name} \
             --token YOUR_API_TOKEN` (replacing YOUR_API_TOKEN)"
        )),
        None => failed(SIGNED_OUT),
    };
    let text = std::fs::read_to_string(path).map_err(|_| not_logged_in())?;
    let config: Value = serde_json::from_str(&text).map_err(|_| not_logged_in())?;
    let current = config["profile"].as_str().unwrap_or("default");
    let profile = profile.unwrap_or(current);
    config["profiles"][profile]["token"]
        .as_str()
        .map(String::from)
        .ok_or_else(not_logged_in)
}

/// The iMessage tapback for an emoji, if it has one. The emoji may come with
/// or without the U+FE0F variation selector.
fn tapback(emoji: &str) -> Option<&'static str> {
    let emoji = emoji.trim_end_matches('\u{FE0F}');
    TAPBACKS
        .iter()
        .find_map(|&(kind, glyph)| (glyph.trim_end_matches('\u{FE0F}') == emoji).then_some(kind))
}

/// Linq needs a declared content type for each upload; it accepts a fixed
/// list, so an unknown extension is refused by Linq with a clear error.
fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/x-m4a",
        "wav" => "audio/x-wav",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" => "text/html",
        "json" => "application/json",
        "zip" => "application/zip",
        "vcf" => "text/vcard",
        "ics" => "text/calendar",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
    use tokio::net::TcpListener;

    use super::*;
    use crate::provider::linq::webhook::tests::signing_secret;

    /// The webhook URL a leftover subscription on the fake server points at.
    pub(crate) const WEBHOOK_URL: &str = "https://hooks.example.com/linq";

    /// One request the fake Linq server received.
    pub(crate) struct Seen {
        pub(crate) method: Method,
        pub(crate) path: String,
        headers: HeaderMap,
        body: Bytes,
    }

    impl Seen {
        pub(crate) fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }

        fn is_message_post(&self) -> bool {
            self.method == Method::POST && self.path.ends_with("/messages")
        }
    }

    #[derive(Clone)]
    pub(crate) struct FakeLinq {
        pub(crate) url: String,
        /// How the fake answers a message send.
        send_status: StatusCode,
        pub(crate) seen: Arc<Mutex<Vec<Seen>>>,
    }

    /// Start a fake Linq API on a local port that answers like Linq does,
    /// except that message sends get `send_status`.
    pub(crate) async fn fake_linq(send_status: StatusCode) -> FakeLinq {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = FakeLinq {
            url: format!("http://{}", listener.local_addr().unwrap()),
            send_status,
            seen: Arc::default(),
        };
        let app = axum::Router::new()
            .fallback(answer)
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    async fn answer(
        State(fake): State<FakeLinq>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> (StatusCode, [(header::HeaderName, String); 1], Json<Value>) {
        let mut seen = fake.seen.lock().unwrap();
        let reply = match (method.as_str(), uri.path()) {
            ("POST", "/v3/attachments") => {
                let id = format!("att-{}", seen.len());
                // A file named "unreachable" gets an upload URL nothing listens on.
                let upload_to = if body.windows(11).any(|w| w == b"unreachable") {
                    "http://127.0.0.1:1"
                } else {
                    &fake.url
                };
                let slot = json!({
                    "attachment_id": id,
                    "upload_url": format!("{upload_to}/upload/{id}?signature=fake-signature"),
                    "required_headers": {"content-type": "image/png"},
                });
                (StatusCode::OK, slot)
            }
            ("POST", path) if path.ends_with("/messages") => {
                let sent = json!({"chat_id": "chat-123", "message": {"id": "msg-456"}});
                (fake.send_status, sent)
            }
            ("GET", "/v3/chats") => (StatusCode::OK, chats_page()),
            ("GET", "/v3/webhook-subscriptions") => {
                let subscriptions = json!({"subscriptions": [
                    {"id": "sub-leftover", "target_url": format!("{WEBHOOK_URL}?switchboard=1")},
                    // Another integration's, on the same URL.
                    {"id": "sub-other", "target_url": WEBHOOK_URL},
                    // Quick tunnels: one of switchboard's that's gone, and one
                    // that's live; a webhook_url and another's that are gone.
                    {"id": "sub-gone", "target_url": "https://gone-a1.trycloudflare.com/?switchboard=tunnel"},
                    {"id": "sub-live", "target_url": "https://live-b2.trycloudflare.com/?switchboard=tunnel"},
                    {"id": "sub-gone-url", "target_url": "https://gone-c3.trycloudflare.com/?switchboard=1"},
                    {"id": "sub-gone-other", "target_url": "https://gone-d4.trycloudflare.com/"},
                ]});
                (StatusCode::OK, subscriptions)
            }
            ("PUT", _) if body.windows(12).any(|w| w == b"unsubscribed") => {
                (StatusCode::NOT_FOUND, json!({"error": {"code": 1004}}))
            }
            ("POST", "/v3/webhook-subscriptions")
                if body.windows(10).any(|w| w == b"unresolved") =>
            {
                let error = json!({"error": {"code": 1005, "message": "invalid target_url: failed to resolve host"}});
                (StatusCode::BAD_REQUEST, error)
            }
            ("POST", "/v3/webhook-subscriptions") => {
                let created = json!({"id": "sub-new", "signing_secret": signing_secret()});
                (StatusCode::CREATED, created)
            }
            ("GET", "/v3/chats/chat-123/messages") => (StatusCode::OK, messages_page(&fake.url)),
            ("GET", "/v3/messages/msg-457") => (
                StatusCode::OK,
                messages_page(&fake.url)["messages"][0].take(),
            ),
            ("GET", "/v3/messages/msg-photo") => (
                StatusCode::OK,
                json!({"id": "msg-photo", "chat_id": "chat-123", "sent_at": "2026-12-04T18:04:00Z",
                    "parts": [{"type": "media", "url": "https://cdn.example.com/a.jpg"},
                        {"type": "text", "value": "Book it?"}]}),
            ),
            ("GET", "/v3/chats/chat-down/messages") => (StatusCode::BAD_GATEWAY, json!({})),
            ("GET", "/v3/chats/chat-odd/messages") => (StatusCode::OK, json!(["not a page"])),
            _ => (StatusCode::OK, json!({})),
        };
        seen.push(Seen {
            method,
            path: uri.to_string(),
            headers,
            body,
        });
        // A redirect to the same place, which a following client would act on.
        let location = [(header::LOCATION, uri.to_string())];
        (reply.0, location, Json(reply.1))
    }

    fn chats_page() -> Value {
        json!({
            "chats": [
                {
                    "id": "chat-123",
                    "display_name": null,
                    "is_group": false,
                    "handles": [
                        {"handle": "+15555550199", "is_me": true},
                        {"handle": "+15555550100", "is_me": false},
                    ],
                },
                {"id": "chat-124", "display_name": "Book club", "is_group": true, "handles": null},
                {"id": "chat-125", "display_name": "", "handles": [{"handle": "+15555550101"}]},
                {"id": 7},
                {"display_name": "no id, skipped"},
            ],
            "next_cursor": "20",
        })
    }

    fn messages_page(url: &str) -> Value {
        json!({
            "messages": [
                {
                    "id": "msg-457",
                    "chat_id": "chat-123",
                    "is_from_me": true,
                    "from_handle": {"handle": "+15555550199", "is_me": true},
                    "parts": [{"type": "text", "value": "On it", "reactions": [
                        {"type": "love", "is_me": false, "handle": {"handle": "+15555550100"}},
                        {"type": "sticker", "is_me": false, "handle": {"handle": "+15555550100"}},
                        null,
                    ]}],
                    "sent_at": "2026-12-04T18:03:00Z",
                    "created_at": "2026-12-04T18:03:00Z",
                },
                {
                    "id": "msg-456",
                    "chat_id": "chat-123",
                    "is_from_me": false,
                    "from_handle": {"handle": "+15555550100", "is_me": false},
                    "parts": [{"type": "media", "url": format!("{url}/cdn/photo.jpg"), "filename": "photo.jpg"}],
                    "sent_at": null,
                    "created_at": "2026-12-04T18:02:11Z",
                },
                {"id": "msg-455", "parts": "not a list", "sent_at": "2026-12-04T18:01:00Z"},
            ],
            "next_cursor": null,
        })
    }

    fn page(limit: usize) -> Page {
        Page {
            limit,
            cursor: None,
        }
    }

    pub(crate) fn client(url: &str) -> Client {
        Client::new(url, "test-key".into(), Duration::from_secs(5))
    }

    fn temp_file(name: &str, contents: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("switchboard-{}-{name}", std::process::id()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[tokio::test]
    async fn text_and_two_files_go_out_as_one_message() {
        let linq = fake_linq(StatusCode::OK).await;
        let files = [temp_file("a.png", b"first"), temp_file("b.png", b"second")];

        let id = client(&linq.url)
            .send(
                "chat-123",
                Some("Here you go"),
                Some("msg-100"),
                &files,
                None,
            )
            .await;

        assert_eq!(id, Ok("msg-456".to_string()));
        let seen = linq.seen.lock().unwrap();
        let calls: Vec<String> = seen
            .iter()
            .map(|s| format!("{} {}", s.method, s.path))
            .collect();
        assert_eq!(
            calls,
            [
                "POST /v3/attachments",
                "PUT /upload/att-0?signature=fake-signature",
                "POST /v3/attachments",
                "PUT /upload/att-2?signature=fake-signature",
                "POST /v3/chats/chat-123/messages",
            ]
        );
        assert_eq!(
            seen[0].json(),
            json!({"filename": files[0].file_name().unwrap().to_str(), "content_type": "image/png", "size_bytes": 5})
        );

        let upload = &seen[1];
        assert_eq!(upload.body.as_ref(), b"first");
        assert_eq!(upload.headers["content-type"], "image/png");
        assert!(upload.headers.get("authorization").is_none());

        let send = &seen[4];
        assert_eq!(send.headers["authorization"], "Bearer test-key");
        let message = &send.json()["message"];
        assert_eq!(
            message["parts"],
            json!([
                {"type": "text", "value": "Here you go"},
                {"type": "media", "attachment_id": "att-0"},
                {"type": "media", "attachment_id": "att-2"},
            ])
        );
        assert_eq!(message["reply_to"], json!({"message_id": "msg-100"}));
        assert!(!message["idempotency_key"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn markdown_and_an_effect_become_linq_formatting() {
        let linq = fake_linq(StatusCode::OK).await;
        let client = client(&linq.url);
        for effect in ["slam", "confetti"] {
            let sent = client.send("chat-123", Some("**Done**"), None, &[], Some(effect));
            assert_eq!(sent.await, Ok("msg-456".to_string()));
        }
        let seen = linq.seen.lock().unwrap();
        let sends: Vec<Value> = seen.iter().map(|s| s.json()["message"].clone()).collect();
        let text = json!([{"type": "text", "value": "Done", "text_decorations": [{"range": [0, 4], "style": "bold"}]}]);
        assert_eq!(sends[0]["parts"], text);
        assert_eq!(
            sends[0]["effect"],
            json!({"type": "bubble", "name": "slam"})
        );
        assert_eq!(
            sends[1]["effect"],
            json!({"type": "screen", "name": "confetti"})
        );
    }

    #[tokio::test]
    async fn a_file_alone_is_one_message_without_a_text_part() {
        let linq = fake_linq(StatusCode::OK).await;
        let files = [temp_file("alone.png", b"bytes")];

        let id = client(&linq.url)
            .send("chat-123", None, None, &files, None)
            .await;

        assert_eq!(id, Ok("msg-456".to_string()));
        let seen = linq.seen.lock().unwrap();
        let sends: Vec<&Seen> = seen.iter().filter(|s| s.is_message_post()).collect();
        assert_eq!(sends.len(), 1);
        assert_eq!(
            sends[0].json()["message"]["parts"],
            json!([{"type": "media", "attachment_id": "att-0"}])
        );
    }

    #[tokio::test]
    async fn a_timeout_on_send_is_outcome_unknown_and_not_retried() {
        // A server that accepts connections and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(Mutex::new(Vec::new()));
        let held = connections.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                held.lock().unwrap().push(socket);
            }
        });
        let client = Client::new(&url, "test-key".into(), Duration::from_millis(200));

        let result = client.send("chat-123", Some("hi"), None, &[], None).await;

        assert!(
            matches!(&result, Err(error) if error.code == Code::OutcomeUnknown),
            "{result:?}"
        );
        assert_eq!(connections.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unreachable_linq_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);

        let result = client(&url)
            .send("chat-123", Some("hi"), None, &[], None)
            .await;

        assert!(
            matches!(&result, Err(error) if error.code == Code::OperationFailed),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn an_error_answer_to_a_send_is_not_retried() {
        for (status, outcome_unknown) in [
            (StatusCode::BAD_REQUEST, false),
            (StatusCode::TEMPORARY_REDIRECT, false),
            (StatusCode::BAD_GATEWAY, true),
        ] {
            let linq = fake_linq(status).await;

            let error = client(&linq.url)
                .send("chat-123", Some("hi"), None, &[], None)
                .await
                .unwrap_err();

            let unknown = error.code == Code::OutcomeUnknown;
            assert_eq!(unknown, outcome_unknown, "{status}: {error:?}");
            // Linq's answer isn't quoted: it can repeat what was sent.
            assert!(!error.message.contains("msg-456"), "{error:?}");
            let seen = linq.seen.lock().unwrap();
            assert_eq!(
                seen.iter().filter(|s| s.is_message_post()).count(),
                1,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_upload_does_not_show_the_signed_url() {
        let linq = fake_linq(StatusCode::OK).await;
        let files = [temp_file("unreachable.png", b"bytes")];

        let error = client(&linq.url)
            .send("chat-123", None, None, &files, None)
            .await
            .unwrap_err();

        assert_eq!(error.code, Code::OperationFailed, "{error:?}");
        assert!(!error.message.contains("fake-signature"), "{error:?}");
        let seen = linq.seen.lock().unwrap();
        assert!(!seen.iter().any(Seen::is_message_post));
    }

    #[tokio::test]
    async fn reactions_map_tapback_emoji_and_send_others_as_custom() {
        let linq = fake_linq(StatusCode::OK).await;
        let client = client(&linq.url);
        let cases = [
            ("❤️", false, json!({"operation": "add", "type": "love"})),
            ("❤", false, json!({"operation": "add", "type": "love"})),
            ("👍", true, json!({"operation": "remove", "type": "like"})),
            ("👎", false, json!({"operation": "add", "type": "dislike"})),
            ("😂", false, json!({"operation": "add", "type": "laugh"})),
            (
                "‼️",
                false,
                json!({"operation": "add", "type": "emphasize"}),
            ),
            ("‼", false, json!({"operation": "add", "type": "emphasize"})),
            ("❓", false, json!({"operation": "add", "type": "question"})),
            (
                "🎉",
                false,
                json!({"operation": "add", "type": "custom", "custom_emoji": "🎉"}),
            ),
            (
                "👍🏽",
                false,
                json!({"operation": "add", "type": "custom", "custom_emoji": "👍🏽"}),
            ),
        ];

        for (emoji, remove, _) in &cases {
            client.react("msg-456", emoji, *remove).await.unwrap();
        }

        let seen = linq.seen.lock().unwrap();
        for (request, (emoji, _, body)) in seen.iter().zip(&cases) {
            assert_eq!(request.method, Method::POST, "{emoji}");
            assert_eq!(request.path, "/v3/messages/msg-456/reactions", "{emoji}");
            assert_eq!(&request.json(), body, "{emoji}");
        }
        assert_eq!(seen.len(), cases.len());
    }

    #[tokio::test]
    async fn typing_starts_with_a_post_and_stops_with_a_delete() {
        let linq = fake_linq(StatusCode::OK).await;

        client(&linq.url).typing("chat-123", true).await.unwrap();
        client(&linq.url).typing("chat-123", false).await.unwrap();

        let seen = linq.seen.lock().unwrap();
        let seen: Vec<_> = seen.iter().map(|r| (&r.method, r.path.as_str())).collect();
        let path = "/v3/chats/chat-123/typing";
        assert_eq!(seen, [(&Method::POST, path), (&Method::DELETE, path)]);
    }

    #[tokio::test]
    async fn chats_are_listed_a_page_at_a_time() {
        let linq = fake_linq(StatusCode::OK).await;

        let page = Page {
            limit: 2,
            cursor: Some("10".into()),
        };
        let chats = client(&linq.url).list_chats(page).await.unwrap();

        assert_eq!(
            chats.items,
            [
                Chat {
                    id: "chat-123".into(),
                    title: Some("+15555550100".into()),
                    group: false,
                },
                Chat {
                    id: "chat-124".into(),
                    title: Some("Book club".into()),
                    group: true,
                },
                Chat {
                    id: "chat-125".into(),
                    title: Some("+15555550101".into()),
                    group: false,
                },
            ]
        );
        assert_eq!(chats.next_cursor, Some("20".into()));
        assert_eq!(
            linq.seen.lock().unwrap()[0].path,
            "/v3/chats?limit=2&cursor=10"
        );
    }

    #[tokio::test]
    async fn history_reads_messages_from_me_and_from_others() {
        let linq = fake_linq(StatusCode::OK).await;

        let messages = client(&linq.url)
            .list_messages("chat-123", page(20))
            .await
            .unwrap();

        assert_eq!(
            messages.items,
            [
                (
                    Message {
                        id: "msg-457".into(),
                        from: "me".into(),
                        sent: "2026-12-04T18:03:00Z".into(),
                        text: "On it".into(),
                        reply_to: None,
                        files: vec![],
                        // Neither a sticker nor an unreadable entry is shown.
                        reactions: vec!["❤️ +15555550100".into()],
                    },
                    vec![]
                ),
                (
                    Message {
                        id: "msg-456".into(),
                        from: "+15555550100".into(),
                        sent: "2026-12-04T18:02:11Z".into(),
                        text: String::new(),
                        reply_to: None,
                        files: vec![],
                        reactions: vec![],
                    },
                    vec![RemoteFile {
                        url: format!("{}/cdn/photo.jpg", linq.url),
                        filename: "photo.jpg".into(),
                    }]
                ),
            ]
        );
        assert_eq!(messages.next_cursor, None);
        assert_eq!(
            linq.seen.lock().unwrap()[0].path,
            "/v3/chats/chat-123/messages?limit=20"
        );
    }

    #[tokio::test]
    async fn a_failed_read_is_a_failure_not_an_unknown_outcome() {
        let linq = fake_linq(StatusCode::OK).await;

        // A 502, then a 200 whose answer isn't a page.
        for chat in ["chat-down", "chat-odd"] {
            let result = client(&linq.url).list_messages(chat, page(20)).await;

            assert!(
                matches!(&result, Err(error) if error.code == Code::OperationFailed),
                "{chat}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn reading_a_file_to_upload_leaves_the_thread_free() {
        let linq = fake_linq(StatusCode::OK).await;
        // A named pipe has nothing to read until a writer arrives a second
        // later, so a read that blocks the thread holds up the timer too.
        let pipe = std::env::temp_dir().join(format!("switchboard-{}-pipe", std::process::id()));
        let _ = std::fs::remove_file(&pipe);
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let writer_pipe = pipe.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            std::fs::write(writer_pipe, b"bytes").unwrap();
        });
        let client = client(&linq.url);
        let files = [pipe];
        let started = std::time::Instant::now();

        tokio::select! {
            _ = client.send("chat-123", None, None, &files, None) => panic!("sent before the file was written"),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }

        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn ids_stay_inside_their_own_path_segment() {
        let client = Client::new(
            "https://example.com/api/partner",
            "test-key".into(),
            TIMEOUT,
        );

        let url = |id| client.url(&["v3", "chats", id, "typing"]);

        assert_eq!(
            url("a/b?c").map(String::from),
            Ok("https://example.com/api/partner/v3/chats/a%2Fb%3Fc/typing".into())
        );
        for id in ["", ".", ".."] {
            assert!(url(id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn the_api_key_comes_from_the_cli_configs_current_profile() {
        let config = json!({
            "version": 2,
            "profile": "work",
            "profiles": {"default": {"token": "default-key"}, "work": {"token": "work-key"}},
        });
        let path = temp_file("config.json", config.to_string().as_bytes());

        assert_eq!(read_api_key(&path, None), Ok("work-key".to_string()));
        let named = read_api_key(&path, Some("default"));
        assert_eq!(named, Ok("default-key".to_string()), "a folder's profile");
        let missing = read_api_key(&path, Some("home")).unwrap_err();
        assert!(
            missing.message.contains("profile \"home\""),
            "{}",
            missing.message
        );
    }

    #[test]
    fn a_config_without_a_key_says_to_log_in() {
        let path = temp_file("empty-config.json", br#"{"profiles": {"default": {}}}"#);

        let error = read_api_key(&path, None).unwrap_err();

        assert_eq!(error.message, SIGNED_OUT);
    }
}
