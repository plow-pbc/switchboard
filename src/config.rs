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

#[derive(Debug)]
pub struct Config {
    path: PathBuf,
    /// Keyed by provider name, such as `"linq"`.
    providers: BTreeMap<String, Provider>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Provider {
    #[serde(default)]
    joined: Vec<String>,
}

impl Config {
    /// Read the config file at `path`.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
        let providers =
            toml::from_str(&text).map_err(|e| format!("can't parse {}: {e}", path.display()))?;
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

    pub fn is_joined(&self, provider: &str, chat_id: &str) -> bool {
        self.providers
            .get(provider)
            .is_some_and(|p| p.joined.iter().any(|id| id == chat_id))
    }

    /// Join a chat and save. Joining a joined chat changes nothing.
    pub fn join(&mut self, provider: &str, chat_id: &str) -> Result<(), ToolError> {
        let joined = &mut self.provider(provider)?.joined;
        if joined.iter().any(|id| id == chat_id) {
            return Ok(());
        }
        joined.push(chat_id.to_owned());
        self.save()
    }

    /// Leave a chat and save. Leaving a chat not joined changes nothing.
    pub fn leave(&mut self, provider: &str, chat_id: &str) -> Result<(), ToolError> {
        let joined = &mut self.provider(provider)?.joined;
        let before = joined.len();
        joined.retain(|id| id != chat_id);
        if joined.len() == before {
            return Ok(());
        }
        self.save()
    }

    fn provider(&mut self, name: &str) -> Result<&mut Provider, ToolError> {
        self.providers.get_mut(name).ok_or_else(|| {
            ToolError::new(
                Code::InvalidArgument,
                format!("{name} is not a provider in {FILE_NAME}."),
            )
        })
    }

    fn save(&self) -> Result<(), ToolError> {
        let text = toml::to_string(&self.providers).expect("a map of string lists is valid TOML");
        fs::write(&self.path, text).map_err(|e| {
            ToolError::new(
                Code::OperationFailed,
                format!("Couldn't save {}: {e}.", self.path.display()),
            )
        })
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
}
