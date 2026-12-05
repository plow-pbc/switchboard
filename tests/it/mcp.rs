//! Drives the MCP server over pipes, line by line, exactly as an agent tool
//! does over stdio, against the fake chat service.

use std::rc::Rc;

use serde_json::{Value, json};
use switchboard::mcp::{EVENTS_INSTRUCTIONS, Mode, POLLING_INSTRUCTIONS, serve};
use switchboard::tools::Tools;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex};

use crate::fake::FakeService;
use crate::linq_tools;

/// The agent tool's ends of the server's stdin and stdout.
pub struct Agent {
    to_server: DuplexStream,
    from_server: Lines<BufReader<DuplexStream>>,
    next_id: u64,
}

/// A server reading `input` and writing `output`, and the agent's ends.
pub fn connect() -> (Agent, DuplexStream, DuplexStream) {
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
    pub async fn write(&mut self, line: &str) {
        let line = format!("{line}\n");
        self.to_server.write_all(line.as_bytes()).await.unwrap();
    }

    pub async fn read(&mut self) -> Option<Value> {
        let line = self.from_server.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    /// Close the server's input, as an agent tool does when it exits.
    pub async fn close(&mut self) {
        self.to_server.shutdown().await.unwrap();
    }

    /// Send a request and return its whole reply.
    pub async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.write(&request.to_string()).await;
        let reply = self.read().await.expect("a reply");
        assert_eq!(reply["id"], self.next_id);
        reply
    }
}

/// Run `test` as an agent talking to an agent-mode server over `service`.
async fn with_server(service: FakeService, test: impl AsyncFnOnce(Agent, Rc<Tools<FakeService>>)) {
    with_server_in(Mode::Agent, service, test).await;
}

/// Run `test` as an agent talking to a server in `mode` over `service`.
pub async fn with_server_in(
    mode: Mode,
    service: FakeService,
    test: impl AsyncFnOnce(Agent, Rc<Tools<FakeService>>),
) {
    let (agent, input, output) = connect();
    let tools = Rc::new(linq_tools(service));
    tokio::select! {
        served = serve(input, output, tools.clone(), mode, |_| {}) => panic!("server stopped: {served:?}"),
        () = test(agent, tools) => {}
    }
}

/// `params` as a 2026-07-28 request sends them.
pub fn modern(mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    params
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
        let instructions = result["instructions"].as_str().unwrap();
        assert!(instructions.contains("list_chats"), "{instructions}");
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
        let join = json!({"name": "join", "arguments": {"provider": "linq", "chat_id": "chat-123"}});
        agent.request("tools/call", join).await;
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
    let tools = Rc::new(linq_tools(one_chat()));
    let release = tools.service().hold_next_call();
    agent.write(&history_call("last")).await;
    agent.to_server.shutdown().await.unwrap();

    let reply = async {
        release.notify_one();
        agent.read().await
    };
    let (served, reply) = tokio::join!(
        serve(input, output, tools.clone(), Mode::Agent, |_| {}),
        reply
    );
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
    let tools = Rc::new(linq_tools(one_chat()));
    assert!(
        serve(input, output, tools, Mode::Agent, |_| {})
            .await
            .is_err()
    );
}

#[tokio::test]
async fn bare_mode_answers_server_discover_with_the_events_extension() {
    with_server_in(Mode::Bare, FakeService::new(), async |mut agent, _| {
        let reply = agent.request("server/discover", modern(json!({}))).await;
        let result = &reply["result"];
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["supportedVersions"], json!(["2026-07-28"]));
        assert_eq!(
            result["capabilities"],
            json!({"tools": {}, "extensions": {"io.modelcontextprotocol/events": {}}})
        );
        assert_eq!(result["instructions"], EVENTS_INSTRUCTIONS);
        assert_eq!(
            (&result["ttlMs"], &result["cacheScope"]),
            (&json!(0), &json!("private"))
        );
        let server_info = &result["_meta"]["io.modelcontextprotocol/serverInfo"];
        assert_eq!(server_info["name"], "switchboard");
    })
    .await;
}

#[tokio::test]
async fn bare_mode_serves_tools_to_a_2026_07_28_client() {
    with_server_in(Mode::Bare, one_chat(), async |mut agent, tools| {
        let list = agent.request("tools/list", modern(json!({}))).await;
        let result = &list["result"];
        assert_eq!(result["tools"], json!(tools.definitions()));
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["ttlMs"], 0);
        assert_eq!(result["cacheScope"], "private");

        let join =
            json!({"name": "join", "arguments": {"provider": "linq", "chat_id": "chat-123"}});
        let joined = agent.request("tools/call", modern(join)).await;
        let result = &joined["result"];
        assert_eq!(result["isError"], false, "{joined}");
        assert_eq!(result["resultType"], "complete");
        assert!(result["_meta"]["io.modelcontextprotocol/serverInfo"].is_object());

        // The handshake versions still work alongside.
        let params = json!({"protocolVersion": "2025-06-18", "capabilities": {}});
        let initialized = agent.request("initialize", params).await;
        assert_eq!(initialized["result"]["instructions"], POLLING_INSTRUCTIONS);
    })
    .await;
}

#[tokio::test]
async fn a_2026_07_28_request_must_name_a_version_bare_mode_speaks() {
    with_server_in(Mode::Bare, FakeService::new(), async |mut agent, _| {
        let missing = agent.request("server/discover", json!({})).await;
        assert_eq!(missing["error"]["code"], -32602);

        let mut old = modern(json!({}));
        old["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2026-01-01");
        let refused = agent.request("tools/list", old).await;
        assert_eq!(refused["error"]["code"], -32022);
        assert_eq!(
            refused["error"]["data"],
            json!({"supported": ["2026-07-28"], "requested": "2026-01-01"})
        );
    })
    .await;
}

#[tokio::test]
async fn agent_modes_refuse_2026_07_28_and_events() {
    with_server(FakeService::new(), async |mut agent, _| {
        for method in ["server/discover", "events/list", "events/stream"] {
            let reply = agent.request(method, modern(json!({}))).await;
            assert_eq!(reply["error"]["code"], -32601, "{method}");
        }
        // A request with 2026-07-28 _meta is answered as before.
        let list = agent.request("tools/list", modern(json!({}))).await;
        assert_eq!(list["result"].get("resultType"), None);
    })
    .await;
}

#[tokio::test]
async fn a_cancel_ends_an_open_request_in_bare_mode() {
    with_server_in(Mode::Bare, one_chat(), async |mut agent, tools| {
        let release = tools.service().hold_next_call();
        agent.write(&history_call("held")).await;
        agent
            .write(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"held"}}"#)
            .await;
        release.notify_one();
        // The cancelled call never answers: the next line is the ping's.
        let ping = agent.request("ping", json!({})).await;
        assert_eq!(ping["result"], json!({}));
    })
    .await;
}

#[tokio::test]
async fn agent_modes_answer_a_cancelled_request_as_before() {
    with_server(one_chat(), async |mut agent, tools| {
        let release = tools.service().hold_next_call();
        agent.write(&history_call("held")).await;
        agent
            .write(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"held"}}"#)
            .await;
        release.notify_one();
        assert_eq!(agent.read().await.unwrap()["id"], "held");
    })
    .await;
}
