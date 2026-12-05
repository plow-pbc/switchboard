//! The six tools the agent calls, the same for every chat service.

use std::cell::RefCell;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::chat::{Attachment, ChatService, Message, Page};
use crate::config::Config;
use crate::delivery::Unread;
use crate::error::{Code, ToolError};

/// The most items one page of a list may ask for.
const MAX_LIMIT: usize = 100;
const LIST_CHATS_LIMIT: usize = 50;
const HISTORY_LIMIT: usize = 20;

/// The tools of one switchboard session, acting on one chat service.
pub struct Tools<S> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: S,
    /// The configured providers and joined chats, saved to `switchboard.toml`.
    config: RefCell<Config>,
    /// Counted by delivery; joining a chat clears its count.
    unread: Unread,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    provider: String,
    chat_id: String,
    text: Option<String>,
    reply_to: Option<String>,
    #[serde(default)]
    files: Vec<PathBuf>,
    effect: Option<String>,
}

/// iMessage's screen and bubble effects, which `send` can add.
const EFFECTS: [&str; 15] = [
    "confetti",
    "fireworks",
    "lasers",
    "sparkles",
    "celebration",
    "hearts",
    "love",
    "balloons",
    "happy_birthday",
    "echo",
    "spotlight",
    "slam",
    "loud",
    "gentle",
    "invisible",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReactArgs {
    provider: String,
    chat_id: String,
    message_id: String,
    emoji: String,
    #[serde(default)]
    remove: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryArgs {
    provider: String,
    chat_id: String,
    limit: Option<usize>,
    cursor: Option<String>,
    after: Option<String>,
}

impl<S: ChatService> Tools<S> {
    pub fn new(provider: impl Into<String>, service: S, config: Config) -> Tools<S> {
        Tools {
            provider: provider.into(),
            service,
            config: RefCell::new(config),
            unread: Unread::default(),
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn service(&self) -> &S {
        &self.service
    }

    pub fn config(&self) -> &RefCell<Config> {
        &self.config
    }

    pub fn unread(&self) -> &Unread {
        &self.unread
    }

    /// The tool definitions `tools/list` returns.
    pub fn definitions(&self) -> Vec<Value> {
        let provider = json!({"type": "string", "enum": self.config.borrow().providers()});
        let string = json!({"type": "string"});
        let chat = json!({"provider": provider, "chat_id": string});
        let limit = |default: usize| json!({"type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": default});
        let cursor = |description: &str| json!({"type": "string", "description": description});
        let read_only = json!({"readOnlyHint": true});
        let local = json!({
            "readOnlyHint": false, "destructiveHint": false,
            "idempotentHint": true, "openWorldHint": false,
        });
        let remote = json!({
            "readOnlyHint": false, "destructiveHint": false,
            "idempotentHint": false, "openWorldHint": true,
        });
        vec![
            tool(
                "list_chats",
                "List available chats with ids, titles, joined status, and unread counts. For 1:1 chats, title is usually the other person's number; if unsure which is theirs, ask them to text and see whose unread rises.",
                json!({"limit": limit(LIST_CHATS_LIMIT), "cursor": cursor("next_cursor from a previous list_chats call to fetch more.")}),
                &[],
                &read_only,
            ),
            tool(
                "join",
                "Subscribe this folder to a chat (required for send and react). Only future messages arrive; call history for earlier ones.",
                chat.clone(),
                &["provider", "chat_id"],
                &local,
            ),
            tool(
                "leave",
                "Stop delivering future messages from a chat to this session; you stay in the chat.",
                chat,
                &["provider", "chat_id"],
                &local,
            ),
            tool(
                "send",
                "Send Markdown text or local files to a joined chat; returns message_id. Bold, italic, strikethrough, headings, and :shake[text] (or big, small, nod, explode, ripple, bloom, jitter) render where supported.",
                json!({
                    "provider": provider, "chat_id": string,
                    "reply_to": {"type": "string", "description": "message_id in this chat to reply to."},
                    // Needing text or a file is checked when called: some
                    // agent tools refuse a schema with a top-level anyOf.
                    "text": {"type": "string", "description": "Required unless files are given."},
                    "files": {"type": "array", "items": string, "description": "Absolute paths of local files. Required unless text is given."},
                    "effect": {"type": "string", "enum": EFFECTS, "description": "iMessage-only screen or bubble effect; use sparingly."},
                }),
                &["provider", "chat_id"],
                &remote,
            ),
            tool(
                "react",
                "Add one emoji reaction to a message in a joined chat, or remove it when remove is true.",
                json!({
                    "provider": provider, "chat_id": string, "message_id": string,
                    "emoji": {"type": "string", "description": "Single Unicode emoji."}, "remove": {"type": "boolean", "default": false},
                }),
                &["provider", "chat_id", "message_id", "emoji"],
                &remote,
            ),
            tool(
                "history",
                "Read recent messages oldest first, with local file paths (or unavailable: true). In results, from is the sender, or \"me\" for this account.",
                json!({
                    "provider": provider, "chat_id": string, "limit": limit(HISTORY_LIMIT),
                    "cursor": cursor("next_cursor from a previous history call for older messages."),
                    "after": {"type": "string", "description": "A message_id: read the oldest messages newer than it instead, to poll for replies. Not with cursor."},
                }),
                &["provider", "chat_id"],
                &read_only,
            ),
        ]
    }

    /// Run the tool called `name`; `None` when there is no such tool.
    pub async fn call(&self, name: &str, args: &Value) -> Option<Result<Value, ToolError>> {
        let result = match name {
            "list_chats" => self.list_chats(args).await,
            "join" => self.set_joined(args, true),
            "leave" => self.set_joined(args, false),
            "send" => self.send(args).await,
            "react" => self.react(args).await,
            "history" => self.history(args).await,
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
        let config = self.config.borrow();
        let unread = self.unread.borrow();
        let chats: Vec<Value> = listing
            .items
            .iter()
            .map(|chat| {
                json!({
                    "provider": self.provider,
                    "chat_id": chat.id,
                    "title": chat.title,
                    "group": chat.group,
                    "joined": config.is_joined(&self.provider, &chat.id),
                    "unread": unread.get(&chat.id).copied().unwrap_or(0),
                })
            })
            .collect();
        Ok(with_cursor(json!({"chats": chats}), listing.next_cursor))
    }

    fn set_joined(&self, args: &Value, joined: bool) -> Result<Value, ToolError> {
        let args: ChatArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        let mut config = self.config.borrow_mut();
        if joined {
            config.join(&args.provider, &args.chat_id, &crate::config::now())?;
            self.unread.borrow_mut().remove(&args.chat_id);
        } else {
            config.leave(&args.provider, &args.chat_id)?;
        }
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "joined": joined}))
    }

    async fn send(&self, args: &Value) -> Result<Value, ToolError> {
        let args: SendArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        let text = args.text.as_deref().filter(|text| !text.is_empty());
        if text.is_none() && args.files.is_empty() {
            return Err(invalid("send needs text or at least one file."));
        }
        if let Some(path) = args.files.iter().find(|path| !path.is_absolute()) {
            return Err(invalid(format!(
                "{} is not an absolute path.",
                path.display()
            )));
        }
        let effect = args.effect.as_deref();
        if let Some(effect) = effect.filter(|effect| !EFFECTS.contains(effect)) {
            return Err(invalid(format!("{effect} is not an effect.")));
        }
        self.check_joined(&args.chat_id)?;
        let (reply_to, files) = (args.reply_to.as_deref(), &args.files);
        let sent = self
            .service
            .send(&args.chat_id, text, reply_to, files, effect);
        let message_id = sent.await.map_err(|error| match error.code {
            Code::OutcomeUnknown => {
                error.with_next("Check history to see whether it arrived before sending again.")
            }
            _ => error,
        })?;
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "message_id": message_id}))
    }

    async fn react(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ReactArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        if args.emoji.is_empty() {
            return Err(invalid("emoji is empty."));
        }
        self.check_joined(&args.chat_id)?;
        let reacted = self
            .service
            .react(&args.chat_id, &args.message_id, &args.emoji, args.remove);
        reacted.await.map_err(|error| match error.code {
            Code::OutcomeUnknown => {
                error.with_next("It may or may not have happened; don't repeat it blindly.")
            }
            _ => error,
        })?;
        Ok(json!({
            "provider": self.provider,
            "chat_id": args.chat_id,
            "message_id": args.message_id,
            "emoji": args.emoji,
            "removed": args.remove,
        }))
    }

    async fn history(&self, args: &Value) -> Result<Value, ToolError> {
        let args: HistoryArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        let page = page(args.limit, HISTORY_LIMIT, args.cursor)?;
        let result = |messages: Vec<Message>| {
            let messages: Vec<Value> = messages.iter().map(message_json).collect();
            json!({"provider": self.provider, "chat_id": args.chat_id, "messages": messages})
        };
        let Some(after) = &args.after else {
            let listing = self.service.history(&args.chat_id, page).await?;
            return Ok(with_cursor(result(listing.items), listing.next_cursor));
        };
        if page.cursor.is_some() {
            return Err(invalid("Give after or cursor, not both."));
        }
        let newer = self.service.history_after(&args.chat_id, after, page.limit);
        Ok(result(newer.await?))
    }

    /// Send and react act only in chats this folder has joined, so replies
    /// to them reach the agent.
    fn check_joined(&self, chat_id: &str) -> Result<(), ToolError> {
        if self.config.borrow().is_joined(&self.provider, chat_id) {
            Ok(())
        } else {
            Err(invalid(
                "Chat not joined. Call join to receive replies, then retry.",
            ))
        }
    }

    fn check_provider(&self, provider: &str) -> Result<(), ToolError> {
        if provider == self.provider {
            Ok(())
        } else {
            Err(invalid(format!(
                "Unknown provider {provider}; this session has {}.",
                self.provider
            )))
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
    T::deserialize(args).map_err(|error| invalid(format!("{error}.")))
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

fn message_json(message: &Message) -> Value {
    let files: Vec<Value> = message
        .files
        .iter()
        .map(|file| match file {
            Attachment::Downloaded(path) => json!({"path": path.display().to_string()}),
            Attachment::Unavailable => json!({"unavailable": true}),
        })
        .collect();
    let mut result = json!({
        "message_id": message.id,
        "from": message.from,
        "sent": message.sent,
        "text": message.text,
        "files": files,
    });
    if let Some(reply_to) = &message.reply_to {
        result["reply_to"] = json!(reply_to);
    }
    result
}
