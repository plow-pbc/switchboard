//! The agent-tool plug point: how switchboard puts a message in front of a
//! live agent session, such as Claude Code or Codex.

pub mod acp;
pub mod codex;
pub mod plugin;

use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::Value;
use tokio::net::UnixListener;

/// An agent tool whose live session switchboard wakes.
#[allow(
    async_fn_in_trait,
    reason = "switchboard runs on one thread, so these futures never move between threads"
)]
pub trait AgentTool {
    /// Put a rendered wake into the live session as a new turn, returning
    /// whether the session took it. Until then it waits: the session may be
    /// busy with a turn, or not ready yet. A message counts as delivered only
    /// once this returns `true`, so a message given up on can be offered
    /// again if a later catch-up in the session finds it. A reaction is woken
    /// only from a live event, never by a catch-up. One not delivered when
    /// the session ends is not offered again: a new session counts from its
    /// start (`history` still has it).
    async fn deliver(&self, wake: &str) -> bool;

    /// Learn from the params of a `tools/call` the session made, such as
    /// which session it is. Most agent tools need nothing from them.
    fn saw_call(&self, _params: &Value) {}
}

impl<A: AgentTool> AgentTool for &A {
    async fn deliver(&self, wake: &str) -> bool {
        (**self).deliver(wake).await
    }

    fn saw_call(&self, params: &Value) {
        (**self).saw_call(params);
    }
}

/// Listen on `socket`, in a folder only this user can open (an existing
/// folder is made so). A file left there by an earlier switchboard is
/// replaced.
pub fn listen(socket: &Path) -> io::Result<UnixListener> {
    let folder = socket.parent().expect("a socket path has a folder");
    fs::create_dir_all(folder)?;
    fs::set_permissions(folder, Permissions::from_mode(0o700))?;
    let _ = fs::remove_file(socket);
    UnixListener::bind(socket)
}
