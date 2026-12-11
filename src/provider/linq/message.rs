//! Linq messages, from history and from forwarded webhook events.
//!
//! Linq's message shapes have changed without notice (fields its docs call
//! required have arrived as null), so every field is read as optional and a
//! message is only dropped when it has no id or no time.

use serde::Deserialize;
use serde_json::Value;

use crate::provider::{Message, Reaction};

/// An attachment still on Linq's servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFile {
    pub url: String,
    pub filename: String,
}

/// Something new in a chat, from a webhook event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// From `message.received`. Its attachments are still on Linq's
    /// servers, so `message.files` is empty.
    Message {
        chat_id: String,
        message: Message,
        files: Vec<RemoteFile>,
    },
    /// From `reaction.added`: a reaction left on message `message_id`.
    Reaction {
        chat_id: String,
        id: String,
        sent: String,
        reaction: Reaction,
        message_id: String,
    },
}

/// Linq's tapback types and the emoji each shows as.
pub(super) const TAPBACKS: [(&str, &str); 6] = [
    ("love", "❤️"),
    ("like", "👍"),
    ("dislike", "👎"),
    ("laugh", "😂"),
    ("emphasize", "‼️"),
    ("question", "❓"),
];

/// Read the body of one event forwarded by `linq webhooks listen`. Returns
/// `None` for any other event type and for an event that can't be read.
pub fn parse_received(body: &[u8]) -> Option<Received> {
    #[derive(Deserialize)]
    struct Event {
        event_type: Option<String>,
        event_id: Option<String>,
        created_at: Option<String>,
        data: Option<Value>,
    }
    #[derive(Deserialize)]
    struct Data {
        chat: Option<ChatRef>,
        #[serde(flatten)]
        message: LinqMessage,
    }
    #[derive(Deserialize)]
    struct ChatRef {
        id: Option<String>,
    }
    #[derive(Deserialize)]
    struct ReactionData {
        chat_id: Option<String>,
        message_id: Option<String>,
        reacted_at: Option<String>,
        is_from_me: Option<bool>,
        from_handle: Option<Handle>,
        reaction_type: Option<String>,
        custom_emoji: Option<String>,
        part_index: Option<u64>,
    }

    let event: Event = serde_json::from_slice(body).ok()?;
    match event.event_type.as_deref()? {
        "message.received" => {
            let data: Data = serde_json::from_value(event.data?).ok()?;
            let mut message = data.message;
            // Fall back to when the event was created if the message has no time.
            message.created_at = message.created_at.or(event.created_at);
            let (message, files) = message.into_message()?;
            Some(Received::Message {
                chat_id: data.chat?.id?,
                message,
                files,
            })
        }
        "reaction.added" => {
            let data: ReactionData = serde_json::from_value(event.data?).ok()?;
            // Only the first part of a message is addressed, as in `react`.
            if data.part_index.unwrap_or(0) != 0 {
                return None;
            }
            Some(Received::Reaction {
                chat_id: data.chat_id?,
                id: event.event_id?,
                sent: data.reacted_at.or(event.created_at)?,
                reaction: Reaction {
                    emoji: emoji(&data.reaction_type?, data.custom_emoji)?,
                    from: sender(data.is_from_me, data.from_handle),
                },
                message_id: data.message_id?,
            })
        }
        _ => None,
    }
}

/// The emoji a reaction of Linq type `kind` shows as: a tapback's, else its
/// custom emoji, else `?` (an image). `None` for a sticker.
fn emoji(kind: &str, custom_emoji: Option<String>) -> Option<String> {
    if kind == "sticker" {
        return None;
    }
    let tapback = TAPBACKS.iter().find(|(tapback, _)| *tapback == kind);
    let emoji = tapback.map(|(_, emoji)| emoji.to_string()).or(custom_emoji);
    Some(emoji.unwrap_or_else(|| "?".to_string()))
}

/// `"me"` for the connected account, else the handle.
fn sender(is_from_me: Option<bool>, handle: Option<Handle>) -> String {
    let handle = handle.unwrap_or_default();
    if is_from_me.or(handle.is_me) == Some(true) {
        "me".to_string()
    } else {
        handle.handle.unwrap_or_else(|| "unknown".to_string())
    }
}

/// A message as Linq sends it, in history and in events.
#[derive(Deserialize)]
pub(super) struct LinqMessage {
    id: Option<String>,
    is_from_me: Option<bool>,
    // History calls the sender `from_handle`; events call it `sender_handle`.
    #[serde(alias = "sender_handle")]
    from_handle: Option<Handle>,
    parts: Option<Vec<Part>>,
    reply_to: Option<ReplyTo>,
    sent_at: Option<String>,
    created_at: Option<String>,
}

#[derive(Default, Deserialize)]
pub(super) struct Handle {
    pub(super) handle: Option<String>,
    pub(super) is_me: Option<bool>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "type")]
    kind: Option<String>,
    value: Option<String>,
    url: Option<String>,
    filename: Option<String>,
    reactions: Option<Vec<PartReaction>>,
}

#[derive(Deserialize)]
struct PartReaction {
    #[serde(rename = "type")]
    kind: Option<String>,
    custom_emoji: Option<String>,
    is_me: Option<bool>,
    handle: Option<Handle>,
}

#[derive(Deserialize)]
struct ReplyTo {
    message_id: Option<String>,
}

impl LinqMessage {
    /// The message, with no files yet, and its attachments still on Linq's
    /// servers for the caller to download.
    pub(super) fn into_message(self) -> Option<(Message, Vec<RemoteFile>)> {
        let mut text = Vec::new();
        let mut files = Vec::new();
        let mut reactions = Vec::new();
        for part in self.parts.into_iter().flatten() {
            for reaction in part.reactions.into_iter().flatten() {
                let kind = reaction.kind.as_deref();
                if let Some(emoji) = kind.and_then(|kind| emoji(kind, reaction.custom_emoji)) {
                    let from = sender(reaction.is_me, reaction.handle);
                    reactions.push(Reaction { emoji, from });
                }
            }
            match (part.kind.as_deref(), part.value, part.url) {
                (Some("text" | "link"), Some(value), _) => text.push(value),
                (Some("media"), _, Some(url)) => files.push(RemoteFile {
                    url,
                    filename: part.filename.unwrap_or_default(),
                }),
                _ => {}
            }
        }

        let message = Message {
            id: self.id?,
            from: sender(self.is_from_me, self.from_handle),
            sent: self.sent_at.or(self.created_at)?,
            text: text.join("\n"),
            reply_to: self.reply_to.and_then(|reply_to| reply_to.message_id),
            files: Vec::new(),
            reactions,
        };
        Some((message, files))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// A `message.received` event in the shape Linq forwards, with fake values.
    fn received_event() -> Value {
        json!({
            "api_version": "v3",
            "event_type": "message.received",
            "event_id": "event-123",
            "created_at": "2026-12-04T18:02:12.345Z",
            "trace_id": "trace-123",
            "partner_id": "partner-123",
            "webhook_version": "2026-02-03",
            "data": {
                "id": "msg-456",
                "chat": {
                    "id": "chat-123",
                    "is_group": false,
                    "health_status": {"status": "HEALTHY", "doc_url": "https://example.com", "updated_at": "2026-12-04T18:00:00Z"},
                    "owner_handle": {"id": "handle-1", "handle": "+15555550199", "is_me": true, "service": "iMessage"},
                },
                "direction": "inbound",
                "sender_handle": {"id": "handle-2", "handle": "+15555550100", "is_me": false, "service": "iMessage", "left_at": null},
                "parts": [
                    {"type": "text", "value": "Can you send me the slides?", "text_decorations": null, "mentions": null},
                    {"type": "media", "id": "att-1", "url": "https://cdn.example.com/photo.jpg", "filename": "photo.jpg", "mime_type": "image/jpeg", "size_bytes": 10},
                ],
                "reply_to": {"message_id": "msg-100", "part_index": 0},
                "sent_at": "2026-12-04T18:02:11Z",
                "service": "iMessage",
                "effect": null,
                "delivered_at": null,
                "read_at": null,
                "idempotency_key": null,
            },
        })
    }

    fn parse(event: &Value) -> Option<Received> {
        parse_received(event.to_string().as_bytes())
    }

    fn message_of(event: &Value) -> (String, Message, Vec<RemoteFile>) {
        match parse(event) {
            Some(Received::Message {
                chat_id,
                message,
                files,
            }) => (chat_id, message, files),
            other => panic!("not a message: {other:?}"),
        }
    }

    #[test]
    fn a_received_message_is_read() {
        let received = parse(&received_event()).unwrap();

        assert_eq!(
            received,
            Received::Message {
                chat_id: "chat-123".into(),
                message: Message {
                    id: "msg-456".into(),
                    from: "+15555550100".into(),
                    sent: "2026-12-04T18:02:11Z".into(),
                    text: "Can you send me the slides?".into(),
                    reply_to: Some("msg-100".into()),
                    files: vec![],
                    reactions: vec![],
                },
                files: vec![RemoteFile {
                    url: "https://cdn.example.com/photo.jpg".into(),
                    filename: "photo.jpg".into(),
                }],
            }
        );
    }

    #[test]
    fn null_fields_are_tolerated() {
        let mut event = received_event();
        let data = &mut event["data"];
        data["parts"] = Value::Null;
        data["reply_to"] = Value::Null;
        data["sender_handle"]["handle"] = Value::Null;
        data["sent_at"] = Value::Null;

        let (_, message, files) = message_of(&event);

        assert_eq!(message.text, "");
        assert_eq!(files, []);
        assert_eq!(message.reply_to, None);
        assert_eq!(message.from, "unknown");
        assert_eq!(message.sent, "2026-12-04T18:02:12.345Z");
    }

    #[test]
    fn missing_fields_are_tolerated() {
        let event = json!({
            "event_type": "message.received",
            "data": {"id": "msg-456", "chat": {"id": "chat-123"}, "sent_at": "2026-12-04T18:02:11Z"},
        });

        let (chat_id, message, _) = message_of(&event);

        assert_eq!(chat_id, "chat-123");
        assert_eq!(message.from, "unknown");
    }

    #[test]
    fn unknown_part_types_are_skipped() {
        let mut event = received_event();
        event["data"]["parts"] = json!([
            {"type": "imessage_app", "url": "https://example.com/app"},
            {"type": "text", "value": "hello"},
        ]);

        let (_, message, files) = message_of(&event);

        assert_eq!(message.text, "hello");
        assert_eq!(files, []);
    }

    #[test]
    fn events_that_cant_be_used_are_skipped() {
        for (field, value) in [
            ("/event_type", json!("message.sent")),
            ("/data/chat", Value::Null),
            ("/data/id", Value::Null),
            ("/data/parts", json!("not a list")),
        ] {
            let mut event = received_event();
            *event.pointer_mut(field).unwrap() = value;
            assert_eq!(parse(&event), None, "changed {field}");
        }
        assert_eq!(parse_received(b"not json"), None);
    }

    /// A `reaction.added` event in the shape Linq's docs give, with fake values.
    fn reaction_event(kind: &str, custom_emoji: Option<&str>) -> Value {
        json!({
            "event_type": "reaction.added",
            "event_id": "event-789",
            "created_at": "2026-12-04T18:05:00.500Z",
            "data": {
                "chat_id": "chat-123",
                "message_id": "msg-456",
                "part_index": 0,
                "reaction_id": "reaction-1",
                "reaction_type": kind,
                "custom_emoji": custom_emoji,
                "is_from_me": false,
                "from_handle": {"handle": "+15555550100", "is_me": false},
                "reacted_at": "2026-12-04T18:05:00Z",
                "sticker": null,
            },
        })
    }

    #[test]
    fn an_added_reaction_is_read_with_its_emoji() {
        let reaction = |emoji: &str| Received::Reaction {
            chat_id: "chat-123".into(),
            id: "event-789".into(),
            sent: "2026-12-04T18:05:00Z".into(),
            reaction: Reaction {
                emoji: emoji.into(),
                from: "+15555550100".into(),
            },
            message_id: "msg-456".into(),
        };
        assert_eq!(parse(&reaction_event("like", None)), Some(reaction("👍")));
        assert_eq!(
            parse(&reaction_event("emphasize", None)),
            Some(reaction("‼️"))
        );
        assert_eq!(
            parse(&reaction_event("custom", Some("🙌"))),
            Some(reaction("🙌"))
        );

        let mut mine = reaction_event("love", None);
        mine["data"]["is_from_me"] = json!(true);
        let Some(Received::Reaction { reaction, .. }) = parse(&mine) else {
            panic!("not a reaction");
        };
        assert_eq!(reaction.from, "me");
    }

    #[test]
    fn an_image_is_a_question_mark_and_removals_stickers_and_later_parts_are_skipped() {
        let Some(Received::Reaction { reaction, .. }) = parse(&reaction_event("custom", None))
        else {
            panic!("not a reaction");
        };
        assert_eq!(reaction.emoji, "?");

        let mut removed = reaction_event("love", None);
        removed["event_type"] = json!("reaction.removed");
        let mut later_part = reaction_event("love", None);
        later_part["data"]["part_index"] = json!(1);
        for event in [removed, reaction_event("sticker", None), later_part] {
            assert_eq!(parse(&event), None, "{event}");
        }
    }

    #[test]
    fn a_messages_reactions_are_read_from_its_parts() {
        let mut event = received_event();
        event["data"]["parts"][0]["reactions"] = json!([
            {"id": "r-1", "type": "love", "custom_emoji": null, "is_me": false, "handle": {"handle": "+15555550100"}},
            {"id": "r-2", "type": "custom", "custom_emoji": "🙌", "is_me": true, "handle": {"handle": "+15555550199"}},
            {"id": "r-3", "type": "sticker", "custom_emoji": null, "is_me": false, "handle": {"handle": "+15555550100"}},
        ]);

        let (_, message, _) = message_of(&event);

        let reaction = |emoji: &str, from: &str| Reaction {
            emoji: emoji.into(),
            from: from.into(),
        };
        assert_eq!(
            message.reactions,
            [reaction("❤️", "+15555550100"), reaction("🙌", "me")]
        );
    }
}
