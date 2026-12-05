//! The agent-tool plug point: how switchboard puts a message in front of a
//! live agent session, such as Claude Code or Codex.

use serde_json::Value;

/// An agent tool whose live session switchboard wakes.
#[allow(
    async_fn_in_trait,
    reason = "switchboard runs on one thread, so these futures never move between threads"
)]
pub trait AgentTool {
    /// Put a rendered wake into the live session as a new turn, returning
    /// once the session has taken it. Until then it waits: the session may be
    /// busy with a turn, or not ready yet. A message counts as delivered only
    /// after this returns, so a crash before then repeats the message rather
    /// than losing it.
    async fn deliver(&self, wake: &str);

    /// Learn from the params of a `tools/call` the session made, such as
    /// which session it is. Most agent tools need nothing from them.
    fn saw_call(&self, _params: &Value) {}
}

impl<A: AgentTool> AgentTool for &A {
    async fn deliver(&self, wake: &str) {
        (**self).deliver(wake).await;
    }

    fn saw_call(&self, params: &Value) {
        (**self).saw_call(params);
    }
}
