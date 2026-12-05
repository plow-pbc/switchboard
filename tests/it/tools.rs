//! The tools, called directly against the fake chat service.

use std::path::PathBuf;

use serde_json::{Value, json};
use switchboard::chat::{Attachment, Message};
use switchboard::config::Config;
use switchboard::error::{Code, ToolError};
use switchboard::tools::Tools;

use crate::fake::FakeService;
use crate::{config_file, linq_tools};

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

fn message(id: &str, text: &str, files: Vec<Attachment>) -> Message {
    Message {
        id: id.to_owned(),
        from: "+1 555 0100".to_owned(),
        sent: "2026-12-04T18:02:11Z".to_owned(),
        text: text.to_owned(),
        reply_to: None,
        files,
    }
}

fn one_chat() -> FakeService {
    let service = FakeService::new();
    service.add_chat("chat-123", Some("Slides"), false);
    service
}

#[tokio::test]
async fn definitions_are_exactly_the_six_tools() {
    let tools = linq_tools(FakeService::new()).definitions();
    let shape: Vec<(&str, &str, Vec<&str>, Vec<&str>)> = tools
        .iter()
        .map(|tool| {
            let schema = &tool["inputSchema"];
            let properties = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let required = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r.as_str().unwrap())
                .collect();
            (
                tool["name"].as_str().unwrap(),
                tool["description"].as_str().unwrap(),
                properties,
                required,
            )
        })
        .collect();
    let (chat, required) = (vec!["chat_id", "provider"], vec!["provider", "chat_id"]);
    assert_eq!(
        shape,
        [
            (
                "list_chats",
                "List available chats with their ids, unread counts, and whether they wake this session.",
                vec!["cursor", "limit"],
                vec![]
            ),
            (
                "join",
                "Subscribe this switchboard session to future messages in an existing chat.",
                chat.clone(),
                required.clone()
            ),
            (
                "leave",
                "Unsubscribe this switchboard session from future messages; you stay in the chat.",
                chat.clone(),
                required.clone()
            ),
            (
                "send",
                "Send text or local files to the person's chat, optionally replying to a message there.",
                vec!["chat_id", "files", "provider", "reply_to", "text"],
                required.clone()
            ),
            (
                "react",
                "Add one emoji reaction to a message, or remove your matching reaction.",
                vec!["chat_id", "emoji", "message_id", "provider", "remove"],
                vec!["provider", "chat_id", "message_id", "emoji"]
            ),
            (
                "history",
                "Read the latest messages, oldest first, with local paths for downloaded attachments; pass `next_cursor` back for older ones.",
                vec!["chat_id", "cursor", "limit", "provider"],
                required.clone()
            ),
        ]
    );
    let schema =
        |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"].clone();
    assert_eq!(
        schema("join")["properties"]["provider"]["enum"],
        json!(["linq"])
    );
    assert_eq!(
        schema("list_chats")["properties"]["limit"],
        json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 50})
    );
    assert_eq!(schema("history")["properties"]["limit"]["default"], 20);
    assert_eq!(
        schema("send")["properties"]["files"]["items"],
        json!({"type": "string"})
    );

    let hints =
        |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["annotations"].clone();
    for name in ["list_chats", "history"] {
        assert_eq!(hints(name)["readOnlyHint"], true);
    }
    for name in ["join", "leave"] {
        assert_eq!(
            (
                hints(name)["idempotentHint"].clone(),
                hints(name)["openWorldHint"].clone()
            ),
            (json!(true), json!(false))
        );
    }
    for name in ["send", "react"] {
        assert_eq!(
            (
                hints(name)["idempotentHint"].clone(),
                hints(name)["openWorldHint"].clone()
            ),
            (json!(false), json!(true))
        );
    }
    assert_eq!(hints("react")["destructiveHint"], true);
    assert_eq!(hints("send")["destructiveHint"], false);
}

#[tokio::test]
async fn list_chats_pages_and_shows_joined_chats() {
    let service = FakeService::new();
    service.add_chat("chat-1", Some("Slides"), false);
    service.add_chat("chat-2", None, true);
    service.add_chat("chat-3", None, false);
    let tools = linq_tools(service);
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
    let tools = linq_tools(one_chat());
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
async fn joins_are_saved_and_survive_a_restart() {
    let path = config_file();
    let tools = Tools::new("linq", one_chat(), Config::load(&path).unwrap());
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    ok(&tools, "join", chat).await;
    drop(tools);

    let restarted = Tools::new("linq", one_chat(), Config::load(&path).unwrap());
    let listed = ok(&restarted, "list_chats", json!({})).await;
    assert_eq!(listed["chats"][0]["joined"], true);
}

#[test]
fn the_provider_enum_comes_from_the_config() {
    let path = config_file();
    std::fs::write(&path, "").unwrap();
    let tools = Tools::new("linq", FakeService::new(), Config::load(&path).unwrap());
    let join = &tools.definitions()[1];
    assert_eq!(join["name"], "join");
    assert_eq!(
        join["inputSchema"]["properties"]["provider"]["enum"],
        json!([])
    );
}

#[tokio::test]
async fn send_returns_the_message_id_and_history_shows_it() {
    let tools = linq_tools(one_chat());
    let sent = ok(&tools,
            "send",
            json!({"provider": "linq", "chat_id": "chat-123", "text": "Here they are", "reply_to": "msg-1", "files": ["/tmp/slides.pdf"]}),
        )
        .await;
    assert_eq!(
        sent,
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "sent-1"})
    );

    let history = ok(
        &tools,
        "history",
        json!({"provider": "linq", "chat_id": "chat-123"}),
    )
    .await;
    assert_eq!(
        history,
        json!({"provider": "linq", "chat_id": "chat-123", "messages": [{
            "message_id": "sent-1", "from": "me", "sent": "2026-12-04T18:00:00Z",
            "text": "Here they are", "reply_to": "msg-1", "files": [{"path": "/tmp/slides.pdf"}],
        }]})
    );
}

#[tokio::test]
async fn history_pages_back_and_marks_missing_files() {
    let service = one_chat();
    service.push(
        "chat-123",
        message("msg-1", "oldest", vec![Attachment::Unavailable]),
    );
    service.push(
        "chat-123",
        message(
            "msg-2",
            "middle",
            vec![Attachment::Downloaded(PathBuf::from("/tmp/photo.jpg"))],
        ),
    );
    service.push("chat-123", message("msg-3", "newest", vec![]));
    let tools = linq_tools(service);
    let chat = json!({"provider": "linq", "chat_id": "chat-123", "limit": 2});
    let newest = ok(&tools, "history", chat.clone()).await;
    let ids: Vec<_> = newest["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message_id"].clone())
        .collect();
    assert_eq!(ids, [json!("msg-2"), json!("msg-3")]);
    assert_eq!(
        newest["messages"][0]["files"],
        json!([{"path": "/tmp/photo.jpg"}])
    );
    assert_eq!(newest["messages"][1].get("reply_to"), None);

    let mut older = chat.clone();
    older["cursor"] = newest["next_cursor"].clone();
    let older = ok(&tools, "history", older).await;
    assert_eq!(older["messages"][0]["message_id"], "msg-1");
    assert_eq!(
        older["messages"][0]["files"],
        json!([{"unavailable": true}])
    );
    assert_eq!(older.get("next_cursor"), None);
}

#[tokio::test]
async fn react_adds_and_removes() {
    let service = one_chat();
    service.push("chat-123", message("msg-1", "hi", vec![]));
    let tools = linq_tools(service);
    let reaction =
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": "👍"});
    let added = ok(&tools, "react", reaction.clone()).await;
    assert_eq!(
        added,
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": "👍", "removed": false})
    );
    let mut removal = reaction.clone();
    removal["remove"] = json!(true);
    assert_eq!(ok(&tools, "react", removal).await["removed"], true);
}

#[tokio::test]
async fn a_missing_chat_points_to_list_chats() {
    let tools = linq_tools(one_chat());
    let missing = call(
        &tools,
        "history",
        json!({"provider": "linq", "chat_id": "chat-999"}),
    )
    .await
    .0;
    assert_eq!(missing["error"]["code"], "not_found");
    assert_eq!(
        missing["error"]["next"],
        "Find the chat's id with list_chats."
    );
}

#[tokio::test]
async fn bad_arguments_are_invalid_argument() {
    let tools = linq_tools(one_chat());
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
        ("send", json!({"provider": "linq", "chat_id": "chat-123"})),
        (
            "send",
            json!({"provider": "linq", "chat_id": "chat-123", "text": ""}),
        ),
        (
            "send",
            json!({"provider": "linq", "chat_id": "chat-123", "files": ["slides.pdf"]}),
        ),
        ("send", json!(["linq", "chat-123", "hi"])),
        (
            "history",
            json!({"provider": "linq", "chat_id": "chat-123", "limit": 101}),
        ),
        (
            "react",
            json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": ""}),
        ),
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
    let tools = linq_tools(one_chat());
    let send = json!({"provider": "linq", "chat_id": "chat-123", "text": "hi"});
    let retry = "Check history to see whether it arrived before sending again.";
    for (tool, arguments, code, next) in [
        ("list_chats", json!({}), Code::OperationFailed, None),
        ("send", send.clone(), Code::NotSupported, None),
        ("send", send.clone(), Code::OperationFailed, None),
        ("send", send, Code::OutcomeUnknown, Some(retry)),
    ] {
        tools
            .service()
            .fail_next_call(ToolError::new(code, "It failed."));
        let (body, failed) = call(&tools, tool, arguments).await;
        assert!(failed);
        let mut error = json!({"code": code.as_str(), "message": "It failed."});
        if let Some(next) = next {
            error["next"] = json!(next);
        }
        assert_eq!(body, json!({ "error": error }), "{tool}");
    }
}

#[tokio::test]
async fn an_unknown_tool_is_none() {
    let tools = linq_tools(FakeService::new());
    assert!(tools.call("delete_chat", &json!({})).await.is_none());
}
