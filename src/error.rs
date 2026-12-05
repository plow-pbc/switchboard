use serde_json::{Value, json};

/// Why a tool call failed, in the shape the agent sees:
/// `{error: {code, message, next?}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: Code,
    /// One sentence saying what went wrong.
    pub message: String,
    /// What the agent can do about it, when there is something.
    pub next: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    InvalidArgument,
    NotFound,
    NotSupported,
    OperationFailed,
    /// The service may or may not have carried out the action.
    OutcomeUnknown,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Code::InvalidArgument => "invalid_argument",
            Code::NotFound => "not_found",
            Code::NotSupported => "not_supported",
            Code::OperationFailed => "operation_failed",
            Code::OutcomeUnknown => "outcome_unknown",
        }
    }
}

impl ToolError {
    pub fn new(code: Code, message: impl Into<String>) -> ToolError {
        ToolError {
            code,
            message: message.into(),
            next: None,
        }
    }

    pub fn with_next(mut self, next: impl Into<String>) -> ToolError {
        self.next = Some(next.into());
        self
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({"code": self.code.as_str(), "message": self.message});
        if let Some(next) = &self.next {
            error["next"] = json!(next);
        }
        json!({ "error": error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_appears_only_when_set() {
        let plain = ToolError::new(Code::NotFound, "No such chat.");
        assert_eq!(
            plain.to_json(),
            json!({"error": {"code": "not_found", "message": "No such chat."}})
        );
        let with_next = plain.with_next("Use list_chats.");
        assert_eq!(with_next.to_json()["error"]["next"], "Use list_chats.");
    }
}
