//! Linq messages, from history and from forwarded webhook events.
//!
//! Linq's message shapes have changed without notice (fields its docs call
//! required have arrived as null), so every field is read as optional and a
//! message is only dropped when it has no id or no time.

use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Unique within its chat.
    pub id: String,
    /// The sender's handle, or `"me"` for the connected account.
    pub from: String,
    /// When it was sent, as Linq's RFC 3339 timestamp.
    pub sent: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub files: Vec<RemoteFile>,
}

/// An attachment still on Linq's servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFile {
    pub url: String,
    pub filename: String,
}

/// A new message in a chat, from a `message.received` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Received {
    pub chat_id: String,
    pub message: Message,
}

/// Read the body of one event forwarded by `linq webhooks listen`. Returns
/// `None` for any other event type and for an event that can't be read.
pub fn parse_received(body: &[u8]) -> Option<Received> {
    #[derive(Deserialize)]
    struct Event {
        event_type: Option<String>,
        created_at: Option<String>,
        data: Option<Data>,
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

    let event: Event = serde_json::from_slice(body).ok()?;
    if event.event_type.as_deref() != Some("message.received") {
        return None;
    }
    let data = event.data?;
    let mut message = data.message;
    // Fall back to when the event was created if the message has no time.
    message.created_at = message.created_at.or(event.created_at);
    Some(Received {
        chat_id: data.chat?.id?,
        message: message.into_message()?,
    })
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
}

#[derive(Deserialize)]
struct ReplyTo {
    message_id: Option<String>,
}

impl LinqMessage {
    pub(super) fn into_message(self) -> Option<Message> {
        let sender = self.from_handle.unwrap_or_default();
        let from = if self.is_from_me.or(sender.is_me) == Some(true) {
            "me".to_string()
        } else {
            sender.handle.unwrap_or_else(|| "unknown".to_string())
        };

        let mut text = Vec::new();
        let mut files = Vec::new();
        for part in self.parts.into_iter().flatten() {
            match (part.kind.as_deref(), part.value, part.url) {
                (Some("text" | "link"), Some(value), _) => text.push(value),
                (Some("media"), _, Some(url)) => files.push(RemoteFile {
                    url,
                    filename: part.filename.unwrap_or_default(),
                }),
                _ => {}
            }
        }

        Some(Message {
            id: self.id?,
            from,
            sent: self.sent_at.or(self.created_at)?,
            text: text.join("\n"),
            reply_to: self.reply_to.and_then(|reply_to| reply_to.message_id),
            files,
        })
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

    #[test]
    fn a_received_message_is_read() {
        let received = parse(&received_event()).unwrap();

        assert_eq!(
            received,
            Received {
                chat_id: "chat-123".into(),
                message: Message {
                    id: "msg-456".into(),
                    from: "+15555550100".into(),
                    sent: "2026-12-04T18:02:11Z".into(),
                    text: "Can you send me the slides?".into(),
                    reply_to: Some("msg-100".into()),
                    files: vec![RemoteFile {
                        url: "https://cdn.example.com/photo.jpg".into(),
                        filename: "photo.jpg".into(),
                    }],
                },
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

        let message = parse(&event).unwrap().message;

        assert_eq!(message.text, "");
        assert_eq!(message.files, []);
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

        let received = parse(&event).unwrap();

        assert_eq!(received.chat_id, "chat-123");
        assert_eq!(received.message.from, "unknown");
    }

    #[test]
    fn unknown_part_types_are_skipped() {
        let mut event = received_event();
        event["data"]["parts"] = json!([
            {"type": "imessage_app", "url": "https://example.com/app"},
            {"type": "text", "value": "hello"},
        ]);

        let message = parse(&event).unwrap().message;

        assert_eq!(message.text, "hello");
        assert_eq!(message.files, []);
    }

    #[test]
    fn events_that_cant_be_used_are_skipped() {
        let mut other_type = received_event();
        other_type["event_type"] = json!("message.sent");
        let mut no_chat = received_event();
        no_chat["data"]["chat"] = Value::Null;
        let mut no_id = received_event();
        no_id["data"]["id"] = Value::Null;
        let mut wrong_shape = received_event();
        wrong_shape["data"]["parts"] = json!("not a list");

        assert_eq!(parse(&other_type), None);
        assert_eq!(parse(&no_chat), None);
        assert_eq!(parse(&no_id), None);
        assert_eq!(parse(&wrong_shape), None);
        assert_eq!(parse_received(b"not json"), None);
    }
}
