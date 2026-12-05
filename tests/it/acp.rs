//! An ACP session from the fake chat service to a fake ACP agent over
//! pipes. The fake agent starts the real `switchboard acp-relay` that
//! `session/new` names, and calls switchboard's tools through it.

use std::path::Path;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Value, json};
use switchboard::chat::Message;
use switchboard::config::{self, Config};
use switchboard::mcp::INSTRUCTIONS;
use switchboard::session::run_acp;
use switchboard::tools::Tools;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines, duplex};
use tokio::process::Command;

use crate::claude::new_socket;
use crate::fake::{FakeService, message};

/// One end of a line-delimited JSON-RPC connection.
struct Peer<R, W> {
    from: Lines<BufReader<R>>,
    to: W,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Peer<R, W> {
    async fn send(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.to.write_all(line.as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = self.from.next_line().await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn reply(&mut self, request: &Value, result: Value) {
        let id = &request["id"];
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await;
    }

    /// Call a switchboard tool, as an MCP client.
    async fn call(&mut self, name: &str, arguments: Value) {
        let params = json!({"name": name, "arguments": arguments});
        self.send(json!({"jsonrpc": "2.0", "id": name, "method": "tools/call", "params": params}))
            .await;
        let reply = self.next().await;
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }

    /// The next prompt, and its text.
    async fn prompt(&mut self) -> (Value, String) {
        let prompt = self.next().await;
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["sessionId"], "ses-1");
        let text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
        let text = text.to_owned();
        (prompt, text)
    }
}

#[tokio::test]
async fn an_acp_agent_gets_the_tools_and_one_prompt_per_text() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    let path = crate::config_file();
    let tools = Rc::new(Tools::new("linq", service, Config::load(&path).unwrap()));
    let folder = path.parent().unwrap();
    std::fs::create_dir_all(folder.join(".switchboard")).unwrap();
    let delivered = || std::fs::read_to_string(folder.join(".switchboard/delivered.json")).unwrap();
    let (to_switchboard, from_agent) = duplex(1 << 16);
    let (to_agent, from_switchboard) = duplex(1 << 16);
    let mut agent = Peer {
        from: BufReader::new(from_switchboard).lines(),
        to: to_switchboard,
    };
    let switchboard = Path::new(env!("CARGO_BIN_EXE_switchboard"));
    let socket = new_socket();
    let first = Some("Join chat-123.");
    let session = run_acp(
        tools.clone(),
        from_agent,
        to_agent,
        folder,
        switchboard,
        &socket,
        first,
    );

    let the_agent = async {
        // The handshake, and the tools through the relay `session/new` names.
        let initialize = agent.next().await;
        assert_eq!(initialize["params"]["protocolVersion"], 1);
        assert_eq!(initialize["params"]["clientCapabilities"], json!({}));
        agent
            .reply(&initialize, json!({"protocolVersion": 1}))
            .await;
        let new_session = agent.next().await;
        assert_eq!(new_session["params"]["cwd"], folder.to_str().unwrap());
        let server = &new_session["params"]["mcpServers"][0];
        let args = server["args"].as_array().unwrap().iter();
        let mut child = Command::new(server["command"].as_str().unwrap())
            .args(args.map(|arg| arg.as_str().unwrap()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut relay = Peer {
            from: BufReader::new(child.stdout.take().unwrap()).lines(),
            to: child.stdin.take().unwrap(),
        };
        agent
            .reply(&new_session, json!({"sessionId": "ses-1"}))
            .await;
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        relay.send(initialize).await;
        assert_eq!(relay.next().await["result"]["instructions"], INSTRUCTIONS);
        relay
            .send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .await;
        relay.next().await;

        // The first prompt: the agent joins, and is refused a permission.
        let (prompt, text) = agent.prompt().await;
        assert_eq!(text, "Join chat-123.");
        relay
            .call("join", json!({"provider": "linq", "chat_id": "chat-123"}))
            .await;
        let options = [
            json!({"optionId": "yes", "kind": "allow_once"}),
            json!({"optionId": "no", "kind": "reject_once"}),
        ];
        let ask =
            json!({"sessionId": "ses-1", "toolCall": {"toolCallId": "call-1"}, "options": options});
        agent
            .send(json!({"jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission", "params": ask}))
            .await;
        let rejected = json!({"outcome": "selected", "optionId": "no"});
        assert_eq!(agent.next().await["result"]["outcome"], rejected);
        agent
            .reply(&prompt, json!({"stopReason": "end_turn"}))
            .await;

        // Each text is one prompt, sent once the turn before ends. A turn
        // that ends in an error delivered its text.
        for id in ["msg-1", "msg-2"] {
            let sent = config::now();
            tools.service().push(
                "chat-123",
                Message {
                    sent,
                    ..message(id, "hi")
                },
            );
        }
        let (prompt, text) = agent.prompt().await;
        assert!(text.contains(" message_id=\"msg-1\" "), "{text}");
        let reply = json!({"provider": "linq", "chat_id": "chat-123", "text": "On it"});
        relay.call("send", reply).await;
        let next = tokio::time::timeout(Duration::from_millis(200), agent.next()).await;
        assert!(next.is_err(), "msg-2 waits for the turn: {next:?}");
        let error = json!({"code": -32603, "message": "the model failed"});
        agent
            .send(json!({"jsonrpc": "2.0", "id": prompt["id"], "error": error}))
            .await;

        // The agent goes away mid-turn.
        let (_, text) = agent.prompt().await;
        assert!(text.contains(" message_id=\"msg-2\" "), "{text}");
        assert!(delivered().contains("msg-1"));
        drop(agent);
        child
    };
    let (ended, mut relay) = tokio::join!(session, the_agent);

    let closed = "can't reach the agent: it closed its connection";
    assert_eq!(ended, Err(closed.to_owned()));
    assert!(!delivered().contains("msg-2"), "replayed on restart");
    let exited = tokio::time::timeout(Duration::from_secs(5), relay.wait()).await;
    assert!(
        exited
            .expect("the relay stops with the session")
            .unwrap()
            .success()
    );
}
