//! Drives the MCP server over pipes, line by line, exactly as an agent tool
//! does over stdio, against the fake chat service.

use std::rc::Rc;

use serde_json::{Value, json};
use switchboard::mcp::serve;
use switchboard::tools::Tools;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex};

use crate::fake::FakeService;

/// The agent tool's ends of the server's stdin and stdout.
struct Agent {
    to_server: DuplexStream,
    from_server: Lines<BufReader<DuplexStream>>,
    next_id: u64,
}

/// A server reading `input` and writing `output`, and the agent's ends.
fn connect() -> (Agent, DuplexStream, DuplexStream) {
    let (to_server, input) = duplex(1 << 16);
    let (output, from_server) = duplex(1 << 16);
    let agent = Agent {
        to_server,
        from_server: BufReader::new(from_server).lines(),
        next_id: 0,
    };
    (agent, input, output)
}

impl Agent {
    async fn write(&mut self, line: &str) {
        let line = format!("{line}\n");
        self.to_server.write_all(line.as_bytes()).await.unwrap();
    }

    async fn read(&mut self) -> Option<Value> {
        let line = self.from_server.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// Send a request and return its whole reply.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.write(&request.to_string()).await;
        let reply = self.read().await.expect("a reply");
        assert_eq!(reply["id"], self.next_id);
        reply
    }
}

/// Run `test` as an agent talking to a server over `service`.
async fn with_server(service: FakeService, test: impl AsyncFnOnce(Agent, Rc<Tools<FakeService>>)) {
    let (agent, input, output) = connect();
    let tools = Rc::new(Tools::new("linq", service));
    tokio::select! {
        served = serve(input, output, tools.clone()) => panic!("server stopped: {served:?}"),
        () = test(agent, tools) => {}
    }
}

fn one_chat() -> FakeService {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    service
}

fn history_call(id: &str) -> String {
    let params =
        json!({"name": "history", "arguments": {"provider": "linq", "chat_id": "chat-123"}});
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}).to_string()
}

#[tokio::test]
async fn initialize_gives_the_server_instructions() {
    with_server(FakeService::new(), async |mut agent, _| {
        let params = json!({"protocolVersion": "2025-03-26", "capabilities": {}});
        let reply = agent.request("initialize", params).await;
        let result = &reply["result"];
        assert_eq!(result["protocolVersion"], "2025-03-26");
        assert_eq!(result["serverInfo"]["name"], "switchboard");
        assert_eq!(result["capabilities"], json!({"tools": {}}));
        assert_eq!(
            result["instructions"],
            "Joined chats send messages in tags. Copy provider and chat_id from the tag when acting in that chat. Copy message_id into react, or into send's reply_to to answer a specific message. Read attachments using the paths in the file elements. Use send to put your response in the person's chat, including a final response after long work. In groups, answer messages meant for you. switchboard shows typing automatically. To get messages from another chat, find it with list_chats and call join."
        );
    })
    .await;
}

#[tokio::test]
async fn tools_list_gives_the_six_definitions() {
    with_server(FakeService::new(), async |mut agent, tools| {
        let reply = agent.request("tools/list", json!({})).await;
        assert_eq!(reply["result"]["tools"], json!(tools.definitions()));
        assert_eq!(reply["result"]["tools"].as_array().unwrap().len(), 6);
    })
    .await;
}

#[tokio::test]
async fn a_tool_result_or_failure_is_one_text_block_of_json() {
    with_server(one_chat(), async |mut agent, _| {
        let send = json!({"name": "send", "arguments": {"provider": "linq", "chat_id": "chat-123", "text": "hi"}});
        let sent = agent.request("tools/call", send).await;
        assert_eq!(
            sent["result"],
            json!({
                "content": [{"type": "text", "text": r#"{"chat_id":"chat-123","message_id":"sent-1","provider":"linq"}"#}],
                "isError": false,
            })
        );

        let missing = json!({"name": "history", "arguments": {"provider": "linq", "chat_id": "chat-999"}});
        let failed = agent.request("tools/call", missing).await;
        assert_eq!(failed["result"]["isError"], true);
        let text = failed["result"]["content"][0]["text"].as_str().unwrap();
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["error"]["code"], "not_found");
    })
    .await;
}

#[tokio::test]
async fn protocol_errors_are_json_rpc_errors() {
    with_server(FakeService::new(), async |mut agent, _| {
        let unknown_tool = agent
            .request(
                "tools/call",
                json!({"name": "delete_chat", "arguments": {}}),
            )
            .await;
        assert_eq!(unknown_tool["error"]["code"], -32602);
        let unknown_method = agent.request("resources/list", json!({})).await;
        assert_eq!(unknown_method["error"]["code"], -32601);

        agent.write("{not json").await;
        let reply = agent.read().await.unwrap();
        assert_eq!(
            (&reply["id"], &reply["error"]["code"]),
            (&Value::Null, &json!(-32700))
        );

        agent.write(r#"{"id": 7, "method": "ping"}"#).await;
        let reply = agent.read().await.unwrap();
        assert_eq!(
            (&reply["id"], &reply["error"]["code"]),
            (&json!(7), &json!(-32600))
        );

        // A notification gets no reply: the next line read answers the ping.
        agent
            .write(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        let ping = agent.request("ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
    })
    .await;
}

#[tokio::test]
async fn a_held_call_does_not_block_later_requests() {
    with_server(one_chat(), async |mut agent, tools| {
        let release = tools.service().hold_next_call();
        agent.write(&history_call("held")).await;
        let list = agent.request("tools/list", json!({})).await;
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);

        release.notify_one();
        let held = agent.read().await.unwrap();
        assert_eq!(
            (&held["id"], &held["result"]["isError"]),
            (&json!("held"), &json!(false))
        );
    })
    .await;
}

#[tokio::test]
async fn a_call_still_running_at_end_of_input_is_answered() {
    let (mut agent, input, output) = connect();
    let tools = Rc::new(Tools::new("linq", one_chat()));
    let release = tools.service().hold_next_call();
    agent.write(&history_call("last")).await;
    agent.to_server.shutdown().await.unwrap();

    let reply = async {
        release.notify_one();
        agent.read().await
    };
    let (served, reply) = tokio::join!(serve(input, output, tools.clone()), reply);
    served.unwrap();
    assert_eq!(reply.expect("a reply")["id"], "last");
}

#[tokio::test]
async fn a_closed_output_stops_the_server() {
    let (agent, input, output) = connect();
    let Agent {
        mut to_server,
        from_server,
        ..
    } = agent;
    drop(from_server);
    let line = format!("{}\n", history_call("lost"));
    to_server.write_all(line.as_bytes()).await.unwrap();

    // `to_server` stays open: the server stops because it can't reply.
    let tools = Rc::new(Tools::new("linq", one_chat()));
    assert!(serve(input, output, tools).await.is_err());
}
