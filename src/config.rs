//! `switchboard.toml`: the chat services this session uses and the chats it
//! has joined, one table per service:
//!
//! ```toml
//! [linq]
//! joined = ["chat-123", "chat-456"]
//! ```
//!
//! `join` and `leave` rewrite the file at once, so joins survive a restart.
//! Rewriting drops any comments in it, and any field switchboard doesn't use.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Code, ToolError};

pub const FILE_NAME: &str = "switchboard.toml";

/// The chat services switchboard can use.
const SUPPORTED_PROVIDERS: &[&str] = &["linq"];

#[derive(Debug)]
pub struct Config {
    path: PathBuf,
    /// Keyed by provider name, such as `"linq"`.
    providers: BTreeMap<String, Provider>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Provider {
    #[serde(default)]
    joined: Vec<String>,
}

impl Config {
    /// Read the config file at `path`.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
        let providers: BTreeMap<String, Provider> =
            toml::from_str(&text).map_err(|e| format!("can't parse {}: {e}", path.display()))?;
        if let Some(name) = providers
            .keys()
            .find(|name| !SUPPORTED_PROVIDERS.contains(&name.as_str()))
        {
            return Err(format!(
                "{}: [{name}] is not a supported chat service (supported: {})",
                path.display(),
                SUPPORTED_PROVIDERS.join(", ")
            ));
        }
        Ok(Config {
            path: path.to_owned(),
            providers,
        })
    }

    /// The configured providers, which are the values the tools' `provider`
    /// argument accepts.
    pub fn providers(&self) -> Vec<&str> {
        self.providers.keys().map(String::as_str).collect()
    }

    /// The chats joined on `provider`; none if it isn't configured.
    pub fn joined_chats(&self, provider: &str) -> &[String] {
        self.providers.get(provider).map_or(&[], |p| &p.joined)
    }

    pub fn is_joined(&self, provider: &str, chat_id: &str) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|p| p.joined.iter().any(|id| id == chat_id))
    }

    /// Join a chat and save. Joining a joined chat changes nothing.
    pub fn join(&mut self, provider: &str, chat_id: &str) -> Result<(), ToolError> {
        let mut joined = self.joined(provider)?.clone();
        if joined.iter().any(|id| id == chat_id) {
            return Ok(());
        }
        joined.push(chat_id.to_owned());
        self.save(provider, joined)
    }

    /// Leave a chat and save. Leaving a chat not joined changes nothing.
    pub fn leave(&mut self, provider: &str, chat_id: &str) -> Result<(), ToolError> {
        let mut joined = self.joined(provider)?.clone();
        let before = joined.len();
        joined.retain(|id| id != chat_id);
        if joined.len() == before {
            return Ok(());
        }
        self.save(provider, joined)
    }

    fn joined(&self, provider: &str) -> Result<&Vec<String>, ToolError> {
        let found = self.providers.get(provider).map(|p| &p.joined);
        found.ok_or_else(|| {
            ToolError::new(
                Code::InvalidArgument,
                format!("{provider} is not a provider in {FILE_NAME}."),
            )
        })
    }

    /// Save the file with `provider`'s joined chats replaced, then use the
    /// new state. A failed save leaves the state and the file as they were:
    /// the new text goes to a temporary file that then replaces the old one.
    fn save(&mut self, provider: &str, joined: Vec<String>) -> Result<(), ToolError> {
        let mut providers = self.providers.clone();
        providers.insert(provider.to_owned(), Provider { joined });
        let text = toml::to_string(&providers).expect("a map of string lists is valid TOML");
        let temp = self.path.with_extension("toml.tmp");
        let written = fs::write(&temp, text).and_then(|()| fs::rename(&temp, &self.path));
        written.map_err(|e| {
            ToolError::new(
                Code::OperationFailed,
                format!("Couldn't save {}: {e}.", self.path.display()),
            )
        })?;
        self.providers = providers;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder with a `switchboard.toml` holding `text`.
    fn config_file(test: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("switchboard-{test}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn providers_come_from_the_file() {
        let path = config_file("providers", "[linq]\n");
        let config = Config::load(&path).unwrap();
        assert_eq!(config.providers(), ["linq"]);
        assert!(!config.is_joined("linq", "chat-123"));
    }

    #[test]
    fn joins_survive_a_restart() {
        let path = config_file("restart", "[linq]\n");
        let mut config = Config::load(&path).unwrap();
        config.join("linq", "chat-123").unwrap();
        config.join("linq", "chat-456").unwrap();
        config.leave("linq", "chat-123").unwrap();

        let restarted = Config::load(&path).unwrap();
        assert!(!restarted.is_joined("linq", "chat-123"));
        assert!(restarted.is_joined("linq", "chat-456"));
    }

    #[test]
    fn join_and_leave_are_idempotent() {
        let path = config_file("idempotent", "[linq]\njoined = [\"chat-123\"]\n");
        let mut config = Config::load(&path).unwrap();
        config.join("linq", "chat-123").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[linq]\njoined = [\"chat-123\"]\n"
        );
        config.leave("linq", "chat-456").unwrap();
        config.leave("linq", "chat-123").unwrap();
        config.leave("linq", "chat-123").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "[linq]\njoined = []\n");
    }

    #[test]
    fn an_unconfigured_provider_is_an_invalid_argument() {
        let path = config_file("unknown", "[linq]\n");
        let mut config = Config::load(&path).unwrap();
        let error = config.join("slack", "chat-123").unwrap_err();
        assert_eq!(error.code, Code::InvalidArgument);
    }

    #[test]
    fn an_unsupported_provider_fails_to_load() {
        let path = config_file("unsupported", "[lniq]\n");
        let error = Config::load(&path).unwrap_err();
        assert!(
            error.contains("[lniq] is not a supported chat service"),
            "{error}"
        );
    }

    #[test]
    fn a_failed_save_changes_nothing() {
        let path = config_file("failed-save", "[linq]\n");
        let mut config = Config::load(&path).unwrap();
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
        let error = config.join("linq", "chat-123").unwrap_err();
        assert_eq!(error.code, Code::OperationFailed);
        assert!(!config.is_joined("linq", "chat-123"));
    }
}
