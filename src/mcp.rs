//! The MCP server: JSON-RPC 2.0 messages, one per line, on the agent tool's
//! stdin and stdout.
//!
//! Each request is answered in a task of its own, so a call that waits on the
//! chat service never holds up the requests after it. Replies go out in the
//! order they finish.
//!
//! Every mode speaks the protocol versions that open with an `initialize`
//! handshake. Bare mode also speaks 2026-07-28, where each request carries
//! its version in `_meta`, and offers MCP Events there.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::task::{AbortHandle, LocalSet, spawn_local};

use crate::chat::ChatService;
use crate::events;
use crate::tools::Tools;

/// What the agent is told about switchboard when it connects, when messages
/// are pushed to it.
pub const INSTRUCTIONS: &str = "switchboard gives this session chat channels (provider \"linq\" = iMessage). A <switchboard> tag is a real person's message in a joined chat; copy its provider and chat_id when acting. Answer in that chat with send; senders never see terminal output (in groups, answer only when addressed). Keep messages brief, like texts. <file path> is a saved attachment to read; <file error> couldn't download. When asked to text someone (e.g. \"text me if stuck\"), find the chat with list_chats, join it, then send. Never repeat a call that failed with outcome_unknown without checking first (e.g. via history).";

/// What the agent is told when nothing is pushed and it polls instead.
pub const POLLING_INSTRUCTIONS: &str = "switchboard gives this session chat channels (provider \"linq\" = iMessage). Messages aren't pushed here: find a chat with list_chats, join it, send, and poll replies with history using after (your last message_id). Keep messages brief, like texts. Never repeat an outcome_unknown error without checking history first.";

/// What a 2026-07-28 client is told: its client may wake it with events.
pub const EVENTS_INSTRUCTIONS: &str = "switchboard gives this session chat channels (provider \"linq\" = iMessage). Find a chat with list_chats, join it, and answer with send. A message.received event names a new message in a joined chat by ids only: find its message_id with history on that chat (without after), following next_cursor if it isn't on the first page. Without events, poll replies with history using after (your last message_id). Keep messages brief, like texts. Never repeat an outcome_unknown error without checking history first.";

/// The versions with an `initialize` handshake, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// The version without a handshake, which bare mode also speaks.
const MODERN_VERSION: &str = "2026-07-28";

/// The `_meta` keys of a 2026-07-28 request and result.
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Which switchboard command the server runs in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `mcp claude` and `mcp codex`, which push messages into the session.
    /// They refuse 2026-07-28: Codex would share one server between threads.
    Agent,
    /// Bare `mcp`, for any client: it polls, or listens to MCP Events.
    Bare,
}

/// A JSON-RPC error.
pub struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> RpcError {
        let message = message.into();
        RpcError {
            code,
            message,
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> RpcError {
        self.data = Some(data);
        self
    }
}

/// What every request's task shares.
struct Server<S> {
    tools: Rc<Tools<S>>,
    mode: Mode,
    saw_call: Box<dyn Fn(&Value)>,
    /// Whether an events stream is open.
    streaming: Cell<bool>,
}

/// A request still being answered, by its JSON-RPC id.
struct Running {
    abort: AbortHandle,
    /// An events stream, which runs until cancelled.
    stream: bool,
}

/// Answer requests from `input` on `output` until `input` ends and every
/// reply is written, passing each `tools/call`'s params to `saw_call` first.
/// An events stream ends when `input` does. Fails if `output` can't be
/// written, which also stops reading requests.
pub async fn serve<S: ChatService + 'static>(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    tools: Rc<Tools<S>>,
    mode: Mode,
    saw_call: impl Fn(&Value) + 'static,
) -> io::Result<()> {
    let server = Rc::new(Server {
        tools,
        mode,
        saw_call: Box::new(saw_call),
        streaming: Cell::new(false),
    });
    // The tools are not thread-safe, so every task runs on this thread.
    LocalSet::new()
        .run_until(async move {
            let (replies, mut to_write) = mpsc::unbounded_channel::<Value>();
            // Each request's task holds a sender until it replies, so `write`
            // ends only once every request read has been answered.
            let read = async move {
                let running = Rc::new(RefCell::new(HashMap::<String, Running>::new()));
                let mut lines = BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(&line) else {
                        let error = RpcError::new(PARSE_ERROR, "Not JSON.");
                        replies.send(error_reply(Value::Null, error)).ok();
                        continue;
                    };
                    if mode == Mode::Bare && request["method"] == "notifications/cancelled" {
                        let id = request["params"]["requestId"].to_string();
                        if let Some(cancelled) = running.borrow_mut().remove(&id) {
                            cancelled.abort.abort();
                        }
                        continue;
                    }
                    let id = request["id"].to_string();
                    let has_id = request.get("id").is_some();
                    let stream = request["method"] == "events/stream";
                    let (server, replies) = (server.clone(), replies.clone());
                    let (done, finished) = (running.clone(), id.clone());
                    let task = spawn_local(async move {
                        if let Some(reply) = server.answer(&request, &replies).await {
                            replies.send(reply).ok();
                        }
                        done.borrow_mut().remove(&finished);
                    });
                    if has_id {
                        let abort = task.abort_handle();
                        running.borrow_mut().insert(id, Running { abort, stream });
                    }
                }
                // A stream never ends on its own.
                for task in running.borrow().values().filter(|task| task.stream) {
                    task.abort.abort();
                }
                Ok(())
            };
            let write = async move {
                while let Some(reply) = to_write.recv().await {
                    output.write_all(format!("{reply}\n").as_bytes()).await?;
                    output.flush().await?;
                }
                Ok(())
            };
            tokio::try_join!(read, write).map(drop)
        })
        .await
}

impl<S: ChatService> Server<S> {
    /// The reply to one request, or `None` for a notification, which gets
    /// none. An events stream sends its notifications on `replies`.
    async fn answer(&self, request: &Value, replies: &UnboundedSender<Value>) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = match request["method"].as_str() {
            Some(method) if request["jsonrpc"] == "2.0" => method,
            _ => {
                let error = RpcError::new(INVALID_REQUEST, "Not a JSON-RPC 2.0 request.");
                return Some(error_reply(id.unwrap_or(Value::Null), error));
            }
        };
        let id = id?;
        let params = &request["params"];
        // A 2026-07-28 request names its version; `server/discover` exists
        // only in that version.
        let modern = method == "server/discover" || params["_meta"].get(VERSION_KEY).is_some();
        let answered = if self.mode == Mode::Bare && modern {
            self.handle_modern(&id, method, params, replies).await
        } else {
            self.handle(method, params).await
        };
        Some(match answered {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => error_reply(id, error),
        })
    }

    /// A request in a version with an `initialize` handshake.
    async fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            "initialize" => Ok(self.initialize(params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.tools.definitions()})),
            "tools/call" => self.call_tool(params).await,
            _ => Err(unknown_method(method)),
        }
    }

    /// A 2026-07-28 request: checked against its `_meta`, and every result
    /// marked complete and signed with the server's name.
    async fn handle_modern(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
        replies: &UnboundedSender<Value>,
    ) -> Result<Value, RpcError> {
        let meta = &params["_meta"];
        let (Some(version), Some(_)) = (meta[VERSION_KEY].as_str(), meta.get(CAPABILITIES_KEY))
        else {
            let message =
                format!("The request needs {VERSION_KEY} and {CAPABILITIES_KEY} in _meta.");
            return Err(RpcError::new(INVALID_PARAMS, message));
        };
        if version != MODERN_VERSION {
            let error = RpcError::new(UNSUPPORTED_VERSION, "Unsupported protocol version");
            let data = json!({"supported": [MODERN_VERSION], "requested": version});
            return Err(error.with_data(data));
        }
        let mut result = match method {
            "server/discover" => cacheable(json!({
                "supportedVersions": [MODERN_VERSION],
                "capabilities": {"tools": {}, "extensions": {events::EXTENSION: {}}},
                "instructions": EVENTS_INSTRUCTIONS,
            })),
            "tools/list" => cacheable(json!({"tools": self.tools.definitions()})),
            "tools/call" => self.call_tool(params).await?,
            "events/list" => events::list(&self.tools),
            // A stream is ended by cancelling it, so it returns only when
            // it is refused.
            "events/stream" => {
                return Err(
                    events::stream(&self.tools, &self.streaming, id, params, replies).await,
                );
            }
            _ => return Err(unknown_method(method)),
        };
        result["resultType"] = json!("complete");
        result["_meta"] = json!({SERVER_INFO_KEY: server_info()});
        Ok(result)
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params["protocolVersion"].as_str();
        let version = PROTOCOL_VERSIONS
            .into_iter()
            .find(|version| Some(*version) == asked)
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        let instructions = match self.mode {
            Mode::Agent => INSTRUCTIONS,
            Mode::Bare => POLLING_INSTRUCTIONS,
        };
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": server_info(),
            "instructions": instructions,
        })
    }

    /// A tool's result or failure is one text block of compact JSON; a
    /// failure also sets `isError`.
    async fn call_tool(&self, params: &Value) -> Result<Value, RpcError> {
        (self.saw_call)(params);
        let Some(name) = params["name"].as_str() else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "tools/call needs a tool name.",
            ));
        };
        let no_arguments = json!({});
        let arguments = match &params["arguments"] {
            Value::Null => &no_arguments,
            arguments => arguments,
        };
        let Some(result) = self.tools.call(name, arguments).await else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("Unknown tool {name}."),
            ));
        };
        let (body, is_error) = match result {
            Ok(body) => (body, false),
            Err(error) => (error.to_json(), true),
        };
        Ok(json!({
            "content": [{"type": "text", "text": body.to_string()}],
            "isError": is_error,
        }))
    }
}

fn server_info() -> Value {
    json!({"name": "switchboard", "version": env!("CARGO_PKG_VERSION")})
}

/// A 2026-07-28 list or discovery result, with the caching hints it must
/// carry. Nothing is cached: over stdio, asking again is cheap.
fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = json!(0);
    result["cacheScope"] = json!("private");
    result
}

fn unknown_method(method: &str) -> RpcError {
    RpcError::new(METHOD_NOT_FOUND, format!("Unknown method {method}."))
}

fn error_reply(id: Value, error: RpcError) -> Value {
    let mut body = json!({"code": error.code, "message": error.message});
    if let Some(data) = error.data {
        body["data"] = data;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": body})
}
