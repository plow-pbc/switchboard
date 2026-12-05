//! The tools the agent calls, the same for every chat service.

use std::cell::RefCell;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::chat::{ChatService, Page};
use crate::error::{Code, ToolError};

/// The most items one page of a list may ask for.
const MAX_LIMIT: usize = 100;
const LIST_CHATS_LIMIT: usize = 50;

/// The tools of one switchboard session, acting on one chat service.
pub struct Tools<S> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: S,
    joined: RefCell<BTreeSet<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListChatsArgs {
    limit: Option<usize>,
    cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatArgs {
    provider: String,
    chat_id: String,
}

impl<S: ChatService> Tools<S> {
    pub fn new(provider: impl Into<String>, service: S) -> Tools<S> {
        Tools {
            provider: provider.into(),
            service,
            joined: RefCell::default(),
        }
    }

    pub fn service(&self) -> &S {
        &self.service
    }

    /// The tool definitions `tools/list` returns.
    pub fn definitions(&self) -> Vec<Value> {
        let provider = json!({"type": "string", "enum": [self.provider]});
        let string = json!({"type": "string"});
        let chat = json!({"provider": provider, "chat_id": string});
        let limit = |default: usize| json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": default});
        let read_only = json!({"readOnlyHint": true});
        let local = json!({
            "readOnlyHint": false, "destructiveHint": false,
            "idempotentHint": true, "openWorldHint": false,
        });
        vec![
            tool(
                "list_chats",
                "List available chats with their ids, unread counts, and whether they wake this session.",
                json!({"limit": limit(LIST_CHATS_LIMIT), "cursor": string}),
                &[],
                &read_only,
            ),
            tool(
                "join",
                "Subscribe this switchboard session to future messages in an existing chat.",
                chat.clone(),
                &["provider", "chat_id"],
                &local,
            ),
            tool(
                "leave",
                "Unsubscribe this switchboard session from future messages; you stay in the chat.",
                chat,
                &["provider", "chat_id"],
                &local,
            ),
        ]
    }

    /// Run the tool called `name`; `None` when there is no such tool.
    pub async fn call(&self, name: &str, args: &Value) -> Option<Result<Value, ToolError>> {
        let result = match name {
            "list_chats" => self.list_chats(args).await,
            "join" => self.set_joined(args, true),
            "leave" => self.set_joined(args, false),
            _ => return None,
        };
        Some(result)
    }

    async fn list_chats(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ListChatsArgs = parse(args)?;
        let listing = self
            .service
            .list_chats(page(args.limit, LIST_CHATS_LIMIT, args.cursor)?)
            .await?;
        let joined = self.joined.borrow();
        let chats: Vec<Value> = listing
            .items
            .iter()
            .map(|chat| {
                json!({
                    "provider": self.provider,
                    "chat_id": chat.id,
                    "title": chat.title,
                    "group": chat.group,
                    "joined": joined.contains(&chat.id),
                    // Messages are counted as unread once switchboard receives them.
                    "unread": 0,
                })
            })
            .collect();
        Ok(with_cursor(json!({"chats": chats}), listing.next_cursor))
    }

    fn set_joined(&self, args: &Value, joined: bool) -> Result<Value, ToolError> {
        let args: ChatArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        let mut chats = self.joined.borrow_mut();
        if joined {
            chats.insert(args.chat_id.clone());
        } else {
            chats.remove(&args.chat_id);
        }
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "joined": joined}))
    }

    fn check_provider(&self, provider: &str) -> Result<(), ToolError> {
        match provider == self.provider {
            true => Ok(()),
            false => Err(invalid(format!(
                "Unknown provider {provider}; this session has {}.",
                self.provider
            ))),
        }
    }
}

fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    annotations: &Value,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": annotations,
    })
}

fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, ToolError> {
    // Serde would also accept an array of the fields in order.
    if !args.is_object() {
        return Err(invalid("The arguments must be a JSON object."));
    }
    serde_json::from_value(args.clone()).map_err(|error| invalid(format!("{error}.")))
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(Code::InvalidArgument, message)
}

fn page(limit: Option<usize>, default: usize, cursor: Option<String>) -> Result<Page, ToolError> {
    let limit = limit.unwrap_or(default);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(invalid(format!("limit must be between 1 and {MAX_LIMIT}.")));
    }
    Ok(Page { limit, cursor })
}

fn with_cursor(mut result: Value, next_cursor: Option<String>) -> Value {
    if let Some(cursor) = next_cursor {
        result["next_cursor"] = json!(cursor);
    }
    result
}
