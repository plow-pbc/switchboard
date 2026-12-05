//! An agent tool woken through switchboard's plugin in its session: the
//! Claude Code plugin or the Pi extension. The plugin takes each wake over
//! HTTP on a Unix socket, hands it to its session, and acknowledges it once
//! the session has taken it:
//!
//! - `GET /next` waits up to 20 seconds for a wake, then answers
//!   `200 {"id", "text"}`, or `204` when there is none.
//! - `POST /ack` with a wake's id as its body takes that wake off offer: `204`.
//!
//! A wake stays on offer until it is acknowledged, so a plugin that reloads
//! before acknowledging gets the same wake again rather than losing it. A
//! wake no plugin asks for within a minute is withdrawn, so a session
//! running without the plugin doesn't hold up delivery for good.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::agent::{self, AgentTool};

/// How long one `GET /next` waits for a wake.
const POLL: Duration = Duration::from_secs(20);
/// How long a wake waits for a plugin to take it. A running plugin is
/// always asking, so it takes a wake within seconds.
const UNTAKEN: Duration = Duration::from_secs(60);

/// The wake on offer to the plugin, if any. Each change wakes the waiting
/// `GET /next` requests and `deliver`.
type Offer = watch::Sender<Option<Wake>>;

#[derive(Clone, Serialize)]
struct Wake {
    id: String,
    text: String,
    /// Whether a `GET /next` has handed it to the plugin.
    #[serde(skip)]
    taken: bool,
}

/// Serves the plugin of one agent session, one wake at a time.
pub struct PluginSocket {
    offer: Offer,
    socket: PathBuf,
    server: JoinHandle<()>,
}

/// Where switchboard and the plugin in the process `pid` of the agent tool
/// `agent` meet: `~/.switchboard/run/<agent>-<pid>.sock`. The plugin builds
/// the same path from its session's process id.
pub fn socket_path(home: &Path, agent: &str, pid: u32) -> PathBuf {
    home.join(".switchboard")
        .join("run")
        .join(format!("{agent}-{pid}.sock"))
}

impl PluginSocket {
    /// Serve on `socket` (see `agent::listen`).
    pub fn listen(socket: PathBuf) -> io::Result<PluginSocket> {
        let listener = agent::listen(&socket)?;

        let offer: Offer = watch::channel(None).0;
        let app = Router::new()
            .route("/next", get(next))
            .route("/ack", post(ack))
            .with_state(offer.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(PluginSocket {
            offer,
            socket,
            server,
        })
    }
}

impl AgentTool for PluginSocket {
    /// Offer the wake and wait for the plugin to acknowledge it, or withdraw
    /// it if no plugin takes it in time. Once taken it may wait long for its
    /// ack: the session may be busy with a turn. The caller delivers one wake
    /// at a time.
    async fn deliver(&self, wake: &str) -> bool {
        let id = uuid::Uuid::new_v4().to_string();
        let text = wake.to_owned();
        let taken = false;
        self.offer.send_replace(Some(Wake { id, text, taken }));
        let mut offered = self.offer.subscribe();
        let take = offered.wait_for(|offered| offered.as_ref().is_none_or(|wake| wake.taken));
        if tokio::time::timeout(UNTAKEN, take).await.is_err() {
            self.offer.send_replace(None);
            eprintln!(
                "switchboard: no plugin picked up a message within {}s; is switchboard installed for this agent here?",
                UNTAKEN.as_secs()
            );
            return false;
        }
        let _ = offered.wait_for(Option::is_none).await;
        true
    }
}

impl Drop for PluginSocket {
    fn drop(&mut self) {
        self.server.abort();
        let _ = fs::remove_file(&self.socket);
    }
}

async fn next(State(offer): State<Offer>) -> Response {
    let mut offered = offer.subscribe();
    let wake = match tokio::time::timeout(POLL, offered.wait_for(Option::is_some)).await {
        Ok(Ok(offered)) => offered.clone().expect("waited for a wake"),
        _ => return StatusCode::NO_CONTENT.into_response(),
    };
    // Taken: from now on the wake waits for its ack however long that is.
    offer.send_if_modified(|offered| match offered {
        Some(offered) if offered.id == wake.id && !offered.taken => {
            offered.taken = true;
            true
        }
        _ => false,
    });
    Json(wake).into_response()
}

/// An id that isn't the offered wake's (a late or repeated ack) changes
/// nothing.
async fn ack(State(offer): State<Offer>, id: String) -> StatusCode {
    offer.send_if_modified(|offered| {
        let matches = offered.as_ref().is_some_and(|wake| wake.id == id);
        if matches {
            *offered = None;
        }
        matches
    });
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(name: &str) -> PluginSocket {
        let folder = format!("sb-{}-{name}", std::process::id());
        PluginSocket::listen(std::env::temp_dir().join(folder).join("agent.sock")).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_no_plugin_takes_is_withdrawn() {
        let agent = agent("untaken");
        assert!(!agent.deliver("wake").await);
        assert!(agent.offer.borrow().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_wake_waits_for_its_ack_past_the_limit() {
        // The session is busy with a long turn before it starts the wake's.
        let agent = agent("taken");
        let session = async {
            next(State(agent.offer.clone())).await;
            let id = agent.offer.borrow().as_ref().unwrap().id.clone();
            tokio::time::sleep(UNTAKEN * 10).await;
            ack(State(agent.offer.clone()), id).await;
        };
        let (delivered, ()) = tokio::join!(agent.deliver("wake"), session);
        assert!(delivered);
    }
}
