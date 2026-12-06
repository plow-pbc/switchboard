//! Linq's settings in the `[linq]` table of `switchboard.toml`: how a
//! session receives, through a webhook URL or a quick tunnel.

use std::path::Path;

use crate::config;

/// The local port a webhook URL reaches when the file names none.
const DEFAULT_PORT: u16 = 8787;

/// A public URL that reaches `port` on this machine, for Linq to deliver
/// texts to instead of the Linq CLI's relay.
#[derive(Clone, Debug, PartialEq)]
pub struct Webhook {
    pub url: String,
    pub port: u16,
}

/// Where Linq should deliver texts, if the `[linq]` table of the file at
/// `path` sets a `webhook_url`. Only sessions that receive read this.
pub fn webhook(path: &Path) -> Result<Option<Webhook>, String> {
    let table = config::read(path)?;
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
    let table = config::read(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::config::tests::config_file;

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
}
