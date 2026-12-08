//! The ACP agent tool: switchboard starts an agent that speaks the Agent
//! Client Protocol (JSON-RPC, one message per line, on its stdin and
//! stdout), opens one session, and sends each wake as a prompt.
//!
//! The agent gets switchboard's tools from `switchboard acp-relay`, which
//! only copies its stdio to the `switchboard acp` process's socket, so a
//! chat the agent joins wakes it.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::task::{LocalSet, spawn_local};

use crate::agent::{self, AgentTool};
use crate::config::{self, Config};
use crate::delivery::Delivery;
use crate::mcp::{self, Mode};
use crate::provider::Provider;
use crate::session::{self, PROVIDER, until_signal};
use crate::tools::Tools;

const PROTOCOL_VERSION: u64 = 1;
/// ACP's error code for an agent whose user must sign in first.
const AUTH_REQUIRED: i64 = -32000;

/// `switchboard acp-relay SOCKET`: copy stdin to `socket` and `socket` to
/// stdout, until either ends.
pub async fn relay(socket: &Path) -> io::Result<()> {
    let (mut from_socket, mut to_socket) = UnixStream::connect(socket).await?.into_split();
    let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
    tokio::select! {
        copied = tokio::io::copy(&mut stdin, &mut to_socket) => copied?,
        copied = tokio::io::copy(&mut from_socket, &mut stdout) => copied?,
    };
    Ok(())
}

/// One ACP session of a running agent, prompted one turn at a time.
pub struct Acp {
    connection: Mutex<Connection>,
    session_id: String,
    /// Notified when a prompt finds the connection closed.
    pub closed: Notify,
}

struct Connection {
    from_agent: Lines<BufReader<Box<dyn AsyncRead + Unpin>>>,
    to_agent: Box<dyn AsyncWrite + Unpin>,
    last_id: u64,
}

impl Acp {
    /// Do the handshake and open a session in `cwd` whose one MCP server is
    /// `switchboard acp-relay SOCKET`.
    pub async fn start(
        from_agent: impl AsyncRead + Unpin + 'static,
        to_agent: impl AsyncWrite + Unpin + 'static,
        cwd: &Path,
        switchboard: &Path,
        socket: &Path,
    ) -> Result<Acp, String> {
        let from_agent: Box<dyn AsyncRead + Unpin> = Box::new(from_agent);
        let mut connection = Connection {
            from_agent: BufReader::new(from_agent).lines(),
            to_agent: Box::new(to_agent),
            last_id: 0,
        };
        // No client capabilities: the agent reads files and runs commands
        // itself.
        let client = json!({"name": "switchboard", "version": env!("CARGO_PKG_VERSION")});
        let initialize = json!({"protocolVersion": PROTOCOL_VERSION, "clientCapabilities": {}, "clientInfo": client});
        let agent = connection.setup("initialize", initialize).await?;
        if agent["protocolVersion"] != PROTOCOL_VERSION {
            let version = &agent["protocolVersion"];
            return Err(format!(
                "can't use ACP version {version}: switchboard speaks {PROTOCOL_VERSION}"
            ));
        }
        let relay = json!({"name": "switchboard", "command": switchboard, "args": ["acp-relay", socket], "env": []});
        let new_session = json!({"cwd": cwd, "mcpServers": [relay]});
        let session = connection.setup("session/new", new_session).await?;
        Ok(Acp {
            connection: Mutex::new(connection),
            session_id: session["sessionId"].as_str().unwrap_or_default().to_owned(),
            closed: Notify::new(),
        })
    }
}

impl AgentTool for Acp {
    /// Prompt with `text` and wait for the turn to end. A turn that ends in
    /// an error took the prompt all the same; only a closed connection
    /// didn't (`false`), which also notifies `closed`.
    async fn deliver(&self, text: &str) -> bool {
        let prompt =
            json!({"sessionId": self.session_id, "prompt": [{"type": "text", "text": text}]});
        let mut connection = self.connection.lock().await;
        let reply = match connection.request("session/prompt", prompt).await {
            Ok(reply) => reply,
            Err(e) => {
                eprintln!("switchboard: can't finish the agent's turn: {e}");
                self.closed.notify_one();
                return false;
            }
        };
        let stop = &reply["result"]["stopReason"];
        if let Some(error) = reply.get("error") {
            eprintln!("switchboard: the agent's turn failed: {}", error["message"]);
        } else if stop != "end_turn" {
            eprintln!("switchboard: the agent's turn ended: {stop}");
        }
        true
    }
}

impl Connection {
    /// Send a request and return the agent's reply, `result` or `error`.
    /// Meanwhile the agent's requests are answered and its notifications,
    /// such as `session/update`, skipped.
    async fn request(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = self.from_agent.next_line().await?;
            let line = line.ok_or(io::ErrorKind::UnexpectedEof)?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match (message["method"].as_str(), message.get("id")) {
                (Some(method), Some(their_id)) => {
                    self.send(answer(their_id, method, &message["params"]))
                        .await?;
                }
                (None, Some(_)) if message["id"] == id => return Ok(message),
                _ => {}
            }
        }
    }

    /// A handshake request's result, or why it failed.
    async fn setup(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let reply = self.request(method, params).await;
        let reply = reply.map_err(|e| format!("can't talk to the agent: {e}"))?;
        match reply.get("error") {
            None => Ok(reply["result"].clone()),
            Some(error) if error["code"] == AUTH_REQUIRED => {
                Err("can't open a session: sign in with the agent's own command first".to_owned())
            }
            Some(error) => Err(format!("can't {method}: {}", error["message"])),
        }
    }

    async fn send(&mut self, message: Value) -> io::Result<()> {
        self.to_agent
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        self.to_agent.flush().await
    }
}

/// switchboard's reply to the agent's request `id`. Permission is declined:
/// the agent's own settings decide what it may do. Anything else (file
/// system, terminal) is unknown.
fn answer(id: &Value, method: &str, params: &Value) -> Value {
    if method != "session/request_permission" {
        let error = json!({"code": -32601, "message": format!("Unknown method {method}.")});
        return json!({"jsonrpc": "2.0", "id": id, "error": error});
    }
    let mut options = params["options"].as_array().into_iter().flatten();
    let outcome = match options.find(|option| option["kind"] == "reject_once") {
        Some(reject) => json!({"outcome": "selected", "optionId": reject["optionId"]}),
        None => json!({"outcome": "cancelled"}),
    };
    eprintln!(
        "switchboard: declined the agent's request for permission ({}); allow what it needs in the agent's own settings",
        params["toolCall"]["title"]
    );
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})
}

/// `switchboard acp [--prompt TEXT] -- COMMAND…`: start the ACP agent
/// `command` in `folder` and run its session until it exits, or until
/// SIGINT or SIGTERM. Ending kills the agent and stops the Linq listener.
pub async fn session(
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
    let receiver = session::receiver_lock(&path);
    let receives = receiver.is_some();
    let service = session::linq(folder, &path, receives)?;
    let tools = Rc::new(Tools::new(PROVIDER, service, config).receiving_elsewhere(!receives));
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
    let session = run(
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
pub async fn run<S: Provider + 'static>(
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
