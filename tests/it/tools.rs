//! The tools, called directly against the fake chat service.

use std::path::PathBuf;

use serde_json::{Value, json};
use switchboard::config::Config;
use switchboard::error::{Code, ToolError};
use switchboard::provider::{Attachment, Message, Reaction};
use switchboard::tools::Tools;

use crate::fake::{FakeProvider, message};
use crate::{config_file, linq_tools};

/// Call a tool; return its JSON body (the error's, when it fails) and
/// whether it failed.
async fn call(tools: &Tools<FakeProvider>, name: &str, arguments: Value) -> (Value, bool) {
    match tools.call(name, &arguments).await.expect("a known tool") {
        Ok(body) => (body, false),
        Err(error) => (error.to_json(), true),
    }
}

async fn ok(tools: &Tools<FakeProvider>, name: &str, arguments: Value) -> Value {
    let (body, failed) = call(tools, name, arguments).await;
    assert!(!failed, "{name} failed: {body}");
    body
}

async fn error_code(tools: &Tools<FakeProvider>, name: &str, arguments: Value) -> Value {
    let (body, failed) = call(tools, name, arguments).await;
    assert!(failed, "{name} succeeded: {body}");
    body["error"]["code"].clone()
}

fn one_chat() -> FakeProvider {
    let service = FakeProvider::new();
    service.add_chat("chat-123", Some("Slides"), false);
    service
}

#[tokio::test]
async fn definitions_are_exactly_the_seven_tools() {
    let tools = linq_tools(FakeProvider::new()).definitions();
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "list_chats",
            "join",
            "leave",
            "send",
            "react",
            "typing",
            "history"
        ]
    );
    let schema =
        |name: &str| tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"].clone();
    assert_eq!(schema("list_chats")["required"], json!([]));
    for name in ["join", "leave", "send", "typing", "history"] {
        assert_eq!(
            schema(name)["required"],
            json!(["provider", "chat_id"]),
            "{name}"
        );
    }
    assert_eq!(
        schema("react")["required"],
        json!(["provider", "chat_id", "message_id", "emoji"])
    );
    assert_eq!(
        schema("join")["properties"]["provider"]["enum"],
        json!(["linq"])
    );
    assert_eq!(
        schema("list_chats")["properties"]["limit"],
        json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 50})
    );
    assert_eq!(schema("history")["properties"]["limit"]["default"], 20);
    assert_eq!(schema("history")["properties"]["after"]["type"], "string");
    assert_eq!(
        schema("send")["properties"]["files"]["items"],
        json!({"type": "string"})
    );
    let effects = &schema("send")["properties"]["effect"]["enum"];
    assert_eq!(effects.as_array().unwrap().len(), 15);

    for tool in &tools {
        let upfront = matches!(tool["name"].as_str(), Some("send" | "typing"));
        let meta = upfront.then(|| json!({"anthropic/alwaysLoad": true}));
        assert_eq!(tool.get("_meta"), meta.as_ref(), "{}", tool["name"]);
    }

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
    assert_eq!(hints("react")["destructiveHint"], false);
    assert_eq!(hints("send")["destructiveHint"], false);
}

#[tokio::test]
async fn list_chats_pages_and_shows_joined_chats() {
    let service = FakeProvider::new();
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
            {"provider": "linq", "chat_id": "chat-1", "title": "Slides", "group": false, "joined": false},
            {"provider": "linq", "chat_id": "chat-2", "title": null, "group": true, "joined": true},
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
async fn a_provider_edited_into_a_value_is_an_error_not_a_crash() {
    let path = config_file();
    let tools = Tools::new("linq", one_chat(), Config::load(&path).unwrap());
    std::fs::write(&path, "linq = \"off\"\n").unwrap();
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    for tool in ["join", "leave"] {
        let (body, failed) = call(&tools, tool, chat.clone()).await;
        assert!(failed, "{tool}");
        assert_eq!(body["error"]["code"], "operation_failed", "{tool}");
    }
}

#[test]
fn the_provider_enum_lists_only_the_provider_the_session_serves() {
    let path = config_file();
    std::fs::write(&path, "[linq]\n\n[board]\n").unwrap();
    let tools = Tools::new("board", FakeProvider::new(), Config::load(&path).unwrap());
    let join = &tools.definitions()[1];
    assert_eq!(
        join["inputSchema"]["properties"]["provider"]["enum"],
        json!(["board"])
    );
}

#[test]
fn the_provider_enum_comes_from_the_config() {
    let path = config_file();
    std::fs::write(&path, "").unwrap();
    let tools = Tools::new("linq", FakeProvider::new(), Config::load(&path).unwrap());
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
    let photo = Attachment::Downloaded(PathBuf::from("/tmp/photo.jpg"));
    for (id, text, files) in [
        ("msg-1", "oldest", vec![Attachment::Unavailable]),
        ("msg-2", "middle", vec![photo]),
        ("msg-3", "newest", vec![]),
    ] {
        let reaction = |emoji: &str, from: &str| Reaction {
            emoji: emoji.to_owned(),
            from: from.to_owned(),
        };
        let reactions = match id {
            "msg-2" => vec![reaction("❤️", "+1 555 0100"), reaction("👍", "me")],
            _ => vec![],
        };
        service.push(
            "chat-123",
            Message {
                files,
                reactions,
                ..message(id, text)
            },
        );
    }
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
    let reactions = json!(["❤️ +1 555 0100", "👍 me"]);
    assert_eq!(newest["messages"][0]["reactions"], reactions);
    assert_eq!(newest["messages"][1].get("reactions"), None);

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

/// The message ids in a `history` result.
fn ids(history: &Value) -> Vec<&str> {
    let messages = history["messages"].as_array().unwrap();
    messages
        .iter()
        .map(|m| m["message_id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn history_after_reads_forward_from_an_older_page_without_gaps() {
    let service = one_chat();
    for n in 1..=7 {
        service.push("chat-123", message(&format!("msg-{n}"), "hi"));
    }
    let tools = linq_tools(service);
    let after =
        |id: &str| json!({"provider": "linq", "chat_id": "chat-123", "limit": 2, "after": id});

    // Pages of two, newest first, put msg-2 on the third page read, with
    // five messages newer than it.
    let first = ok(&tools, "history", after("msg-2")).await;
    assert_eq!(ids(&first), ["msg-3", "msg-4"]);
    assert_eq!(first.get("next_cursor"), None);
    let second = ok(&tools, "history", after("msg-4")).await;
    assert_eq!(ids(&second), ["msg-5", "msg-6"]);
    let third = ok(&tools, "history", after("msg-6")).await;
    assert_eq!(ids(&third), ["msg-7"]);
    let caught_up = ok(&tools, "history", after("msg-7")).await;
    assert_eq!(ids(&caught_up), Vec::<&str>::new());
}

#[tokio::test]
async fn history_after_refuses_a_cursor_and_a_missing_anchor() {
    let service = one_chat();
    service.push("chat-123", message("msg-1", "hi"));
    let tools = linq_tools(service);
    let both =
        json!({"provider": "linq", "chat_id": "chat-123", "after": "msg-1", "cursor": "msg-1"});
    assert_eq!(
        error_code(&tools, "history", both).await,
        "invalid_argument"
    );
    assert_eq!(tools.service().calls(), 0);

    let missing = json!({"provider": "linq", "chat_id": "chat-123", "after": "msg-9"});
    let (body, failed) = call(&tools, "history", missing).await;
    assert!(failed);
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(body["error"]["message"], "No message msg-9 in this chat.");
}

#[tokio::test]
async fn react_adds_and_removes() {
    let service = one_chat();
    service.push("chat-123", message("msg-1", "hi"));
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
async fn typing_shows_once_and_a_send_or_reaction_clears_it() {
    let service = one_chat();
    service.push("chat-123", message("msg-1", "hi"));
    service.add_chat("group-456", None, true);
    let tools = linq_tools(service);
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    let shown = ok(&tools, "typing", chat).await;
    assert_eq!(shown["typing"], true);
    let text = json!({"provider": "linq", "chat_id": "chat-123", "text": "hi"});
    ok(&tools, "send", text).await;
    let reaction =
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": "👍"});
    ok(&tools, "react", reaction).await;
    // Clearing it fails in a group, which the send doesn't.
    let group = json!({"provider": "linq", "chat_id": "group-456", "text": "hi"});
    ok(&tools, "send", group).await;

    let calls = tools.service().typing_calls();
    let calls: Vec<_> = calls.iter().map(|(id, on)| (id.as_str(), *on)).collect();
    let expected = [
        ("chat-123", true),
        ("chat-123", false),
        ("chat-123", false),
        ("group-456", false),
    ];
    assert_eq!(calls, expected);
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
            "send",
            json!({"provider": "linq", "chat_id": "chat-123", "text": "hi", "effect": "glitter"}),
        ),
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
    let react =
        json!({"provider": "linq", "chat_id": "chat-123", "message_id": "msg-1", "emoji": "👍"});
    let retry = "Check history to see whether it arrived before sending again.";
    let maybe = "It may or may not have happened; don't repeat it blindly.";
    for (tool, arguments, code, next) in [
        ("list_chats", json!({}), Code::OperationFailed, None),
        ("send", send.clone(), Code::NotSupported, None),
        ("send", send.clone(), Code::OperationFailed, None),
        ("send", send, Code::OutcomeUnknown, Some(retry)),
        ("react", react, Code::OutcomeUnknown, Some(maybe)),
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
    let tools = linq_tools(FakeProvider::new());
    assert!(tools.call("delete_chat", &json!({})).await.is_none());
}
