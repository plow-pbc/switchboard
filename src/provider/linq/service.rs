//! The `linq` chat service: the REST client for actions and reads, and, from
//! a saved chat or the first join, a source of new messages: the session's own
//! webhook subscription when `switchboard.toml` sets a `webhook_url` and its
//! port is free or asks for a quick tunnel, otherwise the CLI's webhook
//! listener.

use std::cell::{Cell, OnceCell as Lazy, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, OnceCell};
use tokio::time::Instant;

use super::client::{self, Client};
use super::listener::Listener;
use super::message::{Received, RemoteFile};
use super::settings::{self, Webhook};
use super::tunnel::Tunnel;
use super::webhook::{self, Receiver};
use crate::error::{Code, ToolError};
use crate::provider::{
    Attachment, Chat, Inbound, Listing, Message, Page, Provider, instant, newer_than,
};

/// How long to wait before starting the listener again after it exits, so a
/// CLI that fails at once doesn't spin.
const RESTART_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(5)
};

/// The longest wait between quick tunnel restarts. Each failed restart
/// doubles the wait up to this, since Cloudflare limits how often quick
/// tunnels can be created.
const MAX_RESTART_DELAY: Duration = Duration::from_secs(10 * 60);

/// How often, and how many times, to try subscribing a new quick tunnel's
/// URL while Linq can't resolve its host yet, which takes it a minute or so.
const RESOLVE_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(15)
};
const RESOLVE_TRIES: u32 = 12;

/// How often to catch up while the listener runs. Linq's relay can stop
/// forwarding events while the CLI stays connected, and then only reading
/// history finds new messages, so a missed one arrives within this long.
const CATCH_UP_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(120)
};

/// How long deleting the webhook subscription may hold up the session's end.
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);

/// Where new messages come from.
enum Source {
    Relay(Box<Listener>),
    Webhook(Receiver),
    Tunnel(Receiver, Box<Tunnel>),
}

impl Source {
    async fn next(&mut self) -> Option<Received> {
        match self {
            Source::Relay(listener) => listener.next().await,
            Source::Webhook(receiver) => receiver.next().await,
            Source::Tunnel(receiver, tunnel) => tokio::select! {
                biased;
                received = receiver.next() => received,
                () = tunnel.gone() => None,
            },
        }
    }
}

/// How a session receives, fixed by the first start that works so that
/// restarts receive the same way.
#[derive(Clone, Copy)]
enum Mode {
    Relay,
    /// Through its own webhook subscription, on this local port.
    Webhook(u16),
    /// Through its own webhook subscription, to a quick tunnel.
    Tunnel,
}

/// The query parameter switchboard adds to `webhook_url`, which marks the
/// subscriptions to it as switchboard's. The receiver serves any path and
/// query.
const MARK: (&str, &str) = ("switchboard", "1");
/// The mark on subscriptions to a quick tunnel switchboard runs itself.
const TUNNEL_MARK: (&str, &str) = ("switchboard", "tunnel");

/// The webhook subscription this session created. It lasts as long as the
/// service, whatever happens to the receiver, and is deleted by `close`.
struct Subscribed {
    id: String,
    url: String,
    key: Arc<[u8]>,
}

pub struct LinqProvider {
    /// Made at first use, so a session starts even when the Linq CLI isn't
    /// logged in, and each Linq action then says so.
    client: Lazy<Client>,
    /// The Linq CLI to run for the listener: `linq`, or a fake in tests.
    /// None when only the REST API is used: then nothing is received.
    program: Option<String>,
    /// The `cloudflared` to run for a quick tunnel.
    cloudflared: String,
    /// `switchboard.toml`, read for the webhook settings at each start and
    /// on each catch-up. None in tests that don't need one.
    config: Option<PathBuf>,
    /// The Linq CLI profile the config file names, used instead of the
    /// CLI's current one for the API key and the listener.
    profile: Option<String>,
    /// Set once `listen` has started it.
    listener: OnceCell<Mutex<Source>>,
    mode: Cell<Option<Mode>>,
    subscription: RefCell<Option<Subscribed>>,
    /// Whether a problem with the webhook settings has been shown, so it is
    /// shown once rather than on every catch-up.
    warned: Cell<bool>,
    /// Notified when the listener starts.
    started: Notify,
    /// Where incoming attachments are saved.
    downloads: PathBuf,
    /// A socket a test bound to the webhook port, listened on in place of
    /// binding the port, so that nothing else can take the port first.
    #[cfg(test)]
    reserved: RefCell<Option<std::net::TcpListener>>,
    /// When `receive` next says to catch up, if no message comes first.
    catch_up_at: Cell<Instant>,
    /// How long to wait before the next restart.
    restart_delay: Cell<Duration>,
    /// When to start the listener again, once it has ended.
    restart_at: Cell<Option<Instant>>,
}

impl LinqProvider {
    /// Linq through the Linq CLI's API key; `listen` starts receiving as
    /// the config file at `config` says.
    /// The file's webhook settings are checked now, so a mistake shows at
    /// once.
    pub fn receiving(downloads: PathBuf, config: &Path) -> Result<LinqProvider, String> {
        settings::webhook(config)?;
        settings::tunnel(config)?;
        LinqProvider::with(Lazy::new(), Some("linq"), downloads, Some(config))
    }

    /// Linq through the Linq CLI's API key, never listening: actions and
    /// reads work, and `receive` never returns.
    pub fn connect(downloads: PathBuf, config: &Path) -> Result<LinqProvider, String> {
        LinqProvider::with(Lazy::new(), None, downloads, Some(config))
    }

    fn with(
        client: Lazy<Client>,
        program: Option<&str>,
        downloads: PathBuf,
        config: Option<&Path>,
    ) -> Result<LinqProvider, String> {
        std::fs::create_dir_all(&downloads).map_err(|error| error.to_string())?;
        let profile = config.map(|path| crate::config::setting(path, "linq", "profile"));
        Ok(LinqProvider {
            client,
            program: program.map(str::to_owned),
            cloudflared: "cloudflared".to_owned(),
            config: config.map(Path::to_owned),
            profile: profile.transpose()?.flatten(),
            listener: OnceCell::new(),
            mode: Cell::new(None),
            subscription: RefCell::new(None),
            warned: Cell::new(false),
            started: Notify::new(),
            downloads,
            #[cfg(test)]
            reserved: RefCell::new(None),
            catch_up_at: Cell::new(Instant::now() + CATCH_UP_EVERY),
            restart_delay: Cell::new(RESTART_DELAY),
            restart_at: Cell::new(None),
        })
    }

    /// The REST client, made with the Linq CLI's API key the first time
    /// it's needed. Fails with `operation_failed` until the CLI is logged in.
    fn client(&self) -> Result<&Client, ToolError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = Client::from_cli_config(self.profile.as_deref())?;
        Ok(self.client.get_or_init(|| client))
    }

    /// The webhook settings in the config file, if it sets any.
    fn webhook(&self) -> Result<Option<Webhook>, String> {
        let Some(path) = &self.config else {
            return Ok(None);
        };
        settings::webhook(path)
    }

    /// Start receiving the way this session does. The first time, that is
    /// through a quick tunnel when the config file asks for one, through a
    /// webhook subscription when `webhook_url` is set and its port is free,
    /// and otherwise through the CLI `program`'s relay.
    async fn start(&self, program: &str) -> Result<Source, ToolError> {
        let tunnel = match (self.mode.get(), &self.config) {
            (Some(mode), _) => matches!(mode, Mode::Tunnel),
            (None, Some(path)) => settings::tunnel(path).map_err(failed)?,
            (None, None) => false,
        };
        if tunnel {
            let source = self.start_tunnel().await?;
            self.mode.set(Some(Mode::Tunnel));
            return Ok(source);
        }
        let webhook = match self.mode.get() {
            Some(Mode::Relay | Mode::Tunnel) => None,
            Some(Mode::Webhook(port)) => Some((port, None)),
            None => {
                let webhook = self.webhook().map_err(failed)?;
                webhook.map(|Webhook { url, port }| (port, Some(url)))
            }
        };
        if let Some((port, url)) = webhook {
            match self.bind(port).await {
                Ok(socket) => {
                    let key = match url {
                        Some(url) => self.subscribe(&url, MARK).await?,
                        None => self
                            .subscription
                            .borrow()
                            .as_ref()
                            .map(|s| s.key.clone())
                            .ok_or_else(|| {
                                failed("the Linq webhook subscription was deleted".into())
                            })?,
                    };
                    self.mode.set(Some(Mode::Webhook(port)));
                    return Ok(Source::Webhook(Receiver::serve(socket, key)));
                }
                Err(error) if self.mode.get().is_some() => {
                    return Err(failed(format!("can't listen on port {port}: {error}")));
                }
                // Most likely another session on this machine has it.
                Err(error) => eprintln!(
                    "switchboard: can't listen on port {port} ({error}), so this session \
                     receives through the Linq CLI instead of webhook_url"
                ),
            }
        }
        let listener = Listener::start(program, self.profile.as_deref())
            .await
            .map_err(|error| {
                failed(format!(
                    "Couldn't start `{program} webhooks listen`: {error}."
                ))
                .with_next(
                    "Check that the Linq CLI is installed, then run `linq signup` for a new \
                 account or `linq login --token YOUR_API_TOKEN` (replacing YOUR_API_TOKEN) \
                 for an existing one.",
                )
            })?;
        self.mode.set(Some(Mode::Relay));
        Ok(Source::Relay(Box::new(listener)))
    }

    /// Listen on `port` on this machine.
    async fn bind(&self, port: u16) -> std::io::Result<TcpListener> {
        #[cfg(test)]
        if let Some(socket) = self.reserved.take() {
            socket.set_nonblocking(true)?;
            return TcpListener::from_std(socket);
        }
        TcpListener::bind(("127.0.0.1", port)).await
    }

    /// Start a quick tunnel to a receiver on a free port, and subscribe its
    /// URL the first time. After that, `follow` points the subscription at
    /// each new tunnel.
    async fn start_tunnel(&self) -> Result<Source, ToolError> {
        let socket = TcpListener::bind("127.0.0.1:0").await;
        let socket = socket.map_err(|error| failed(format!("can't listen locally: {error}")))?;
        let port = socket
            .local_addr()
            .expect("a bound socket has an address")
            .port();
        let tunnel = Tunnel::start(&self.cloudflared, port).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                failed("cloudflared isn't installed, so there's no quick tunnel".into()).with_next(
                    "Install cloudflared (brew install cloudflared, or see \
                     https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/downloads/), \
                     then retry join.",
                )
            } else {
                failed(format!("couldn't start a quick tunnel: {error}"))
            }
        })?;
        let key = self.subscription.borrow().as_ref().map(|s| s.key.clone());
        let key = match key {
            Some(key) => key,
            None => {
                until_resolved(async || self.subscribe(tunnel.url(), TUNNEL_MARK).await).await?
            }
        };
        Ok(Source::Tunnel(
            Receiver::serve(socket, key),
            Box::new(tunnel),
        ))
    }

    /// Create this session's subscription to `url`, returning its signing
    /// key. Linq accepts several subscriptions to one URL, so one switchboard
    /// left there when a session crashed is deleted first: it would deliver
    /// every event a second time. So is any switchboard left on a quick
    /// tunnel of its own that's gone. Others' subscriptions are left alone.
    async fn subscribe(&self, url: &str, mark: (&str, &str)) -> Result<Arc<[u8]>, ToolError> {
        let client = self.client()?;
        let target = marked(url, mark)?;
        for (id, target_url) in client.webhooks().await? {
            if target_url == target {
                client.delete_webhook(&id).await?;
            } else if is_gone_tunnel(&target_url).await {
                // Cleanup only: a failure here mustn't stop this session.
                let _ = client.delete_webhook(&id).await;
            }
        }
        let created = client.create_webhook(&target).await?;
        let key = webhook::signing_key(&created.secret)
            .ok_or_else(|| failed("Linq's signing secret isn't a valid whsec_ key".into()))?;
        *self.subscription.borrow_mut() = Some(Subscribed {
            id: created.id,
            url: url.to_owned(),
            key: key.clone(),
        });
        Ok(key)
    }

    /// Point the subscription at `source`'s quick tunnel, or else at the
    /// config file's `webhook_url`, if that has changed. A file that can't be
    /// read, or no longer sets one, keeps the current URL and says so once.
    /// One that fails is tried again on the next catch-up. A tunnel's
    /// subscription that Linq no longer has, as when another switchboard took
    /// it for one left behind, is made again on a new tunnel.
    async fn follow(&self, source: &Source) {
        let Some((id, current)) = (self.subscription.borrow().as_ref())
            .map(|subscribed| (subscribed.id.clone(), subscribed.url.clone()))
        else {
            return;
        };
        let url = match (source, self.webhook()) {
            (Source::Tunnel(_, tunnel), _) => tunnel.url().to_owned(),
            (_, Ok(Some(webhook))) => webhook.url,
            (_, problem) => {
                if !self.warned.replace(true) {
                    let why = problem
                        .err()
                        .unwrap_or("it no longer sets webhook_url".into());
                    eprintln!("switchboard: keeping the current Linq webhook: {why}");
                }
                return;
            }
        };
        self.warned.set(false);
        if url == current {
            return;
        }
        let tunnel = matches!(source, Source::Tunnel(..));
        let mark = if tunnel { TUNNEL_MARK } else { MARK };
        let point = async {
            self.client()?
                .point_webhook(&id, &marked(&url, mark)?)
                .await
        };
        match point.await {
            Ok(()) => {
                if let Some(subscribed) = self.subscription.borrow_mut().as_mut() {
                    subscribed.url = url;
                }
            }
            Err(error) if tunnel && error.code == Code::NotFound => {
                self.subscription.take();
                self.restart_at.set(Some(Instant::now()));
            }
            Err(error) => eprintln!(
                "switchboard: couldn't point the Linq webhook at the new URL: {}",
                error.message
            ),
        }
    }

    /// Delete this session's webhook subscription, if it made one, giving up
    /// after `DELETE_TIMEOUT`.
    pub async fn close(&self) {
        let Some(subscribed) = self.subscription.take() else {
            return;
        };
        let delete = async { self.client()?.delete_webhook(&subscribed.id).await };
        if !matches!(
            tokio::time::timeout(DELETE_TIMEOUT, delete).await,
            Ok(Ok(()))
        ) {
            eprintln!("switchboard: couldn't delete the Linq webhook subscription");
        }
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

impl Provider for LinqProvider {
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

    async fn typing(&self, chat_id: &str, on: bool) -> Result<(), ToolError> {
        self.client()?.typing(chat_id, on).await
    }

    /// Returns once the subscription is live. Two calls at once start one
    /// source; a failed start is tried again by the next call.
    async fn listen(&self) -> Result<(), ToolError> {
        let Some(program) = &self.program else {
            return Ok(());
        };
        if self.listener.initialized() {
            return Ok(());
        }
        // Signed out, the listener would start but nothing could be read.
        self.client()?;
        let start = async || self.start(program).await.map(Mutex::new);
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
            // the catch-up due once the listener starts comes first, and
            // catch-ups go on while an ended listener waits to restart.
            let restart_at = self.restart_at.get();
            let received = tokio::select! {
                biased;
                () = tokio::time::sleep_until(self.catch_up_at.get()) => None,
                () = tokio::time::sleep_until(restart_at.unwrap_or_else(Instant::now)),
                    if restart_at.is_some() => None,
                received = listener.next(), if restart_at.is_none() => {
                    if received.is_none() {
                        let at = Instant::now() + self.restart_delay.get();
                        self.restart_at.set(Some(at));
                        continue;
                    }
                    received
                }
            };
            match received {
                Some(Received::Message {
                    chat_id,
                    mut message,
                    files,
                }) => {
                    message.files = self.attachments(&chat_id, &message.id, &files).await;
                    return Inbound::Message { chat_id, message };
                }
                Some(Received::Reaction {
                    chat_id,
                    mut reaction,
                }) => {
                    // Quoted if Linq gives the message; it comes either way.
                    let client = self.client.get().expect("a listener has a Linq client");
                    let text = client.message_text(&chat_id, &reaction.message_id).await;
                    reaction.text = text.unwrap_or_default();
                    return Inbound::Reaction { chat_id, reaction };
                }
                None => {}
            }
            if Instant::now() >= self.catch_up_at.get() {
                self.catch_up_at.set(Instant::now() + CATCH_UP_EVERY);
                self.follow(&listener).await;
                return Inbound::CatchUp;
            }
            let program = self.program.as_deref().expect("a listener has a program");
            match self.start(program).await {
                Ok(restarted) => {
                    *listener = restarted;
                    self.restart_at.set(None);
                    self.restart_delay.set(RESTART_DELAY);
                    self.follow(&listener).await;
                    return Inbound::CatchUp;
                }
                Err(error) => {
                    eprintln!(
                        "switchboard: couldn't restart the Linq listener: {}",
                        error.message
                    );
                    if matches!(self.mode.get(), Some(Mode::Tunnel)) {
                        let longer = self.restart_delay.get() * 2;
                        self.restart_delay.set(longer.min(MAX_RESTART_DELAY));
                    }
                    let at = Instant::now() + self.restart_delay.get();
                    self.restart_at.set(Some(at));
                }
            }
        }
    }
}

/// Run `attempt` until Linq can resolve the host of the URL it sets, trying
/// `RESOLVE_TRIES` times.
async fn until_resolved<T>(
    attempt: impl AsyncFn() -> Result<T, ToolError>,
) -> Result<T, ToolError> {
    for _ in 1..RESOLVE_TRIES {
        match attempt().await {
            Err(error) if error.message == client::UNRESOLVED => {
                tokio::time::sleep(RESOLVE_EVERY).await;
            }
            done => return done,
        }
    }
    attempt().await
}

/// Whether `url` is to a quick tunnel switchboard ran itself that's gone:
/// its host no longer resolves, while trycloudflare.com does, so DNS itself
/// works. A live quick tunnel always resolves, and Linq subscribes a URL
/// only once its host resolves. A `webhook_url` has a mark of its own, so
/// it is never taken.
async fn is_gone_tunnel(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let ours = url
        .query_pairs()
        .any(|(key, value)| (&*key, &*value) == TUNNEL_MARK);
    let host = url.host_str().unwrap_or_default();
    ours && host.ends_with(".trycloudflare.com")
        && !resolves(host).await
        && resolves("trycloudflare.com").await
}

/// Whether `host` resolves.
#[cfg(not(test))]
async fn resolves(host: &str) -> bool {
    tokio::net::lookup_host((host, 443)).await.is_ok()
}

/// In tests, every host resolves but those of tunnels that are gone.
#[cfg(test)]
async fn resolves(host: &str) -> bool {
    !host.starts_with("gone-")
}

/// `url` with switchboard's `mark` added to its query.
fn marked(url: &str, mark: (&str, &str)) -> Result<String, ToolError> {
    let mut url = Url::parse(url).map_err(|e| failed(format!("webhook_url isn't a URL: {e}")))?;
    url.query_pairs_mut().append_pair(mark.0, mark.1);
    Ok(url.into())
}

fn failed(message: String) -> ToolError {
    ToolError::new(Code::OperationFailed, message)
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
    use crate::provider::linq::client::tests::{FakeLinq, client, fake_linq as fake_api};
    use crate::provider::linq::listener::tests::{LISTENING, fake_linq_running};
    use crate::provider::tests::{test_folder, write_script};
    use crate::tools::{Joined, Tools};

    /// A service on the fake API whose fake CLI runs `rest` (`$4` is the
    /// address it forwards to), its listener not started.
    fn idle_service(name: &str, api_url: &str, rest: &str) -> (LinqProvider, PathBuf) {
        let folder = test_folder(name);
        let program = fake_linq_running(&folder, rest);
        let downloads = folder.join("downloads");
        let program = Some(program.to_str().unwrap());
        let client = Lazy::from(client(api_url));
        let service = LinqProvider::with(client, program, downloads, None).unwrap();
        (service, folder)
    }

    /// The webhook URL the fake API has a leftover subscription to.
    const URL: &str = crate::provider::linq::client::tests::WEBHOOK_URL;

    /// A socket on a free local port, and the port. Handed to a service
    /// as its `reserved` socket, it keeps the port the service's config
    /// names from being taken before the service listens on it.
    fn reserved_port() -> (std::net::TcpListener, u16) {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        (socket, port)
    }

    /// A service on the fake API whose `switchboard.toml` sets `webhook_url`
    /// to `url` on a free port, and that port. Not yet listening.
    fn webhook_service(name: &str, api_url: &str, url: &str) -> (LinqProvider, PathBuf, u16) {
        let (socket, port) = reserved_port();
        let (service, folder) = configured_service(name, api_url, &webhook_config(url, port));
        service.reserved.replace(Some(socket));
        (service, folder, port)
    }

    /// A service on the fake API whose `switchboard.toml` holds `config`,
    /// and whose fake CLI notes each start in `runs`. Not yet listening.
    fn configured_service(name: &str, api_url: &str, config: &str) -> (LinqProvider, PathBuf) {
        configured_service_running(name, api_url, config, "sleep 5")
    }

    /// The same, its fake CLI running `rest` once listening.
    fn configured_service_running(
        name: &str,
        api_url: &str,
        config: &str,
        rest: &str,
    ) -> (LinqProvider, PathBuf) {
        let folder = test_folder(name);
        let rest = format!("echo started >> runs\n{LISTENING}\n{rest}");
        let program = fake_linq_running(&folder, &rest);
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, config).unwrap();
        let program = Some(program.to_str().unwrap());
        let client = Lazy::from(client(api_url));
        let downloads = folder.join("downloads");
        let service = LinqProvider::with(client, program, downloads, Some(&path)).unwrap();
        (service, folder)
    }

    fn webhook_config(url: &str, port: u16) -> String {
        format!("[linq]\nwebhook_url = \"{url}\"\nport = {port}\n")
    }

    /// The fake API's webhook subscription calls so far, as "METHOD path".
    fn webhook_calls(api: &FakeLinq) -> Vec<String> {
        let seen = api.seen.lock().unwrap();
        let calls = seen.iter().filter(|s| s.path.starts_with("/v3/webhook"));
        calls.map(|s| format!("{} {}", s.method, s.path)).collect()
    }

    /// The same, listening, with the catch-up due once it starts taken.
    async fn service(name: &str, api_url: &str, rest: &str) -> (LinqProvider, PathBuf) {
        let (service, folder) = idle_service(name, api_url, rest);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);
        (service, folder)
    }

    /// The tools of a session in `folder` over `service`.
    fn tools(service: LinqProvider, folder: &std::path::Path) -> Tools<LinqProvider> {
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
        let sent = json!({"provider": "linq", "chat_id": "chat-123", "text": "hi"});
        assert!(tools.call("send", &sent).await.unwrap().is_ok());
        assert_eq!(runs(), "", "no join, no listener");

        for chat_id in ["chat-123", "chat-456"] {
            let chat = json!({"provider": "linq", "chat_id": chat_id});
            assert!(tools.call("join", &chat).await.unwrap().is_ok());
        }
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
        assert!(tools.joined().saved().is_empty());
    }

    #[tokio::test]
    async fn a_saved_chat_s_listener_that_cant_start_starts_on_the_next_join() {
        let api = fake_api(StatusCode::OK).await;
        let rest = format!(
            "[ -e failed ] || {{ touch failed; exit 1; }}\necho started >> runs\n{LISTENING}\nsleep 5"
        );
        let (service, folder) = idle_service("listen-again", &api.url, &rest);
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
        let tools = Tools::new("linq", service, Config::load(&path).unwrap());
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", tools.service(), tools.joined(), &agent);
        let join = async {
            while !folder.join("failed").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let chat = json!({"provider": "linq", "chat_id": "chat-123"});
            tools.call("join", &chat).await.unwrap().unwrap();
        };

        let ran = tokio::time::timeout(CATCH_UP_EVERY / 2, async {
            tokio::join!(delivery.run(), join);
        });
        assert!(ran.await.is_err(), "delivery runs until stopped");

        let runs = std::fs::read_to_string(folder.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 1, "started by the join");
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
    async fn a_reaction_quotes_its_message_only_if_linq_gives_it_from_its_chat() {
        let api = fake_api(StatusCode::OK).await;
        let reactions = [
            ("chat-123", "msg-gone"),
            ("chat-other", "msg-457"),
            ("chat-123", "msg-photo"),
            ("chat-123", "msg-457"),
        ];
        let mut forward = LISTENING.to_owned();
        for (chat_id, message_id) in reactions {
            let event = json!({"event_type": "reaction.added", "event_id": "event-1", "data": {
                "chat_id": chat_id, "message_id": message_id, "reaction_type": "like",
                "from_handle": {"handle": "+15555550100"}, "reacted_at": "2026-12-04T18:05:00Z",
            }});
            forward += &format!("\ncurl -s --data-binary '{event}' \"$4\"");
        }
        let (service, _) = service("reaction", &api.url, &(forward + "\nsleep 5")).await;

        let mut quoted = Vec::new();
        for _ in reactions {
            let Inbound::Reaction { reaction, .. } = service.receive().await else {
                panic!("expected a reaction");
            };
            quoted.push(reaction.text);
        }
        // Only a first part's text is quoted, not text after a photo.
        assert_eq!(quoted, ["", "", "", "On it"]);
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
        let (service, folder) = service("periodic-catch-up", &api.url, &listen).await;
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, "[linq]\n").unwrap();
        let joined = Joined::new(&path, "linq", "2026-12-04T18:00:00Z");
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", &service, &joined, &agent);
        // Joined after delivery's startup catch-ups: msg-456, already in the
        // chat's history, stands for a message the listener never forwards.
        let join = async {
            tokio::time::sleep(CATCH_UP_EVERY / 5).await;
            joined.join("chat-123", "2026-12-04T18:00:00Z").unwrap();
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
    async fn a_session_with_a_saved_chat_listens_and_catches_up_from_its_start() {
        // msg-456, sent at 18:02:11, is in the chat's history and also comes
        // live; the agent's own msg-457 is in the history too.
        let event = json!({
            "event_type": "message.received",
            "data": {
                "id": "msg-456",
                "chat": {"id": "chat-123"},
                "sender_handle": {"handle": "+15555550100"},
                "parts": [{"type": "text", "value": "hello"}],
                "sent_at": "2026-12-04T18:02:11Z",
            },
        });
        let forward =
            format!("touch listened\n{LISTENING}\ncurl -s --data-binary '{event}' \"$4\"\nsleep 5");
        // Started before msg-456, as if it came while the listener started.
        let api = fake_api(StatusCode::OK).await;
        let (service, folder) = idle_service("saved-chat", &api.url, &forward);
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
        let joined = Joined::new(&path, "linq", "2026-12-04T18:02:00Z");
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", &service, &joined, &agent);

        let ran = tokio::time::timeout(CATCH_UP_EVERY / 2, delivery.run());
        assert!(ran.await.is_err(), "delivery runs until stopped");

        assert!(folder.join("listened").exists());
        let delivered = agent.0.borrow();
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert!(delivered[0].contains("message_id=\"msg-456\""));
        let seen = api.seen.lock().unwrap();
        let history = "/v3/chats/chat-123/messages";
        assert!(seen.iter().any(|r| r.path.starts_with(history)));
    }

    #[tokio::test]
    async fn webhook_url_and_a_free_port_replace_the_relay() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        // Reserved for the first row's service only.
        let (free, free_port) = reserved_port();
        let mut free = Some(free);
        let subscribed = [
            "GET /v3/webhook-subscriptions",
            // switchboard's leftover on the URL, not another integration's,
            // and switchboard's to a quick tunnel that's gone.
            "DELETE /v3/webhook-subscriptions/sub-leftover",
            "DELETE /v3/webhook-subscriptions/sub-gone",
            "POST /v3/webhook-subscriptions",
        ];
        let rows: [(&str, String, &[&str], bool); 3] = [
            (
                "webhook",
                webhook_config(URL, free_port),
                &subscribed,
                false,
            ),
            ("port-taken", webhook_config(URL, taken_port), &[], true),
            ("no-webhook-url", "[linq]\n".into(), &[], true),
        ];
        for (name, config, calls, relay) in rows {
            let api = fake_api(StatusCode::OK).await;
            let (service, folder) = configured_service(name, &api.url, &config);
            service.reserved.replace(free.take());

            service.listen().await.unwrap();

            assert_eq!(webhook_calls(&api), calls, "{name}");
            assert_eq!(folder.join("runs").exists(), relay, "{name}: relay");
            let seen = api.seen.lock().unwrap();
            if let Some(created) = seen.iter().find(|s| s.method == "POST") {
                let marked = format!("{URL}?switchboard=1");
                let events = json!(["message.received", "reaction.added"]);
                let body = json!({"target_url": marked, "subscribed_events": events});
                assert_eq!(created.json(), body);
            }
        }
    }

    #[tokio::test]
    async fn a_host_linq_cant_resolve_yet_says_to_retry_the_join() {
        let api = fake_api(StatusCode::OK).await;
        let url = "https://unresolved.example.com/linq";
        let (service, folder, _) = webhook_service("unresolved", &api.url, url);

        let error = service.listen().await.unwrap_err();

        assert!(
            error.next.as_deref().unwrap().contains("Retry join"),
            "{error:?}"
        );
        assert!(!folder.join("runs").exists(), "no fallback to the relay");
    }

    #[tokio::test]
    async fn a_restart_receives_the_way_the_first_start_did() {
        let api = fake_api(StatusCode::OK).await;
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let config = webhook_config(URL, taken.local_addr().unwrap().port());
        let (service, folder) = configured_service_running("mode", &api.url, &config, "exit 1");
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);

        // The port is free by the time the relay exits and is restarted.
        drop(taken);
        assert_eq!(service.receive().await, Inbound::CatchUp);

        let runs = std::fs::read_to_string(folder.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 2, "the relay again");
        assert_eq!(webhook_calls(&api), Vec::<String>::new());
    }

    #[tokio::test]
    async fn only_a_signed_delivery_wakes_a_joined_session() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder, port) = webhook_service("signed", &api.url, URL);
        let other = std::net::TcpListener::bind(("127.0.0.1", port));
        assert!(other.is_err(), "nothing else can take the port first");
        service.listen().await.unwrap();
        let path = folder.join(config::FILE_NAME);
        let joined = Joined::new(&path, "linq", "2026-12-05T09:00:00Z");
        joined.join("chat-123", "2026-12-05T09:00:00Z").unwrap();
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", &service, &joined, &agent);

        let event = |id: &str| {
            json!({
                "event_type": "message.received",
                "data": {
                    "id": id,
                    "chat": {"id": "chat-123"},
                    "sender_handle": {"handle": "+15555550100"},
                    "parts": [{"type": "text", "value": "hello"}],
                    "sent_at": "2026-12-05T10:00:00Z",
                },
            })
            .to_string()
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = now.unwrap().as_secs();
        use crate::provider::linq::webhook::tests::{key, signed as sign, wrong_key};
        let key = &key();
        let mut unsigned = sign(key, &event("msg-unsigned"), now);
        unsigned.remove("webhook-signature");
        let deliveries = [
            (
                sign(&wrong_key(), &event("msg-forged"), now),
                event("msg-forged"),
                401,
            ),
            (unsigned, event("msg-unsigned"), 401),
            (
                sign(key, &event("msg-stale"), now - 600),
                event("msg-stale"),
                401,
            ),
            (
                sign(key, &event("msg-signed"), now),
                event("msg-signed"),
                200,
            ),
        ];
        let posted = std::cell::Cell::new(false);
        let post = async {
            let http = reqwest::Client::new();
            for (headers, body, status) in deliveries {
                let url = format!("http://127.0.0.1:{port}/any/path?line=1");
                let sent = http.post(url).headers(headers).body(body).send().await;
                assert_eq!(sent.unwrap().status(), status);
            }
            let get = http.get(format!("http://127.0.0.1:{port}/")).send().await;
            assert_eq!(get.unwrap().status(), 405, "POST only");
            posted.set(true);
        };

        let ran = tokio::time::timeout(CATCH_UP_EVERY / 2, async {
            tokio::join!(delivery.run(), post);
        });
        assert!(ran.await.is_err(), "delivery runs until stopped");
        assert!(posted.get(), "every request was answered in time");

        let wakes = agent.0.borrow();
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(
            wakes[0].contains("message_id=\"msg-signed\""),
            "{}",
            wakes[0]
        );
    }

    #[tokio::test]
    async fn a_changed_webhook_url_is_followed_and_a_broken_file_is_not() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder, port) = webhook_service("follow", &api.url, URL);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);
        let path = folder.join(config::FILE_NAME);
        let pointed = |api: &FakeLinq| {
            let seen = api.seen.lock().unwrap();
            let puts = seen.iter().filter(|s| s.method == "PUT");
            puts.map(|s| (s.path.clone(), s.json())).collect::<Vec<_>>()
        };

        std::fs::write(&path, webhook_config("https://new.example.com/linq", port)).unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);
        let target = json!({"target_url": "https://new.example.com/linq?switchboard=1"});
        let put = ("/v3/webhook-subscriptions/sub-new".to_owned(), target);
        assert_eq!(pointed(&api), std::slice::from_ref(&put));

        for broken in ["[linq\n", "[linq]\n"] {
            std::fs::write(&path, broken).unwrap();
            assert_eq!(service.receive().await, Inbound::CatchUp);
        }
        assert_eq!(pointed(&api), [put], "kept");
    }

    #[tokio::test]
    async fn the_subscription_is_deleted_when_the_session_ends() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder, _) = webhook_service("session-end", &api.url, URL);
        service.listen().await.unwrap();
        let tools = std::rc::Rc::new(tools(service, &folder));

        // The agent closes its input at once.
        let ended =
            crate::session::serve_linq(tools, Agent::default(), &b""[..], tokio::io::sink());

        assert_eq!(ended.await, Ok(()));
        let calls = webhook_calls(&api);
        assert_eq!(
            calls.last().unwrap(),
            "DELETE /v3/webhook-subscriptions/sub-new"
        );
    }

    /// What the stand-in cloudflared prints once its tunnel is up, with a
    /// new URL each run.
    const TUNNEL_UP: &str = "echo \"INF |  https://run-$run.trycloudflare.com  |\" >&2\n\
                             echo 'INF Registered tunnel connection connIndex=0' >&2";

    /// A service on the fake API whose `switchboard.toml` asks for a quick
    /// tunnel. Its stand-in cloudflared appends its arguments to `tunnels`,
    /// sets `$run` to the run's number, then runs `rest`. Not yet listening.
    fn tunnel_service(name: &str, api_url: &str, rest: &str) -> (LinqProvider, PathBuf) {
        let config = "[linq]\nlistener = \"tunnel\"\n";
        let (mut service, folder) = configured_service(name, api_url, config);
        let cloudflared = folder.join("cloudflared");
        let body = format!(
            "#!/bin/sh\ncd '{}'\necho \"$@\" >> tunnels\nrun=$(wc -l < tunnels | tr -d ' ')\n{rest}\n",
            folder.display()
        );
        write_script(&cloudflared, &body);
        service.cloudflared = cloudflared.to_str().unwrap().to_owned();
        (service, folder)
    }

    fn tunnel_runs(folder: &Path) -> Vec<String> {
        let runs = std::fs::read_to_string(folder.join("tunnels")).unwrap_or_default();
        runs.lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn a_quick_tunnel_is_subscribed_and_followed_when_it_goes() {
        let deleted = "echo 'ERR Register tunnel error: Unauthorized: Tunnel not found' >&2";
        for (name, gone) in [
            ("tunnel-exits", "exit 0".to_owned()),
            ("tunnel-deleted", format!("{deleted}\nsleep 5")),
        ] {
            let api = fake_api(StatusCode::OK).await;
            let rest = format!("{TUNNEL_UP}\nsleep 0.1\n{gone}");
            let (service, folder) = tunnel_service(name, &api.url, &rest);

            service.listen().await.unwrap();

            let runs = tunnel_runs(&folder);
            assert!(
                runs[0].starts_with("tunnel --no-autoupdate --url http://127.0.0.1:"),
                "{runs:?}"
            );
            let calls = [
                "GET /v3/webhook-subscriptions",
                "DELETE /v3/webhook-subscriptions/sub-gone",
                "POST /v3/webhook-subscriptions",
            ];
            assert_eq!(webhook_calls(&api), calls, "{name}");
            let target = |run| format!("https://run-{run}.trycloudflare.com/?switchboard=tunnel");
            let created = api.seen.lock().unwrap()[2].json();
            assert_eq!(created["target_url"], target(1), "{name}");

            assert_eq!(service.receive().await, Inbound::CatchUp);
            // The tunnel goes, and a new one takes its place.
            assert_eq!(service.receive().await, Inbound::CatchUp);

            assert_eq!(tunnel_runs(&folder).len(), 2, "{name}");
            let seen = api.seen.lock().unwrap();
            let put = seen.iter().find(|s| s.method == "PUT").expect(name);
            assert_eq!(put.path, "/v3/webhook-subscriptions/sub-new");
            assert_eq!(put.json(), json!({"target_url": target(2)}), "{name}");
            assert!(!folder.join("runs").exists(), "{name}: no relay");
        }
    }

    #[tokio::test]
    async fn a_tunnel_s_subscription_linq_no_longer_has_is_made_again() {
        let api = fake_api(StatusCode::OK).await;
        // The first tunnel goes; Linq has no subscription to point at the
        // second.
        let rest = "host=run-$run; [ $run = 2 ] && host=unsubscribed\n\
                    echo \"INF |  https://$host.trycloudflare.com  |\" >&2\n\
                    echo 'INF Registered tunnel connection connIndex=0' >&2\n\
                    sleep 0.1; [ $run = 1 ] && exit 0; sleep 5";
        let (service, folder) = tunnel_service("unsubscribed", &api.url, rest);

        service.listen().await.unwrap();
        for _ in 0..3 {
            assert_eq!(service.receive().await, Inbound::CatchUp);
        }

        assert_eq!(tunnel_runs(&folder).len(), 3);
        let subscribed = [
            "GET /v3/webhook-subscriptions",
            "DELETE /v3/webhook-subscriptions/sub-gone",
            "POST /v3/webhook-subscriptions",
        ];
        let put = ["PUT /v3/webhook-subscriptions/sub-new"];
        assert_eq!(
            webhook_calls(&api),
            [&subscribed[..], &put, &subscribed].concat()
        );
    }

    #[tokio::test]
    async fn the_folder_s_linq_profile_runs_the_listener() {
        let api = fake_api(StatusCode::OK).await;
        let config = "[linq]\nprofile = \"work\"\n";
        let (service, folder) = configured_service("profile", &api.url, config);

        service.listen().await.unwrap();
        let args = std::fs::read_to_string(folder.join("args")).unwrap();
        assert!(args.ends_with(" --profile work\n"), "{args}");
    }

    #[tokio::test]
    async fn concurrent_joins_and_the_startup_restore_start_one_tunnel() {
        let api = fake_api(StatusCode::OK).await;
        let (service, folder) =
            tunnel_service("tunnel-once", &api.url, &format!("{TUNNEL_UP}\nsleep 5"));
        let path = folder.join(config::FILE_NAME);
        let saved = "[linq]\nlistener = \"tunnel\"\njoined = [\"chat-1\"]\n";
        std::fs::write(&path, saved).unwrap();
        let tools = Tools::new("linq", service, Config::load(&path).unwrap());
        let agent = Agent::default();
        let mut delivery = Delivery::new("linq", tools.service(), tools.joined(), &agent);
        let join = async |chat_id: &str| {
            let chat = json!({"provider": "linq", "chat_id": chat_id});
            tools.call("join", &chat).await.unwrap().unwrap();
        };

        let ran = tokio::time::timeout(CATCH_UP_EVERY / 2, async {
            tokio::join!(
                delivery.run(),
                join("chat-2"),
                join("chat-3"),
                join("chat-4")
            );
        });
        assert!(ran.await.is_err(), "delivery runs until stopped");

        assert_eq!(tunnel_runs(&folder).len(), 1);
    }

    #[tokio::test]
    async fn a_join_without_cloudflared_says_to_install_it() {
        let api = fake_api(StatusCode::OK).await;
        let (mut service, folder) = tunnel_service("no-cloudflared", &api.url, "");
        service.cloudflared = folder.join("missing").to_str().unwrap().to_owned();
        let config = Config::load(&folder.join(config::FILE_NAME)).unwrap();
        let tools = Tools::new("linq", service, config);

        let chat = json!({"provider": "linq", "chat_id": "chat-123"});
        let error = tools.call("join", &chat).await.unwrap().unwrap_err();

        assert_eq!(error.code, Code::OperationFailed);
        assert!(error.message.contains("cloudflared"), "{error:?}");
        let next = error.next.unwrap();
        assert!(next.contains("Install cloudflared"), "{next}");
        assert!(tools.joined().saved().is_empty());
        assert!(!folder.join("runs").exists(), "no relay");
    }

    #[tokio::test]
    async fn a_new_tunnels_host_is_subscribed_once_linq_can_resolve_it() {
        let api = fake_api(StatusCode::OK).await;
        let up = TUNNEL_UP.replace("run-$run", "unresolved");
        let (service, _) = tunnel_service("tunnel-unresolved", &api.url, &format!("{up}\nsleep 5"));

        let error = service.listen().await.unwrap_err();

        assert_eq!(error.message, client::UNRESOLVED);
        let seen = api.seen.lock().unwrap();
        let creates = seen.iter().filter(|s| s.method == "POST");
        assert_eq!(creates.count(), RESOLVE_TRIES as usize);
    }

    #[tokio::test]
    async fn quick_tunnel_restarts_that_fail_back_off() {
        let api = fake_api(StatusCode::OK).await;
        // Only the first run brings a tunnel up.
        let rest = format!("[ \"$run\" -gt 1 ] && exit 1\n{TUNNEL_UP}\nexit 0");
        let (service, folder) = tunnel_service("tunnel-backoff", &api.url, &rest);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);

        // Failing restarts until the next catch-up is due.
        assert_eq!(service.receive().await, Inbound::CatchUp);

        // A fixed delay would have restarted about CATCH_UP_EVERY /
        // RESTART_DELAY = 50 times.
        let runs = tunnel_runs(&folder).len();
        assert!((3..=8).contains(&runs), "{runs} runs");
        assert!(service.restart_delay.get() > RESTART_DELAY * 4);
    }

    #[tokio::test]
    async fn catch_ups_go_on_while_a_restart_waits() {
        let api = fake_api(StatusCode::OK).await;
        // It exits after the restart delay is raised below.
        let rest = format!("{TUNNEL_UP}\nsleep 0.2\nexit 0");
        let (service, folder) = tunnel_service("tunnel-waiting", &api.url, &rest);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);
        service.restart_delay.set(CATCH_UP_EVERY * 10);

        for _ in 0..2 {
            let received = tokio::time::timeout(CATCH_UP_EVERY * 2, service.receive());
            assert_eq!(received.await, Ok(Inbound::CatchUp));
        }

        assert_eq!(tunnel_runs(&folder).len(), 1, "the restart isn't due yet");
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
