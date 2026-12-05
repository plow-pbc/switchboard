//! The Claude Code agent tool. switchboard's plugin in the Claude Code session
//! takes each wake over HTTP on a Unix socket, submits it as a prompt, and
//! acknowledges it once the prompt's turn has started:
//!
//! - `GET /next` waits up to 20 seconds for a wake, then answers
//!   `200 {"id", "text"}`, or `204` when there is none.
//! - `POST /ack` with a wake's id as its body takes that wake off offer: `204`.
//!
//! A wake stays on offer until it is acknowledged, so a plugin that reloads
//! before acknowledging gets the same wake again rather than losing it. A
//! wake no plugin asks for within a minute is withdrawn, so a session
//! running without the plugin doesn't hold up delivery for good.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use serde::Serialize;
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::agent::AgentTool;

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

/// Serves the plugin of one Claude Code session, one wake at a time.
pub struct ClaudeCode {
    offer: Offer,
    socket: PathBuf,
    server: JoinHandle<()>,
}

/// Where switchboard and the plugin of the Claude Code process `claude_pid`
/// meet: `~/.switchboard/run/claude-<pid>.sock`. The plugin builds the same
/// path from its session's `CLAUDE_PID`.
pub fn socket_path(home: &Path, claude_pid: u32) -> PathBuf {
    home.join(".switchboard")
        .join("run")
        .join(format!("claude-{claude_pid}.sock"))
}

impl ClaudeCode {
    /// Serve on `socket`, in a folder only this user can open (an existing
    /// folder is made so). A file left there by an earlier switchboard is
    /// replaced.
    pub fn listen(socket: PathBuf) -> io::Result<ClaudeCode> {
        let folder = socket.parent().expect("a socket path has a folder");
        fs::create_dir_all(folder)?;
        fs::set_permissions(folder, Permissions::from_mode(0o700))?;
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;

        let offer: Offer = watch::channel(None).0;
        let app = Router::new()
            .route("/next", get(next))
            .route("/ack", post(ack))
            .with_state(offer.clone());
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(ClaudeCode {
            offer,
            socket,
            server,
        })
    }
}

impl AgentTool for ClaudeCode {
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
                "switchboard: no Claude Code plugin took a wake within {}s; is switchboard's plugin enabled in this folder?",
                UNTAKEN.as_secs()
            );
            return false;
        }
        let _ = offered.wait_for(Option::is_none).await;
        true
    }
}

impl Drop for ClaudeCode {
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

    fn claude(name: &str) -> ClaudeCode {
        let folder = format!("sb-{}-{name}", std::process::id());
        ClaudeCode::listen(std::env::temp_dir().join(folder).join("claude.sock")).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_no_plugin_takes_is_withdrawn() {
        let claude = claude("untaken");
        assert!(!claude.deliver("wake").await);
        assert!(claude.offer.borrow().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_taken_wake_waits_for_its_ack_past_the_limit() {
        // The session is busy with a long turn before it starts the wake's.
        let claude = claude("taken");
        let session = async {
            next(State(claude.offer.clone())).await;
            let id = claude.offer.borrow().as_ref().unwrap().id.clone();
            tokio::time::sleep(UNTAKEN * 10).await;
            ack(State(claude.offer.clone()), id).await;
        };
        let (delivered, ()) = tokio::join!(claude.deliver("wake"), session);
        assert!(delivered);
    }
}
