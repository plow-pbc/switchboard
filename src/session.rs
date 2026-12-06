//! One switchboard session: the MCP server the agent calls and, for an agent
//! tool switchboard can wake, the delivery of the session's joined chats'
//! messages to it, running side by side until the agent goes away.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::task::{LocalSet, spawn_local};

use crate::agent::acp::Acp;
use crate::agent::codex::Codex;
use crate::agent::plugin::PluginSocket;
use crate::agent::{self, AgentTool};
use crate::config::{self, Config};
use crate::delivery::Delivery;
use crate::error::{Code, ToolError};
use crate::mcp::{self, Mode};
use crate::provider::board::BoardProvider;
use crate::provider::linq::LinqProvider;
use crate::provider::{Chat, Inbound, Listing, Message, Page, Provider};
use crate::tools::Tools;

/// The chat service a session serves, unless its folder sets up Board.
const PROVIDER: &str = "linq";

/// Vercel Board, which a session serves in place of Linq when the folder's
/// `switchboard.toml` has `[board]`.
const BOARD: &str = "board";

/// The folder, next to the config, holding downloaded attachments.
const STATE: &str = ".switchboard";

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
    let service = LinqProvider::connect(folder.join(STATE).join("downloads"))?;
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
/// listener and no delivery; otherwise the session's first join starts the
/// Linq listener. Ends once the agent tool closes stdin, or on SIGINT or
/// SIGTERM; ending stops the Linq listener and deletes its webhook
/// subscription.
async fn serve_folder<A: AgentTool + 'static>(
    folder: &Path,
    agent: impl FnOnce() -> Result<A, String>,
) -> Result<(), String> {
    let path = folder.join(config::FILE_NAME);
    let config = Config::load(&path)?;
    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    if config.providers().contains(&BOARD) {
        let service = BoardProvider::new(&path, true)?;
        let agent = agent()?;
        let tools = Rc::new(Tools::new(BOARD, service, config));
        return until_signal(run(tools, agent, stdin, stdout)).await;
    }
    if !config.providers().contains(&PROVIDER) {
        let tools = Rc::new(Tools::new(PROVIDER, NoProvider, config));
        return until_signal(serve_tools(tools, Mode::Agent)).await;
    }
    let service = LinqProvider::receiving(folder.join(STATE).join("downloads"), &path)?;
    let agent = agent()?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config));
    serve_linq(tools, agent, stdin, stdout).await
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

/// `switchboard acp [--prompt TEXT] -- COMMAND…`: start the ACP agent
/// `command` in `folder` and run its session until it exits, or until
/// SIGINT or SIGTERM. Ending kills the agent and stops the Linq listener.
pub async fn acp(
    folder: &Path,
    home: &Path,
    command: &[String],
    prompt: Option<&str>,
) -> Result<(), String> {
    let path = folder.join(config::FILE_NAME);
    let config = Config::load(&path)?;
    if !config.providers().contains(&PROVIDER) {
        return Err(format!("can't start: {} has no [linq]", config::FILE_NAME));
    }
    let service = LinqProvider::receiving(folder.join(STATE).join("downloads"), &path)?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config));
    let switchboard =
        std::env::current_exe().map_err(|e| format!("can't find switchboard: {e}"))?;
    let socket = home.join(format!(".switchboard/run/acp-{}.sock", std::process::id()));
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("can't start {}: {e}", command[0]))?;
    let (to_agent, from_agent) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let session = run_acp(
        tools.clone(),
        from_agent,
        to_agent,
        folder,
        &switchboard,
        &socket,
        prompt,
    );
    let ended = until_signal(async {
        tokio::select! {
            ended = session => ended,
            exited = child.wait() => Err(format!("the agent exited: {exited:?}")),
        }
    })
    .await;
    tools.service().close().await;
    let _ = fs::remove_file(&socket);
    ended
}

/// An ACP agent's session in `folder`: serve the tools on `socket` to the
/// agent's relay, open the session, wait for the agent to list the tools,
/// run `prompt` if given (such as one telling it which chat to join), then
/// deliver joined chats' messages one turn at a time. Ends if the agent
/// closes the connection mid-turn.
pub async fn run_acp<S: Provider + 'static>(
    tools: Rc<Tools<S>>,
    from_agent: impl AsyncRead + Unpin + 'static,
    to_agent: impl AsyncWrite + Unpin + 'static,
    folder: &Path,
    switchboard: &Path,
    socket: &Path,
    prompt: Option<&str>,
) -> Result<(), String> {
    let relay =
        agent::listen(socket).map_err(|e| format!("can't listen on {}: {e}", socket.display()))?;
    let listed = Rc::new(Notify::new());
    let serve_relay = async {
        while let Ok((stream, _)) = relay.accept().await {
            let (input, output) = stream.into_split();
            let listed = listed.clone();
            let saw_request = move |method: &str, _: &Value| {
                if method == "tools/list" {
                    listed.notify_one();
                }
            };
            spawn_local(mcp::serve(
                input,
                output,
                tools.clone(),
                Mode::Agent,
                saw_request,
            ));
        }
        "can't accept the agent's relay".to_owned()
    };
    let session = async {
        let agent = Acp::start(from_agent, to_agent, folder, switchboard, socket).await?;
        let listing = tokio::time::timeout(Duration::from_secs(10), listed.notified());
        if listing.await.is_err() {
            return Err(
                "can't use the agent: it didn't list switchboard's tools in 10s".to_owned(),
            );
        }
        if let Some(prompt) = prompt {
            agent.deliver(prompt).await;
        }
        let (service, joined) = (tools.service(), tools.joined());
        let mut delivery = Delivery::new(tools.provider(), service, joined, &agent);
        tokio::select! {
            () = delivery.run() => Ok(()),
            () = agent.closed.notified() => Err("can't reach the agent: it closed its connection".to_owned()),
        }
    };
    // Relay connections are served on tasks of this thread, which end with
    // the session.
    LocalSet::new()
        .run_until(async {
            tokio::select! {
                ended = session => ended,
                error = serve_relay => Err(error),
            }
        })
        .await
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
