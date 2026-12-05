//! One switchboard session: the MCP server the agent calls, and the delivery
//! of joined chats' messages to the agent, running side by side until the
//! agent goes away.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::signal::unix::{SignalKind, signal};

use crate::agent::AgentTool;
use crate::chat::{Chat, ChatService, Inbound, Listing, Message, Page};
use crate::claude::{self, ClaudeCode};
use crate::codex::Codex;
use crate::config::{self, Config};
use crate::delivery::Delivery;
use crate::error::{Code, ToolError};
use crate::linq::LinqService;
use crate::mcp;
use crate::tools::Tools;

/// The only chat service so far.
const PROVIDER: &str = "linq";

/// `switchboard mcp claude`: the session of the Claude Code process
/// `claude_pid`, which started switchboard in `folder`.
pub async fn claude(folder: &Path, home: &Path, claude_pid: u32) -> Result<(), String> {
    let socket = claude::socket_path(home, claude_pid);
    let agent = || {
        ClaudeCode::listen(socket.clone())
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
/// listener and no delivery. Ends once the agent tool closes stdin, or on
/// SIGINT or SIGTERM; ending stops the Linq listener, which deletes its
/// webhook subscription.
async fn serve_folder<A: AgentTool + 'static>(
    folder: &Path,
    agent: impl FnOnce() -> Result<A, String>,
) -> Result<(), String> {
    let config = Config::load(&folder.join(config::FILE_NAME))?;
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    if !config.providers().contains(&PROVIDER) {
        let tools = Rc::new(Tools::new(PROVIDER, NoService, config));
        let served = mcp::serve(stdin, stdout, tools, |_| {});
        return until_signal(async { served.await.map_err(io_failed) }).await;
    }
    // Delivery's record and downloaded attachments live next to the config.
    let state = folder.join(".switchboard");
    let service = LinqService::start(state.join("downloads")).await?;
    let agent = agent()?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config));
    let record = state.join("delivered.json");
    until_signal(run(tools, agent, &record, stdin, stdout)).await
}

/// Answer the agent's requests from `input` on `output`, and deliver joined
/// chats' messages to `agent`, until `input` ends. Delivery keeps its record
/// at `record`. `agent` sees each tool call too.
pub async fn run<S: ChatService + 'static, A: AgentTool + 'static>(
    tools: Rc<Tools<S>>,
    agent: A,
    record: &Path,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let agent = Rc::new(agent);
    let mut delivery = Delivery::load(
        tools.provider(),
        tools.service(),
        tools.config(),
        tools.unread(),
        &*agent,
        record,
    )?;
    let watcher = agent.clone();
    let saw_call = move |params: &Value| watcher.saw_call(params);
    tokio::select! {
        served = mcp::serve(input, output, tools.clone(), saw_call) => served.map_err(io_failed),
        () = delivery.run() => Ok(()),
    }
}

/// Run `session` until it ends, or until SIGINT or SIGTERM ends it early.
async fn until_signal(session: impl Future<Output = Result<(), String>>) -> Result<(), String> {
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
struct NoService;

fn no_service() -> ToolError {
    let message = format!(
        "This folder's {} sets up no chat service.",
        config::FILE_NAME
    );
    ToolError::new(Code::NotSupported, message)
}

impl ChatService for NoService {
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
