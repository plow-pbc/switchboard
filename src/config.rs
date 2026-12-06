//! `switchboard.toml`: whether this folder uses switchboard, and with which
//! chat services, one table per service:
//!
//! ```toml
//! [linq]
//! webhook_url = "https://…"  # optional: receive through a real Linq webhook
//! port = 8787                 # the local port that URL reaches
//! listener = "tunnel"         # or instead: through a Cloudflare quick tunnel
//!
//! [board]
//! scope = "my-team"  # the Vercel team, unless the folder is a linked project
//! as = "builder"     # the Board profile this folder's agents post as
//! ```
//!
//! Anything else inside a table, such as the chat lists older versions
//! saved, is ignored. Which chats a session receives is up to the session:
//! see `join`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const FILE_NAME: &str = "switchboard.toml";

/// The local port a webhook URL reaches when the file names none.
const DEFAULT_PORT: u16 = 8787;

/// The chat services switchboard can use.
const SUPPORTED_PROVIDERS: &[&str] = &["linq", "board"];

#[derive(Debug)]
pub struct Config {
    /// Provider names, such as `"linq"`, in order.
    providers: Vec<String>,
}

/// A public URL that reaches `port` on this machine, for Linq to deliver
/// texts to instead of the Linq CLI's relay.
#[derive(Clone, Debug, PartialEq)]
pub struct Webhook {
    pub url: String,
    pub port: u16,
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
            providers: table.into_iter().map(|(name, _)| name).collect(),
        })
    }

    /// The configured providers, which are the values the tools' `provider`
    /// argument accepts.
    pub fn providers(&self) -> Vec<&str> {
        self.providers.iter().map(String::as_str).collect()
    }
}

/// The file at `path` as a table; no file is an empty one. A file that
/// doesn't parse is reported by line, without quoting it.
fn read(path: &Path) -> Result<toml::Table, String> {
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

/// Where Linq should deliver texts, if the `[linq]` table of the file at
/// `path` sets a `webhook_url`. Only sessions that receive read this.
pub fn webhook(path: &Path) -> Result<Option<Webhook>, String> {
    let table = read(path)?;
    let invalid = |reason: &str| format!("{}: {reason}", path.display());
    let Some(linq) = table.get("linq") else {
        return Ok(None);
    };
    let Some(url) = linq.get("webhook_url") else {
        return Ok(None);
    };
    let url = url
        .as_str()
        .ok_or_else(|| invalid("webhook_url must be a string"))?;
    let port = match linq.get("port") {
        None => DEFAULT_PORT,
        Some(port) => port
            .as_integer()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port != 0)
            .ok_or_else(|| invalid("port must be a number from 1 to 65535"))?,
    };
    let url = url.to_owned();
    Ok(Some(Webhook { url, port }))
}

/// Whether the `[linq]` table of the file at `path` asks to receive through
/// a Cloudflare quick tunnel: `listener = "tunnel"`. Only sessions that
/// receive read this. A tunnel and a `webhook_url` can't both be used.
pub fn tunnel(path: &Path) -> Result<bool, String> {
    let table = read(path)?;
    let linq = table.get("linq");
    match linq.and_then(|linq| linq.get("listener")) {
        None => Ok(false),
        Some(listener) => match listener.as_str() {
            Some("tunnel") if linq.is_some_and(|linq| linq.get("webhook_url").is_some()) => {
                Err(format!(
                    "{}: set webhook_url or listener = \"tunnel\", not both: pick one",
                    path.display()
                ))
            }
            Some("tunnel") => Ok(true),
            Some("relay") => Ok(false),
            _ => Err(format!(
                "{}: listener must be \"tunnel\" or \"relay\"",
                path.display()
            )),
        },
    }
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
    fn a_webhook_url_and_port_are_read_from_the_linq_table() {
        let url = "webhook_url = \"https://hooks.example.com/linq\"\n";
        let cases = [
            ("[linq]\n".to_owned(), Ok(None)),
            (format!("[linq]\n{url}"), Ok(Some(8787))),
            (format!("[linq]\n{url}port = 9000\n"), Ok(Some(9000))),
            // Without a webhook_url, the other keys aren't read.
            ("[linq]\nport = 70000\n".into(), Ok(None)),
            (
                "[linq]\nwebhook_url = 7\n".into(),
                Err("webhook_url must be"),
            ),
            (format!("[linq]\n{url}port = 70000\n"), Err("port must be")),
        ];
        for (text, expected) in cases {
            let path = config_file("webhook", &text);
            // Sessions that don't receive never read these keys.
            assert_eq!(Config::load(&path).unwrap().providers(), ["linq"]);
            match (webhook(&path), expected) {
                (Ok(webhook), Ok(port)) => {
                    assert_eq!(webhook.as_ref().map(|w| w.port), port, "{text}");
                    let url = webhook.map(|w| w.url);
                    assert!(url.is_none_or(|url| url == "https://hooks.example.com/linq"));
                }
                (Err(error), Err(message)) => assert!(error.contains(message), "{text}: {error}"),
                (got, _) => panic!("{text}: {got:?}"),
            }
        }
    }

    #[test]
    fn listener_tunnel_asks_for_a_quick_tunnel() {
        let url = "webhook_url = \"https://hooks.example.com/linq\"\n";
        let cases = [
            ("[linq]\n".to_owned(), Ok(false)),
            ("[linq]\nlistener = \"relay\"\n".into(), Ok(false)),
            (format!("[linq]\n{url}listener = \"relay\"\n"), Ok(false)),
            ("[linq]\nlistener = \"tunnel\"\n".into(), Ok(true)),
            (
                "[linq]\nlistener = \"tunel\"\n".into(),
                Err("listener must be"),
            ),
            (
                format!("[linq]\n{url}listener = \"tunnel\"\n"),
                Err("pick one"),
            ),
        ];
        for (text, expected) in cases {
            let path = config_file("listener", &text);
            match (tunnel(&path), expected) {
                (Err(error), Err(message)) => assert!(error.contains(message), "{text}: {error}"),
                (got, expected) => assert_eq!(got.ok(), expected.ok(), "{text}"),
            }
        }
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
