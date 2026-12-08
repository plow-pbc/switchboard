//! `switchboard.toml`: whether this folder uses switchboard, and with which
//! chat services, one table per service:
//!
//! ```toml
//! [linq]
//! webhook_url = "https://…"  # optional: receive through a real Linq webhook
//! port = 8787                 # the local port that URL reaches
//! listener = "tunnel"         # or instead: through a Cloudflare quick tunnel
//! profile = "work"            # the Linq CLI profile to use, not its current one
//!
//! [board]
//! scope = "my-team"  # the Vercel team, unless the folder is a linked project
//! as = "builder"     # the Board profile this folder's agents post as
//! ```
//!
//! Each table may also hold `joined = ["chat-123", …]`: the chats the
//! folder has joined, which `join` and `leave` keep up to date, with when
//! each was joined in `[linq.joined_at]` (or `[board.joined_at]`). Anything
//! else inside a table is ignored.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use toml_edit::{Array, DocumentMut, value};

use crate::error::{Code, ToolError};
use crate::session::STATE;

pub const FILE_NAME: &str = "switchboard.toml";

/// The chat services switchboard can use.
const SUPPORTED_PROVIDERS: &[&str] = &["linq", "board"];

#[derive(Debug)]
pub struct Config {
    path: PathBuf,
    /// Provider names, such as `"linq"`, in order.
    providers: Vec<String>,
}

impl Config {
    /// Read the config file at `path`. No file means no chat services.
    pub fn load(path: &Path) -> Result<Config, String> {
        let table = read(path)?;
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
            path: path.to_owned(),
            providers: table.into_iter().map(|(name, _)| name).collect(),
        })
    }

    /// The configured providers, which are the values the tools' `provider`
    /// argument accepts.
    pub fn providers(&self) -> Vec<&str> {
        self.providers.iter().map(String::as_str).collect()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The chats saved as joined in the `[provider]` table of the file at
/// `path`, each with when it was joined if that is saved (in
/// `[provider.joined_at]`). A file that can't be read has none, and says why.
pub fn joined(path: &Path, provider: &str) -> Vec<(String, Option<String>)> {
    let table = read(path).unwrap_or_else(|error| {
        eprintln!("switchboard: no saved chats: {error}");
        toml::Table::new()
    });
    let provider = table.get(provider);
    let list = provider.and_then(|table| table.get("joined"));
    let times = provider.and_then(|table| table.get("joined_at"));
    let ids = list.and_then(|list| list.as_array()).into_iter().flatten();
    let at = |id: &str| times?.get(id)?.as_str().map(str::to_owned);
    let ids = ids.filter_map(|id| id.as_str());
    ids.map(|id| (id.to_owned(), at(id))).collect()
}

/// Add `chat_id` to the chats saved as joined on `provider`, joined at
/// `joined_at`, or with `None` remove it, keeping the rest of the file and
/// its comments. A chat saved already keeps its time. Each
/// session in the folder may save at the same moment, so each reads and
/// replaces the file under a lock on a file in the folder's `.switchboard`,
/// which the rename leaves in place.
pub fn save_joined(
    path: &Path,
    provider: &str,
    chat_id: &str,
    joined_at: Option<&str>,
) -> Result<(), ToolError> {
    let failed = |error: &dyn std::fmt::Display| {
        let message = format!("Couldn't save the chat in {}: {error}.", path.display());
        ToolError::new(Code::OperationFailed, message)
    };
    let state = path.with_file_name(STATE);
    fs::create_dir_all(&state).map_err(|e| failed(&e))?;
    let lock = File::create(state.join("joins.lock")).map_err(|e| failed(&e))?;
    lock.lock().map_err(|e| failed(&e))?;
    let text = fs::read_to_string(path).map_err(|e| failed(&e))?;
    // Not the parser's message, which may quote a secret in the file.
    let mut file: DocumentMut = text.parse().map_err(|_| failed(&"it isn't valid TOML"))?;
    let table = file
        .get_mut(provider)
        .and_then(|item| item.as_table_like_mut());
    let Some(table) = table else {
        return Err(failed(&format!("[{provider}] isn't a table")));
    };
    let joined = table.entry("joined").or_insert(value(Array::new()));
    let Some(chats) = joined.as_array_mut() else {
        return Err(failed(&format!("[{provider}] joined isn't a list")));
    };
    if chats.iter().any(|id| id.as_str() == Some(chat_id)) == joined_at.is_some() {
        return Ok(());
    }
    chats.retain(|id| id.as_str() != Some(chat_id));
    chats.extend(joined_at.map(|_| chat_id));
    chats.fmt();
    let times = match joined_at {
        Some(_) => Some(table.entry("joined_at").or_insert(toml_edit::table())),
        None => table.get_mut("joined_at"),
    };
    match (times.and_then(|times| times.as_table_like_mut()), joined_at) {
        (Some(times), Some(at)) => drop(times.insert(chat_id, value(at))),
        (Some(times), None) => drop(times.remove(chat_id)),
        (None, Some(_)) => return Err(failed(&format!("[{provider}.joined_at] isn't a table"))),
        (None, None) => {}
    }
    // The file may hold a secret: the new one is private to the user until
    // written, then takes the old one's permissions.
    let temp = state.join("switchboard.toml.tmp");
    let permissions = fs::metadata(path).map_err(|e| failed(&e))?.permissions();
    let _ = fs::remove_file(&temp);
    let new = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp);
    let written = new
        .and_then(|mut new| new.write_all(file.to_string().as_bytes()))
        .and_then(|()| fs::set_permissions(&temp, permissions))
        .and_then(|()| fs::rename(&temp, path));
    written.map_err(|e| failed(&e))
}

/// The file at `path` as a table; no file is an empty one. A file that
/// doesn't parse is reported by line, without quoting it.
pub(crate) fn read(path: &Path) -> Result<toml::Table, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("can't read {}: {e}", path.display())),
    };
    toml::from_str(&text).map_err(|e| {
        let line = e
            .span()
            .map_or(1, |span| text[..span.start].matches('\n').count() + 1);
        format!(
            "can't parse {} (line {line}): {}",
            path.display(),
            e.message()
        )
    })
}

/// The text setting `key` in the `[provider]` table of the file at `path`,
/// such as `scope` in `[board]`.
pub fn setting(path: &Path, provider: &str, key: &str) -> Result<Option<String>, String> {
    let table = read(path)?;
    let Some(value) = table.get(provider).and_then(|table| table.get(key)) else {
        return Ok(None);
    };
    let text = value.as_str().map(str::to_owned);
    let invalid = || format!("{}: {key} must be a string", path.display());
    text.map(Some).ok_or_else(invalid)
}

/// The current time as an RFC 3339 timestamp in UTC, such as
/// `2026-12-04T18:02:11.25Z`: the form chat services stamp messages with.
pub fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("a UTC time formats as RFC 3339")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A fresh folder with a `switchboard.toml` holding `text`.
    pub(crate) fn config_file(test: &str, text: &str) -> PathBuf {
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
    fn chats_saved_by_older_versions_are_read() {
        let old = "[linq]\njoined = [\"chat-123\"]\n\n[linq.joined_at]\nchat-123 = \"2026-12-04T18:00:00Z\"\n";
        let path = config_file("old-chats", old);
        let config = Config::load(&path).unwrap();
        assert_eq!(config.providers(), ["linq"]);
        let at = Some("2026-12-04T18:00:00Z".to_owned());
        assert_eq!(joined(&path, "linq"), [("chat-123".to_owned(), at)]);
    }

    #[test]
    fn a_setting_is_read_from_its_provider_s_table() {
        let path = config_file("setting", "[board]\nscope = \"team-123\"\nas = 7\n");
        assert_eq!(
            setting(&path, "board", "scope"),
            Ok(Some("team-123".to_owned()))
        );
        assert_eq!(setting(&path, "linq", "scope"), Ok(None));
        assert!(setting(&path, "board", "as").is_err());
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
    fn a_parse_error_gives_its_line_but_not_the_file() {
        let path = config_file(
            "unparsable",
            "[linq]\nwebhook_url = \"https://secret.example.com\n",
        );
        let error = Config::load(&path).unwrap_err();
        assert!(error.contains("(line 2)"), "{error}");
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn saving_a_join_keeps_the_rest_of_the_file_and_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let old = "# This folder's line\n[linq]\nlistener = \"tunnel\" # no webhook\n\n\
                   [linq.joined_at]\nchat-1 = \"2026-12-04T18:00:00Z\"\n";
        let path = config_file("keep", old);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // Left by a save that was cut short.
        let state = path.with_file_name(STATE);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("switchboard.toml.tmp"), "stale").unwrap();

        let at = "2026-12-05T09:00:00Z";
        save_joined(&path, "linq", "chat-123", Some(at)).unwrap();
        save_joined(&path, "linq", "chat-456", Some(at)).unwrap();
        save_joined(&path, "linq", "chat-456", Some("2026-12-06T09:00:00Z")).unwrap();
        save_joined(&path, "linq", "chat-123", None).unwrap();

        let new = old.replace("webhook\n", "webhook\njoined = [\"chat-456\"]\n");
        let new = format!("{new}chat-456 = \"{at}\"\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), new);
        assert_eq!(
            joined(&path, "linq"),
            [("chat-456".to_owned(), Some(at.to_owned()))]
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let folder = fs::read_dir(path.parent().unwrap()).unwrap();
        let mut names: Vec<_> = folder.map(|entry| entry.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, [".switchboard", FILE_NAME], "nothing new beside it");
    }

    #[test]
    fn writers_at_the_same_moment_keep_every_change() {
        let path = config_file("writers", "[linq]\n");
        let writers = (0..4).map(|writer| {
            let path = path.clone();
            std::thread::spawn(move || {
                for chat in 0..10 {
                    let chat_id = format!("chat-{writer}-{chat}");
                    save_joined(&path, "linq", &chat_id, Some(&now())).unwrap();
                }
            })
        });
        for writer in writers.collect::<Vec<_>>() {
            writer.join().unwrap();
        }
        assert_eq!(joined(&path, "linq").len(), 40);
    }

    #[test]
    fn now_orders_two_instants_in_the_same_second() {
        let first = now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = now();
        assert!(first.ends_with('Z'), "{first}");
        let (first, second) = (
            crate::provider::instant(&first),
            crate::provider::instant(&second),
        );
        assert!(first < second, "{first} then {second}");
    }
}
