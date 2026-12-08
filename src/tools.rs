//! The six tools the agent calls, the same for every chat service.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::config::{self, Config};
use crate::error::{Code, ToolError};
use crate::provider::{Attachment, Message, Page, Provider, instant};

/// The most items one page of a list may ask for.
const MAX_LIMIT: usize = 100;
const LIST_CHATS_LIMIT: usize = 50;
const HISTORY_LIMIT: usize = 20;

/// The chats the folder has joined, saved in its `switchboard.toml` for
/// every session there, and when each counts from in this session.
pub struct Joined {
    path: PathBuf,
    provider: String,
    /// When this session started, which the chats saved then count from.
    started: String,
    /// The saved chats, each caught up, by when each counts from.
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
    /// counts at once. Chats no longer saved are no longer caught up; one
    /// another session saved counts from when the file last changed, no
    /// earlier than that join, so nothing from before it comes.
    pub fn saved(&self) -> Vec<String> {
        let saved = config::joined(&self.path, &self.provider);
        let mut since = self.since.borrow_mut();
        since.retain(|id, _| saved.contains(id));
        for id in &saved {
            if !since.contains_key(id) {
                let changed = config::modified(&self.path);
                let changed = changed.filter(|at| instant(at) > instant(&self.started));
                since.insert(id.clone(), changed.unwrap_or_else(|| self.started.clone()));
            }
        }
        saved
    }

    /// When a chat's messages count from; `None` for a chat not saved.
    pub fn since(&self, chat_id: &str) -> Option<String> {
        self.saved();
        self.since.borrow().get(chat_id).cloned()
    }

    /// Every chat saved in the file.
    pub fn to_catch_up(&self) -> Vec<String> {
        self.saved();
        self.since.borrow().keys().cloned().collect()
    }

    /// Save a join made at `at`, which the chat counts from unless it is
    /// saved already.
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

/// What a session that doesn't receive tells its agent, in its instructions
/// and in each join's result (which Pi, dropping instructions, keeps).
pub const ELSEWHERE: &str = "Another switchboard session in this folder receives its chats' messages, so none arrive in this session: read them with history.";

/// The tools of one switchboard session, acting on one chat service.
pub struct Tools<S> {
    /// The service's name as the agent sees it, such as `"linq"`.
    provider: String,
    service: S,
    /// The configured providers, from `switchboard.toml`.
    config: Config,
    joined: Joined,
    /// Whether another process in the folder receives its messages, so this
    /// session gets none.
    elsewhere: bool,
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
            elsewhere: false,
        }
    }

    /// The same tools, in a session that gets no messages if `elsewhere`
    /// another process in the folder receives them.
    pub fn receiving_elsewhere(self, elsewhere: bool) -> Tools<S> {
        Tools { elsewhere, ..self }
    }

    pub fn received_elsewhere(&self) -> bool {
        self.elsewhere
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
                "history",
                "Read recent messages oldest first, with local file paths (or unavailable: true). In results, from is the sender, or \"me\" for this account.",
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
        let mut joined =
            json!({"provider": self.provider, "chat_id": args.chat_id, "joined": true});
        if self.elsewhere {
            joined["note"] = json!(ELSEWHERE);
        }
        Ok(joined)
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
