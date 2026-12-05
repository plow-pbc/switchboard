//! The Claude Code agent tool. switchboard's plugin in the Claude Code session
//! takes each wake over HTTP on a Unix socket, submits it as a prompt, and
//! acknowledges it once the prompt's turn has started:
//!
//! - `GET /next` waits up to 20 seconds for a wake, then answers
//!   `200 {"id", "text"}`, or `204` when there is none.
//! - `POST /ack` with a wake's id as its body takes that wake off offer: `204`.
//!
//! A wake stays on offer until it is acknowledged, so a plugin that reloads
//! before acknowledging gets the same wake again rather than losing it.

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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

/// The wake on offer to the plugin, if any. Each change wakes the waiting
/// `GET /next` requests and `deliver`.
type Offer = Arc<watch::Sender<Option<Wake>>>;

#[derive(Clone, Serialize)]
struct Wake {
    id: String,
    text: String,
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

        let offer: Offer = Arc::new(watch::channel(None).0);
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
    /// Offer the wake and wait for the plugin to acknowledge it. The caller
    /// delivers one wake at a time.
    async fn deliver(&self, wake: &str) {
        let id = uuid::Uuid::new_v4().to_string();
        let text = wake.to_owned();
        self.offer.send_replace(Some(Wake { id, text }));
        let mut offered = self.offer.subscribe();
        let _ = offered.wait_for(Option::is_none).await;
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
    match tokio::time::timeout(POLL, offered.wait_for(Option::is_some)).await {
        Ok(Ok(wake)) => Json(wake.clone()).into_response(),
        _ => StatusCode::NO_CONTENT.into_response(),
    }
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
