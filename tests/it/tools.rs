//! The tools, called directly against the fake chat service.

use serde_json::{Value, json};
use switchboard::error::{Code, ToolError};
use switchboard::tools::Tools;

use crate::fake::FakeService;

/// Call a tool; return its JSON body (the error's, when it fails) and
/// whether it failed.
async fn call(tools: &Tools<FakeService>, name: &str, arguments: Value) -> (Value, bool) {
    match tools.call(name, &arguments).await.expect("a known tool") {
        Ok(body) => (body, false),
        Err(error) => (error.to_json(), true),
    }
}

async fn ok(tools: &Tools<FakeService>, name: &str, arguments: Value) -> Value {
    let (body, failed) = call(tools, name, arguments).await;
    assert!(!failed, "{name} failed: {body}");
    body
}

async fn error_code(tools: &Tools<FakeService>, name: &str, arguments: Value) -> Value {
    let (body, failed) = call(tools, name, arguments).await;
    assert!(failed, "{name} succeeded: {body}");
    body["error"]["code"].clone()
}

fn one_chat() -> FakeService {
    let service = FakeService::new();
    service.add_chat("chat-123", Some("Slides"), false);
    service
}

#[tokio::test]
async fn definitions_are_list_chats_join_and_leave() {
    let tools = Tools::new("linq", FakeService::new()).definitions();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_chats", "join", "leave"]);
    assert_eq!(
        tools[0]["description"],
        "List available chats with their ids, unread counts, and whether they wake this session."
    );
    assert_eq!(
        tools[1]["description"],
        "Subscribe this switchboard session to future messages in an existing chat."
    );
    assert_eq!(
        tools[2]["description"],
        "Unsubscribe this switchboard session from future messages; you stay in the chat."
    );
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["limit"],
        json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 50})
    );
    for join_or_leave in &tools[1..] {
        let schema = &join_or_leave["inputSchema"];
        assert_eq!(schema["properties"]["provider"]["enum"], json!(["linq"]));
        assert_eq!(schema["required"], json!(["provider", "chat_id"]));
        let hints = &join_or_leave["annotations"];
        assert_eq!(
            (&hints["idempotentHint"], &hints["openWorldHint"]),
            (&json!(true), &json!(false))
        );
    }
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
}

#[tokio::test]
async fn list_chats_pages_and_shows_joined_chats() {
    let service = FakeService::new();
    service.add_chat("chat-1", Some("Slides"), false);
    service.add_chat("chat-2", None, true);
    service.add_chat("chat-3", None, false);
    let tools = Tools::new("linq", service);
    ok(
        &tools,
        "join",
        json!({"provider": "linq", "chat_id": "chat-2"}),
    )
    .await;
    let first = ok(&tools, "list_chats", json!({"limit": 2})).await;
    assert_eq!(
        first["chats"],
        json!([
            {"provider": "linq", "chat_id": "chat-1", "title": "Slides", "group": false, "joined": false, "unread": 0},
            {"provider": "linq", "chat_id": "chat-2", "title": null, "group": true, "joined": true, "unread": 0},
        ])
    );
    let rest = ok(
        &tools,
        "list_chats",
        json!({"limit": 2, "cursor": first["next_cursor"]}),
    )
    .await;
    assert_eq!(rest["chats"][0]["chat_id"], "chat-3");
    assert_eq!(rest.get("next_cursor"), None);
}

#[tokio::test]
async fn join_and_leave_are_idempotent() {
    let tools = Tools::new("linq", one_chat());
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    for _ in 0..2 {
        let joined = ok(&tools, "join", chat.clone()).await;
        assert_eq!(
            joined,
            json!({"provider": "linq", "chat_id": "chat-123", "joined": true})
        );
    }
    for _ in 0..2 {
        let left = ok(&tools, "leave", chat.clone()).await;
        assert_eq!(
            left,
            json!({"provider": "linq", "chat_id": "chat-123", "joined": false})
        );
    }
}

#[tokio::test]
async fn bad_arguments_are_invalid_argument() {
    let tools = Tools::new("linq", one_chat());
    for (tool, arguments) in [
        ("join", json!({"provider": "linq"})),
        ("join", json!(["linq", "chat-123"])),
        ("join", json!({"provider": "slack", "chat_id": "chat-123"})),
        (
            "join",
            json!({"provider": "linq", "chat_id": "chat-123", "extra": 1}),
        ),
        ("list_chats", json!({"limit": 0})),
        ("list_chats", json!({"limit": 101})),
    ] {
        assert_eq!(
            error_code(&tools, tool, arguments).await,
            "invalid_argument",
            "{tool}"
        );
    }
}

#[tokio::test]
async fn a_service_failure_keeps_its_code() {
    let tools = Tools::new("linq", one_chat());
    tools
        .service()
        .fail_next_call(ToolError::new(Code::OperationFailed, "It failed."));
    let (body, failed) = call(&tools, "list_chats", json!({})).await;
    assert!(failed);
    assert_eq!(
        body,
        json!({"error": {"code": "operation_failed", "message": "It failed."}})
    );
}

#[tokio::test]
async fn an_unknown_tool_is_none() {
    let tools = Tools::new("linq", FakeService::new());
    assert!(tools.call("delete_chat", &json!({})).await.is_none());
}
