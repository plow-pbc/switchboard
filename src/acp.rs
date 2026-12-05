//! The ACP agent tool: switchboard starts an agent that speaks the Agent
//! Client Protocol (JSON-RPC, one message per line, on its stdin and
//! stdout), opens one session, and sends each wake as a prompt.
//!
//! The agent gets switchboard's tools from `switchboard acp-relay`, which
//! only copies its stdio to the `switchboard acp` process's socket, so a
//! chat the agent joins wakes it.

use std::io;
use std::path::Path;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, Notify};

use crate::agent::AgentTool;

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
