//! `switchboard.toml`: whether this folder uses switchboard, and with which
//! chat services, one table per service:
//!
//! ```toml
//! [linq]
//! ```
//!
//! Anything inside a table, such as the chat lists older versions saved, is
//! ignored. Which chats a session receives is up to the session: see `join`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const FILE_NAME: &str = "switchboard.toml";

/// The chat services switchboard can use.
const SUPPORTED_PROVIDERS: &[&str] = &["linq"];

#[derive(Debug)]
pub struct Config {
    /// Provider names, such as `"linq"`, in order.
    providers: Vec<String>,
}

impl Config {
    /// Read the config file at `path`. No file means no chat services.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("can't read {}: {e}", path.display())),
        };
        let table: toml::Table =
            toml::from_str(&text).map_err(|e| format!("can't parse {}: {e}", path.display()))?;
        if let Some(name) = table
            .keys()
            .find(|name| !SUPPORTED_PROVIDERS.contains(&name.as_str()))
        {
            return Err(format!(
                "{}: [{name}] is not a supported chat service (supported: {})",
                path.display(),
                SUPPORTED_PROVIDERS.join(", ")
            ));
        }
        if let Some(name) = table
            .iter()
            .find_map(|(name, value)| (!value.is_table()).then_some(name))
        {
            return Err(format!(
                "{}: {name} must be a table, written [{name}]",
                path.display()
            ));
        }
        Ok(Config {
            providers: table.into_iter().map(|(name, _)| name).collect(),
        })
    }

    /// The configured providers, which are the values the tools' `provider`
    /// argument accepts.
    pub fn providers(&self) -> Vec<&str> {
        self.providers.iter().map(String::as_str).collect()
    }
}

/// The current time as an RFC 3339 timestamp in UTC, such as
/// `2026-12-04T18:02:11.25Z`: the form chat services stamp messages with.
pub fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("a UTC time formats as RFC 3339")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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
    }

    #[test]
    fn chats_saved_by_older_versions_are_ignored() {
        let old = "[linq]\njoined = [\"chat-123\"]\n\n[linq.joined_at]\nchat-123 = \"2026-12-04T18:00:00Z\"\n";
        let path = config_file("old-chats", old);
        let config = Config::load(&path).unwrap();
        assert_eq!(config.providers(), ["linq"]);
    }

    #[test]
    fn no_file_means_no_providers() {
        let path = config_file("no-file", "").with_file_name("missing.toml");
        let config = Config::load(&path).unwrap();
        assert!(config.providers().is_empty());
        assert!(!path.exists());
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
    fn a_provider_that_is_not_a_table_fails_to_load() {
        let path = config_file("not-a-table", "linq = false\n");
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("linq must be a table"), "{error}");
    }

    #[test]
    fn now_orders_two_instants_in_the_same_second() {
        let first = now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = now();
        assert!(first.ends_with('Z'), "{first}");
        let (first, second) = (crate::chat::instant(&first), crate::chat::instant(&second));
        assert!(first < second, "{first} then {second}");
    }
}
