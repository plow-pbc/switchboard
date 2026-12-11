//! The seven tools the agent calls, the same for every chat service.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{self, Config};
use crate::error::{Code, ToolError};
use crate::provider::{Attachment, Message, Page, Provider};

/// The most items one page of a list may ask for.
const MAX_LIMIT: usize = 100;
const LIST_CHATS_LIMIT: usize = 50;
const HISTORY_LIMIT: usize = 20;

/// The chats the folder has joined, saved in its `switchboard.toml` for
/// every session there, and when each counts from in this session.
pub struct Joined {
    path: PathBuf,
    provider: String,
    /// When this session started, which chats saved since, by another
    /// session, count from.
    started: String,
    /// The chats this session catches up, by when each counts from: those
    /// saved when it started, and those it joined.
    since: RefCell<BTreeMap<String, String>>,
}

impl Joined {
    pub fn new(path: &Path, provider: &str, started: &str) -> Joined {
        let saved = config::joined(path, provider).into_iter();
        let since = saved.map(|id| (id, started.to_owned())).collect();
        Joined {
            path: path.to_owned(),
            provider: provider.to_owned(),
            started: started.to_owned(),
            since: RefCell::new(since),
        }
    }

    /// The saved chats, read afresh, so another session's join or leave
    /// counts at once. Chats no longer saved are no longer caught up.
    pub fn saved(&self) -> Vec<String> {
        let saved = config::joined(&self.path, &self.provider);
        self.since.borrow_mut().retain(|id, _| saved.contains(id));
        saved
    }

    /// When a chat's messages count from; `None` for a chat not saved.
    pub fn since(&self, chat_id: &str) -> Option<String> {
        if !self.saved().iter().any(|id| id == chat_id) {
            return None;
        }
        let since = self.since.borrow().get(chat_id).cloned();
        Some(since.unwrap_or_else(|| self.started.clone()))
    }

    /// The chats still saved in the file that this session started with or
    /// joined itself; a chat another session saved is delivered as it
    /// arrives but not caught up.
    pub fn to_catch_up(&self) -> Vec<String> {
        self.saved();
        self.since.borrow().keys().cloned().collect()
    }

    /// Save a join made at `at`, which the chat counts from unless this
    /// session already catches it up.
    pub fn join(&self, chat_id: &str, at: &str) -> Result<(), ToolError> {
        self.saved();
        let since = self.since.borrow().get(chat_id).cloned();
        let since = since.unwrap_or_else(|| at.to_owned());
        config::save_joined(&self.path, &self.provider, chat_id, true)?;
        self.since.borrow_mut().insert(chat_id.to_owned(), since);
        Ok(())
    }

    pub fn leave(&self, chat_id: &str) -> Result<(), ToolError> {
        config::save_joined(&self.path, &self.provider, chat_id, false)?;
        self.since.borrow_mut().remove(chat_id);
        Ok(())
    }
}

/// The tools of one switchboard session, acting on one chat service.
pub struct Tools<S> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: S,
    /// The configured providers, from `switchboard.toml`.
    config: Config,
    joined: Joined,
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

impl<S: Provider> Tools<S> {
    pub fn new(provider: impl Into<String>, service: S, config: Config) -> Tools<S> {
        let provider = provider.into();
        let joined = Joined::new(config.path(), &provider, &config::now());
        Tools {
            provider,
            service,
            config,
            joined,
        }
    }

    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn service(&self) -> &S {
        &self.service
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn joined(&self) -> &Joined {
        &self.joined
    }

    /// The tool definitions `tools/list` returns.
    pub fn definitions(&self) -> Vec<Value> {
        // Only the provider this session serves, and none if it isn't set up.
        let served = self.config.providers().contains(&self.provider());
        let providers: &[&str] = if served { &[&self.provider] } else { &[] };
        let provider = json!({"type": "string", "enum": providers});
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
                "List chats with ids, titles, and whether this folder has joined them. For 1:1 chats, title is usually the other person's number.",
                json!({"limit": limit(LIST_CHATS_LIMIT), "cursor": cursor("next_cursor from a previous list_chats call to fetch more.")}),
                &[],
                &read_only,
            ),
            tool(
                "join",
                "Save a chat in this folder's switchboard.toml so sessions here receive its future messages. Join only chats your instructions or the user name. Only newer messages arrive; call history for earlier ones.",
                chat.clone(),
                &["provider", "chat_id"],
                &local,
            ),
            tool(
                "leave",
                "Remove a chat from this folder's switchboard.toml so sessions here stop receiving messages from it; you stay in the chat.",
                chat,
                &["provider", "chat_id"],
                &local,
            ),
            tool(
                "send",
                "Send Markdown text or local files to a chat (does not join it; call join to receive replies); returns message_id. Bold, italic, strikethrough, headings, and :shake[text] (or big, small, nod, explode, ripple, bloom, jitter) render where supported.",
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
                "Add one emoji reaction to a message (does not join the chat), or remove it when remove is true.",
                json!({
                    "provider": provider, "chat_id": string, "message_id": string,
                    "emoji": {"type": "string", "description": "Single Unicode emoji."}, "remove": {"type": "boolean", "default": false},
                }),
                &["provider", "chat_id", "message_id", "emoji"],
                &remote,
            ),
            tool(
                "typing",
                "Show a typing indicator in a chat once (Linq only); sending or reacting there clears it. Call it when about to reply, and again if still working after about a minute; never for a reaction-only response or when staying silent.",
                json!({"provider": provider, "chat_id": string}),
                &["provider", "chat_id"],
                &remote,
            ),
            tool(
                "history",
                "Read recent messages oldest first, with local file paths (or unavailable: true) and reactions (\"emoji from\"). In results, from is the sender, or \"me\" for this account.",
                json!({
                    "provider": provider, "chat_id": string, "limit": limit(HISTORY_LIMIT),
                    "cursor": cursor("next_cursor from a previous history call for older messages."),
                    "after": {"type": "string", "description": "Read the oldest messages newer than this message_id to poll for replies. Not with cursor."},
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
            "join" => self.join(args).await,
            "leave" => self.leave(args),
            "send" => self.send(args).await,
            "react" => self.react(args).await,
            "typing" => self.typing(args).await,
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
        let joined = self.joined.saved();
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
                })
            })
            .collect();
        Ok(with_cursor(json!({"chats": chats}), listing.next_cursor))
    }

    async fn join(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ChatArgs = parse(args)?;
        self.check_configured(&args.provider)?;
        // From before the listener starts, so a catch-up finds what was sent
        // while it started.
        let at = config::now();
        self.service.listen().await?;
        self.joined.join(&args.chat_id, &at)?;
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "joined": true}))
    }

    fn leave(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ChatArgs = parse(args)?;
        self.check_configured(&args.provider)?;
        self.joined.leave(&args.chat_id)?;
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "joined": false}))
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
        self.stop_typing(&args.chat_id).await;
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "message_id": message_id}))
    }

    async fn react(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ReactArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        if args.emoji.is_empty() {
            return Err(invalid("emoji is empty."));
        }
        let reacted = self
            .service
            .react(&args.chat_id, &args.message_id, &args.emoji, args.remove);
        reacted.await.map_err(|error| match error.code {
            Code::OutcomeUnknown => {
                error.with_next("It may or may not have happened; don't repeat it blindly.")
            }
            _ => error,
        })?;
        self.stop_typing(&args.chat_id).await;
        Ok(json!({
            "provider": self.provider,
            "chat_id": args.chat_id,
            "message_id": args.message_id,
            "emoji": args.emoji,
            "removed": args.remove,
        }))
    }

    async fn typing(&self, args: &Value) -> Result<Value, ToolError> {
        let args: ChatArgs = parse(args)?;
        self.check_provider(&args.provider)?;
        self.service.typing(&args.chat_id, true).await?;
        Ok(json!({"provider": self.provider, "chat_id": args.chat_id, "typing": true}))
    }

    /// Clear the chat's typing indicator, now that a reply or reaction is
    /// out; failing only logs, as what was sent is sent.
    async fn stop_typing(&self, chat_id: &str) {
        if let Err(error) = self.service.typing(chat_id, false).await {
            eprintln!("switchboard: can't stop typing: {}", error.message);
        }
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
            return Err(invalid("Pass after or cursor, not both."));
        }
        let newer = self.service.history_after(&args.chat_id, after, page.limit);
        Ok(result(newer.await?))
    }

    /// Joining needs the provider set up in `switchboard.toml`.
    fn check_configured(&self, provider: &str) -> Result<(), ToolError> {
        self.check_provider(provider)?;
        if self.config.providers().contains(&provider) {
            Ok(())
        } else {
            Err(invalid(format!(
                "{provider} is not a provider in {}.",
                config::FILE_NAME
            )))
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
    let mut tool = json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": annotations,
    });
    // Claude Code defers MCP tools until searched for, and an agent never
    // searches for typing; these two load upfront so it sees them together.
    if matches!(name, "send" | "typing") {
        tool["_meta"] = json!({"anthropic/alwaysLoad": true});
    }
    tool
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
    if !message.reactions.is_empty() {
        let reactions = message.reactions.iter();
        let reactions: Vec<String> = reactions
            .map(|r| format!("{} {}", r.emoji, r.from))
            .collect();
        result["reactions"] = json!(reactions);
    }
    result
}
