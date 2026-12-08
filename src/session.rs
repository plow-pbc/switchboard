//! One switchboard session: the MCP server the agent calls and, for an agent
//! tool switchboard can wake, the delivery of the folder's joined chats'
//! messages to it, running side by side until the agent goes away.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::signal::unix::{SignalKind, signal};

use crate::agent::AgentTool;
use crate::agent::codex::Codex;
use crate::agent::plugin::PluginSocket;
use crate::config::{self, Config};
use crate::delivery::Delivery;
use crate::error::{Code, ToolError};
use crate::mcp::{self, Mode};
use crate::provider::board::BoardProvider;
use crate::provider::linq::LinqProvider;
use crate::provider::{Chat, Inbound, Listing, Message, Page, Provider};
use crate::tools::Tools;

/// The chat service a session serves, unless its folder sets up Board.
pub(crate) const PROVIDER: &str = "linq";

/// Vercel Board, which a session serves in place of Linq when the folder's
/// `switchboard.toml` has `[board]`.
const BOARD: &str = "board";

/// The folder, next to the config, holding downloaded attachments.
pub(crate) const STATE: &str = ".switchboard";

/// Take the receiver lock of the folder whose config is at `config`: only
/// the one process holding it receives the folder's messages, until it
/// exits. `None` while another process holds it. A lock that can't be made
/// at all doesn't stop this one receiving.
pub(crate) fn receiver_lock(config: &Path) -> Option<io::Result<File>> {
    let state = config.with_file_name(STATE);
    // Not truncated: the lock file may be a link to some other file.
    let open = || {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        options.open(state.join("receiver.lock"))
    };
    let file = fs::create_dir_all(&state).and_then(|()| open());
    match file.as_ref().map(File::try_lock) {
        Ok(Err(TryLockError::WouldBlock)) => None,
        _ => Some(file),
    }
}

/// `switchboard mcp`: the folder's tools, for any MCP client. No listener,
/// no delivery, no wake: the agent polls with `history`'s `after`, or its
/// client listens for MCP Events. Ends once the client closes stdin, or on
/// SIGINT or SIGTERM.
pub async fn bare(folder: &Path) -> Result<(), String> {
    let path = folder.join(config::FILE_NAME);
    let config = Config::load(&path)?;
    if config.providers().contains(&BOARD) {
        let tools = Rc::new(Tools::new(BOARD, BoardProvider::new(&path, false)?, config));
        return until_signal(serve_tools(tools, Mode::Bare)).await;
    }
    if !config.providers().contains(&PROVIDER) {
        let tools = Rc::new(Tools::new(PROVIDER, NoProvider, config));
        return until_signal(serve_tools(tools, Mode::Bare)).await;
    }
    let service = LinqProvider::connect(folder.join(STATE).join("downloads"), &path)?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config));
    until_signal(serve_tools(tools, Mode::Bare)).await
}

/// `switchboard mcp claude|pi`: the session that started switchboard in
/// `folder`, woken through switchboard's plugin in it, which asks on
/// `socket`.
pub async fn plugin(folder: &Path, socket: PathBuf) -> Result<(), String> {
    let agent = || {
        PluginSocket::listen(socket.clone())
            .map_err(|e| format!("can't listen on {}: {e}", socket.display()))
    };
    serve_folder(folder, agent).await
}

/// `switchboard mcp codex`: the session of the Codex thread that started
/// switchboard in `folder`.
pub async fn codex(folder: &Path) -> Result<(), String> {
    serve_folder(folder, || Ok(Codex::from_env(folder.to_path_buf()))).await
}

/// The session in `folder`, waking the agent tool `agent` makes. A folder
/// whose `switchboard.toml` doesn't set up Linq gets the tools but no
/// listener and no delivery; otherwise the Linq listener starts at once, in
/// the session holding the folder's receiver lock alone, which it keeps
/// until it ends.
/// Ends once the agent tool closes stdin, or on SIGINT or SIGTERM; ending
/// stops the Linq listener and deletes its webhook subscription.
async fn serve_folder<A: AgentTool + 'static>(
    folder: &Path,
    agent: impl FnOnce() -> Result<A, String>,
) -> Result<(), String> {
    let path = folder.join(config::FILE_NAME);
    let config = Config::load(&path)?;
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    let receiver = receiver_lock(&path);
    let receives = receiver.is_some();
    if config.providers().contains(&BOARD) {
        let service = BoardProvider::new(&path, receives)?;
        let agent = agent()?;
        let tools = Rc::new(Tools::new(BOARD, service, config).receiving_elsewhere(!receives));
        return until_signal(run(tools, agent, stdin, stdout)).await;
    }
    if !config.providers().contains(&PROVIDER) {
        let tools = Rc::new(Tools::new(PROVIDER, NoProvider, config));
        return until_signal(serve_tools(tools, Mode::Agent)).await;
    }
    let service = linq(folder, &path, receives)?;
    let agent = agent()?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config).receiving_elsewhere(!receives));
    serve_linq(tools, agent, stdin, stdout).await
}

/// Linq for the folder whose config is at `path`, listening only if it
/// `receives`.
pub(crate) fn linq(folder: &Path, path: &Path, receives: bool) -> Result<LinqProvider, String> {
    let downloads = folder.join(STATE).join("downloads");
    match receives {
        true => LinqProvider::receiving(downloads, path),
        false => LinqProvider::connect(downloads, path),
    }
}

/// `run` over Linq until `input` ends or a signal comes, then delete the
/// session's webhook subscription.
pub(crate) async fn serve_linq<A: AgentTool + 'static>(
    tools: Rc<Tools<LinqProvider>>,
    agent: A,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let ended = until_signal(run(tools.clone(), agent, input, output)).await;
    tools.service().close().await;
    ended
}

/// Answer the agent's requests from `input` on `output`, and deliver joined
/// chats' messages to `agent`, until `input` ends. `agent` sees each tool
/// call too.
pub async fn run<S: Provider + 'static, A: AgentTool + 'static>(
    tools: Rc<Tools<S>>,
    agent: A,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let agent = Rc::new(agent);
    let mut delivery = Delivery::new(tools.provider(), tools.service(), tools.joined(), &*agent);
    let watcher = agent.clone();
    let saw_call = move |method: &str, params: &Value| {
        if method == "tools/call" {
            watcher.saw_call(params);
        }
    };
    tokio::select! {
        served = mcp::serve(input, output, tools.clone(), Mode::Agent, saw_call) => {
            served.map_err(io_failed)
        }
        () = delivery.run() => Ok(()),
    }
}

/// Answer the agent's requests on stdin and stdout with `tools` alone, until
/// stdin ends.
async fn serve_tools<S: Provider + 'static>(tools: Rc<Tools<S>>, mode: Mode) -> Result<(), String> {
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    let served = mcp::serve(stdin, stdout, tools, mode, |_, _| {});
    served.await.map_err(io_failed)
}

/// Run `session` until it ends, or until SIGINT or SIGTERM ends it early.
pub(crate) async fn until_signal(
    session: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let mut interrupt = signal(SignalKind::interrupt()).map_err(io_failed)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(io_failed)?;
    tokio::select! {
        ended = session => ended,
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
    }
}

fn io_failed(error: std::io::Error) -> String {
    format!("can't talk to the agent: {error}")
}

/// The chat service of a folder without one: every action is refused and
/// no message ever arrives.
struct NoProvider;

fn no_service() -> ToolError {
    let message = format!(
        "This folder's {} sets up no chat service.",
        config::FILE_NAME
    );
    ToolError::new(Code::NotSupported, message)
}

impl Provider for NoProvider {
    async fn list_chats(&self, _: Page) -> Result<Listing<Chat>, ToolError> {
        Err(no_service())
    }

    async fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: &[PathBuf],
        _: Option<&str>,
    ) -> Result<String, ToolError> {
        Err(no_service())
    }

    async fn react(&self, _: &str, _: &str, _: &str, _: bool) -> Result<(), ToolError> {
        Err(no_service())
    }

    async fn history(&self, _: &str, _: Page) -> Result<Listing<Message>, ToolError> {
        Err(no_service())
    }

    async fn start_typing(&self, _: &str) -> Result<(), ToolError> {
        Err(no_service())
    }

    async fn receive(&self) -> Inbound {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::config_file;

    #[test]
    fn the_receiver_lock_is_one_holder_s_and_never_empties_a_linked_file() {
        let path = config_file("receiver-lock", "[linq]\n");
        let state = path.with_file_name(STATE);
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        let other = path.with_file_name("other.txt");
        fs::write(&other, "kept").unwrap();
        std::os::unix::fs::symlink(&other, state.join("receiver.lock")).unwrap();

        let held = receiver_lock(&path).unwrap().unwrap();
        assert!(receiver_lock(&path).is_none(), "one holder");
        drop(held);
        assert!(receiver_lock(&path).is_some(), "free once it closes");
        assert_eq!(fs::read_to_string(&other).unwrap(), "kept");
    }
}
