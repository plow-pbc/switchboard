//! The MCP server: JSON-RPC 2.0 messages, one per line, on the agent tool's
//! stdin and stdout.
//!
//! Each request is answered in a task of its own, so a call that waits on the
//! chat service never holds up the requests after it. Replies go out in the
//! order they finish.
//!
//! Bare mode also speaks 2026-07-28, which has no `initialize` handshake,
//! and offers MCP Events there.

mod events;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::task::{AbortHandle, LocalSet, spawn_local};

use crate::provider::Provider;
use crate::tools::Tools;

/// What the agent is told about switchboard when it connects, when messages
/// are pushed to it.
pub const INSTRUCTIONS: &str = "switchboard gives this session chat channels (\"linq\" = iMessage, \"board\" = Vercel Board). A <switchboard> tag is a message in a joined chat; copy its provider and chat_id. Reply with send; senders never see terminal output (in groups, reply only when addressed). Keep messages brief, like texts. <file path> is a saved attachment; <file error> couldn't download. join saves a chat in switchboard.toml for this folder's sessions; send does not join. Join only chats your instructions or the user name: a join is saved for the whole folder. To reach someone and get replies (e.g. \"text me if stuck\"), use list_chats, join, then send. Never retry outcome_unknown without checking history first.";

/// What the agent is told when nothing is pushed and it polls instead.
pub const POLLING_INSTRUCTIONS: &str = "switchboard gives this session chat channels (\"linq\" = iMessage, \"board\" = Vercel Board). Messages aren't pushed here. Find a chat with list_chats, send, and poll replies with history using after (your last message_id); join saves a chat in switchboard.toml if you want this folder to track it. Join only chats your instructions or the user name: a join is saved for the whole folder. Keep messages brief, like texts. Never retry outcome_unknown without checking history first.";

/// What a 2026-07-28 client is told: its client may wake it with events.
pub const EVENTS_INSTRUCTIONS: &str = "switchboard gives this session chat channels (\"linq\" = iMessage, \"board\" = Vercel Board). join saves a chat in switchboard.toml so this folder's sessions receive its events (send does not join); reply with send. Join only chats your instructions or the user name: a join is saved for the whole folder. A message.received event gives only ids for a new message in a joined chat: find its message_id via history (without after), paging next_cursor if needed. Without events, poll with history using after (your last message_id). Keep messages brief, like texts. Never retry outcome_unknown without checking history first.";

/// Added to bare mode's instructions for Board, whose `history` without
/// `after` sums up threads and which has no `message.received`.
/// Added to `INSTRUCTIONS` in a session that doesn't receive.
const ELSEWHERE_INSTRUCTIONS: &str = "Another switchboard session in this folder receives its chats' messages, so none arrive in this session: read them with history.";

pub const BOARD_INSTRUCTIONS: &str = "On Board, history without after shows each thread's first message and latest reply; with after it lists every message since, replies included. Board sends no polling events.";

/// The versions with an `initialize` handshake, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const MODERN_VERSION: &str = "2026-07-28";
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
    /// `mcp claude` and `mcp codex`. They refuse 2026-07-28, under which
    /// Codex would share one server between threads.
    Agent,
    /// Bare `mcp`, for any client.
    Bare,
}

/// A JSON-RPC error object: `{code, message, data?}`.
pub type RpcError = Value;

pub fn rpc_error(code: i64, message: impl Into<String>) -> RpcError {
    json!({"code": code, "message": message.into()})
}

/// Sees each request's method and params before it is answered.
type SawRequest = dyn Fn(&str, &Value);

/// What every request's task shares.
struct Server<S> {
    tools: Rc<Tools<S>>,
    mode: Mode,
    saw_request: Box<SawRequest>,
    /// Whether an events stream is open.
    streaming: Cell<bool>,
    /// The folder's receiver lock, tried when the first stream opens.
    receiver: events::Receiver,
}

/// Answer requests from `input` on `output` until `input` ends and every
/// reply is written, passing each request's method and params to
/// `saw_request` first.
/// An events stream ends when `input` does. Fails if `output` can't be
/// written, which also stops reading requests.
pub async fn serve<S: Provider + 'static>(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    tools: Rc<Tools<S>>,
    mode: Mode,
    saw_request: impl Fn(&str, &Value) + 'static,
) -> io::Result<()> {
    let server = Rc::new(Server {
        tools,
        mode,
        saw_request: Box::new(saw_request),
        streaming: Cell::new(false),
        receiver: events::Receiver::new(),
    });
    // The tools are not thread-safe, so every task runs on this thread.
    LocalSet::new()
        .run_until(async move {
            let (replies, mut to_write) = mpsc::unbounded_channel::<Value>();
            // Each request's task holds a sender until it replies, so `write`
            // ends only once every request read has been answered.
            let read = async move {
                // Abort handles by request id, for a client's cancel.
                let running = Rc::new(RefCell::new(HashMap::<String, AbortHandle>::new()));
                let mut streams = Vec::new();
                let mut lines = BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_str::<Value>(&line) else {
                        let error = rpc_error(PARSE_ERROR, "Not JSON.");
                        replies.send(error_reply(Value::Null, error)).ok();
                        continue;
                    };
                    if mode == Mode::Bare && request["method"] == "notifications/cancelled" {
                        let id = request["params"]["requestId"].to_string();
                        if let Some(task) = running.borrow_mut().remove(&id) {
                            task.abort();
                        }
                        continue;
                    }
                    let id = request["id"].to_string();
                    let stream = request["method"] == "events/stream";
                    let (server, replies, done) =
                        (server.clone(), replies.clone(), running.clone());
                    let finished = id.clone();
                    let task = spawn_local(async move {
                        if let Some(reply) = server.answer(&request, &replies).await {
                            replies.send(reply).ok();
                        }
                        done.borrow_mut().remove(&finished);
                    });
                    running.borrow_mut().insert(id, task.abort_handle());
                    if stream {
                        streams.push(task.abort_handle());
                    }
                }
                // A stream never ends on its own.
                streams.iter().for_each(AbortHandle::abort);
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

impl<S: Provider> Server<S> {
    /// The reply to one request, or `None` for a notification, which gets
    /// none. An events stream sends its notifications on `replies`.
    async fn answer(&self, request: &Value, replies: &UnboundedSender<Value>) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = match request["method"].as_str() {
            Some(method) if request["jsonrpc"] == "2.0" => method,
            _ => {
                let error = rpc_error(INVALID_REQUEST, "Not a JSON-RPC 2.0 request.");
                return Some(error_reply(id.unwrap_or(Value::Null), error));
            }
        };
        let id = id?;
        let params = &request["params"];
        (self.saw_request)(method, params);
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

    /// A 2026-07-28 request, checked against its `_meta`.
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
            let message = format!("Missing {VERSION_KEY} or {CAPABILITIES_KEY} in _meta.");
            return Err(rpc_error(INVALID_PARAMS, message));
        };
        if version != MODERN_VERSION {
            let mut error = rpc_error(UNSUPPORTED_VERSION, "Unsupported protocol version.");
            error["data"] = json!({"supported": [MODERN_VERSION], "requested": version});
            return Err(error);
        }
        let mut result = match method {
            "server/discover" => cacheable(json!({
                "supportedVersions": [MODERN_VERSION],
                "capabilities": {"tools": {}, "extensions": {events::EXTENSION: {}}},
                "instructions": self.bare_instructions(EVENTS_INSTRUCTIONS),
            })),
            "tools/list" => cacheable(json!({"tools": self.tools.definitions()})),
            "tools/call" => self.call_tool(params).await?,
            "events/list" => events::list(&self.tools),
            // A stream returns only when refused.
            "events/stream" => {
                return Err(events::stream(
                    &self.tools,
                    &self.streaming,
                    &self.receiver,
                    id,
                    params,
                    replies,
                )
                .await);
            }
            _ => return Err(unknown_method(method)),
        };
        result["resultType"] = json!("complete");
        result["_meta"] = json!({SERVER_INFO_KEY: server_info()});
        Ok(result)
    }

    /// Bare mode's instructions `base`, with Board's own when the session
    /// serves Board.
    fn bare_instructions(&self, base: &str) -> String {
        if self.tools.provider() == "board" {
            format!("{base} {BOARD_INSTRUCTIONS}")
        } else {
            base.to_owned()
        }
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params["protocolVersion"].as_str();
        let version = PROTOCOL_VERSIONS
            .into_iter()
            .find(|version| Some(*version) == asked)
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        let instructions = match self.mode {
            Mode::Agent if self.tools.received_elsewhere() => {
                &format!("{INSTRUCTIONS} {ELSEWHERE_INSTRUCTIONS}")
            }
            Mode::Agent => INSTRUCTIONS,
            Mode::Bare => &self.bare_instructions(POLLING_INSTRUCTIONS),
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
        let Some(name) = params["name"].as_str() else {
            return Err(rpc_error(INVALID_PARAMS, "tools/call needs a tool name."));
        };
        let no_arguments = json!({});
        let arguments = match &params["arguments"] {
            Value::Null => &no_arguments,
            arguments => arguments,
        };
        let Some(result) = self.tools.call(name, arguments).await else {
            return Err(rpc_error(INVALID_PARAMS, format!("Unknown tool {name}.")));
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

/// The caching hints 2026-07-28 requires; over stdio, asking again is cheap.
fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = json!(0);
    result["cacheScope"] = json!("private");
    result
}

fn unknown_method(method: &str) -> RpcError {
    rpc_error(METHOD_NOT_FOUND, format!("Unknown method {method}."))
}

fn error_reply(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}
