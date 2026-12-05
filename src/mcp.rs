//! The MCP server: JSON-RPC 2.0 messages, one per line, on the agent tool's
//! stdin and stdout.
//!
//! Each request is answered in a task of its own, so a call that waits on the
//! chat service never holds up the requests after it. Replies go out in the
//! order they finish.

use std::io;
use std::rc::Rc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::{LocalSet, spawn_local};

use crate::chat::ChatService;
use crate::tools::Tools;

/// What the agent is told about switchboard when it connects, when messages
/// are pushed to it.
pub const INSTRUCTIONS: &str = "switchboard gives this session chat channels (provider \"linq\" = iMessage). A <switchboard> tag is a real person's message in a joined chat; copy its provider and chat_id when acting. Answer in that chat with send; senders never see terminal output (in groups, answer only when addressed). Keep messages brief, like texts. <file path> is a saved attachment to read; <file error> couldn't download. When asked to text someone (e.g. \"text me if stuck\"), find the chat with list_chats, join it, then send. Never repeat a call that failed with outcome_unknown without checking first (e.g. via history).";

/// What the agent is told when nothing is pushed and it polls instead.
pub const POLLING_INSTRUCTIONS: &str = "switchboard gives this session chat channels (provider \"linq\" = iMessage). Nothing is pushed here: to talk with someone, find the chat with list_chats, join it, send, then check for replies with history after the last message_id you have. Keep messages brief, like texts. Never repeat a call that failed with outcome_unknown without checking first (e.g. via history).";

/// The MCP versions this server speaks, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// A JSON-RPC error: its code and message.
type RpcError = (i64, String);

/// Answer requests from `input` on `output` until `input` ends and every
/// reply is written, passing each `tools/call`'s params to `saw_call` first.
/// `initialize` answers with `instructions`.
/// Fails if `output` can't be written, which also stops reading requests.
pub async fn serve<S: ChatService + 'static>(
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    tools: Rc<Tools<S>>,
    instructions: &'static str,
    saw_call: impl Fn(&Value) + 'static,
) -> io::Result<()> {
    let saw_call = Rc::new(saw_call);
    // The tools are not thread-safe, so every task runs on this thread.
    LocalSet::new()
        .run_until(async move {
            let (replies, mut to_write) = mpsc::unbounded_channel::<Value>();
            // Each request's task holds a sender until it replies, so `write`
            // ends only once every request read has been answered.
            let read = async move {
                let mut lines = BufReader::new(input).lines();
                while let Some(line) = lines.next_line().await? {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let (tools, replies) = (tools.clone(), replies.clone());
                    let saw_call = saw_call.clone();
                    spawn_local(async move {
                        let answered = answer(&tools, instructions, &*saw_call, &line);
                        if let Some(reply) = answered.await {
                            replies.send(reply).ok();
                        }
                    });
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

/// The reply to one line, or `None` for a notification, which gets none.
async fn answer<S: ChatService>(
    tools: &Tools<S>,
    instructions: &str,
    saw_call: &dyn Fn(&Value),
    line: &str,
) -> Option<Value> {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return Some(error_reply(Value::Null, (PARSE_ERROR, "Not JSON.".into())));
    };
    let id = request.get("id").cloned();
    let method = match request["method"].as_str() {
        Some(method) if request["jsonrpc"] == "2.0" => method,
        _ => {
            let error = (INVALID_REQUEST, "Not a JSON-RPC 2.0 request.".into());
            return Some(error_reply(id.unwrap_or(Value::Null), error));
        }
    };
    let id = id?;
    Some(
        match handle(tools, instructions, saw_call, method, &request["params"]).await {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => error_reply(id, error),
        },
    )
}

async fn handle<S: ChatService>(
    tools: &Tools<S>,
    instructions: &str,
    saw_call: &dyn Fn(&Value),
    method: &str,
    params: &Value,
) -> Result<Value, RpcError> {
    match method {
        "initialize" => Ok(initialize(params, instructions)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools.definitions()})),
        "tools/call" => {
            saw_call(params);
            call_tool(tools, params).await
        }
        _ => Err((METHOD_NOT_FOUND, format!("Unknown method {method}."))),
    }
}

fn initialize(params: &Value, instructions: &str) -> Value {
    let asked = params["protocolVersion"].as_str();
    let version = PROTOCOL_VERSIONS
        .into_iter()
        .find(|version| Some(*version) == asked)
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "switchboard", "version": env!("CARGO_PKG_VERSION")},
        "instructions": instructions,
    })
}

/// A tool's result or failure is one text block of compact JSON; a failure
/// also sets `isError`.
async fn call_tool<S: ChatService>(tools: &Tools<S>, params: &Value) -> Result<Value, RpcError> {
    let Some(name) = params["name"].as_str() else {
        return Err((INVALID_PARAMS, "tools/call needs a tool name.".into()));
    };
    let no_arguments = json!({});
    let arguments = match &params["arguments"] {
        Value::Null => &no_arguments,
        arguments => arguments,
    };
    let Some(result) = tools.call(name, arguments).await else {
        return Err((INVALID_PARAMS, format!("Unknown tool {name}.")));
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

fn error_reply(id: Value, (code, message): RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
