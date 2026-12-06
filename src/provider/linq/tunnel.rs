//! A Cloudflare quick tunnel: `cloudflared` gives a local port a public
//! `https://….trycloudflare.com` URL for as long as it runs.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

/// How long cloudflared may take to create and register a tunnel.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// A running quick tunnel. Dropping it stops cloudflared.
pub struct Tunnel {
    child: Child,
    url: String,
    /// Set once cloudflared says Cloudflare deleted the tunnel.
    deleted: watch::Receiver<bool>,
}

impl Tunnel {
    /// Start `program` (cloudflared) tunnelling to `port` on this machine.
    /// Returns once the tunnel is registered, with its URL.
    pub async fn start(program: &str, port: u16) -> io::Result<Tunnel> {
        // `localhost` can reach `[::1]` while the receiver listens on IPv4.
        let origin = format!("http://127.0.0.1:{port}");
        let mut child = Command::new(program)
            .args(["tunnel", "--no-autoupdate", "--url", &origin])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // cloudflared logs to stderr, including addresses, so lines are only
        // matched against, never shown.
        let mut lines = BufReader::new(child.stderr.take().expect("stderr is piped")).lines();
        let started = async {
            let (mut url, mut registered, mut throttled) = (None, false, false);
            while url.is_none() || !registered {
                let Some(line) = lines.next_line().await? else {
                    return Err(io::Error::other(if throttled {
                        "Cloudflare is limiting how often quick tunnels are created; \
                         try again in a few minutes"
                    } else {
                        "cloudflared exited before its tunnel was up"
                    }));
                };
                throttled |= line.contains("failed with status 429");
                url = url.or_else(|| quick_url(&line));
                registered |= line.contains("Registered tunnel connection");
            }
            Ok(url.expect("the loop ends with a URL"))
        };
        let url = tokio::time::timeout(START_TIMEOUT, started)
            .await
            .map_err(|_| io::Error::other("cloudflared didn't bring its tunnel up in time"))??;
        let (deleted_tx, deleted) = watch::channel(false);
        // Keep reading so cloudflared never blocks on a full pipe. Once
        // Cloudflare has deleted a tunnel (after it was disconnected for some
        // minutes), cloudflared retries it forever instead of exiting.
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if line.contains("Tunnel not found") {
                    eprintln!("switchboard: Cloudflare deleted the quick tunnel");
                    let _ = deleted_tx.send(true);
                    return;
                }
            }
        });
        Ok(Tunnel {
            child,
            url,
            deleted,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns once the tunnel is gone: cloudflared exited, or Cloudflare
    /// deleted the tunnel.
    pub async fn gone(&mut self) {
        tokio::select! {
            _ = self.child.wait() => {}
            // Also returns at once if cloudflared's output has ended.
            _ = self.deleted.wait_for(|deleted| *deleted) => {}
        }
    }
}

/// The quick tunnel's URL, if `line` is the one cloudflared prints it on.
fn quick_url(line: &str) -> Option<String> {
    let url = line[line.find("https://")?..].split_whitespace().next()?;
    url.ends_with(".trycloudflare.com").then(|| url.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_throttled_cloudflared_says_so() {
        let folder = crate::provider::linq::listener::tests::test_folder("throttled");
        std::fs::create_dir_all(&folder).unwrap();
        let cloudflared = folder.join("cloudflared");
        let refused =
            "quick tunnel provisioning failed with status 429: [10000] Tunnelstore request failed";
        let body = format!("#!/bin/sh\necho '{refused}' >&2\nexit 1\n");
        crate::provider::linq::listener::tests::write_script(&cloudflared, &body);

        let started = Tunnel::start(cloudflared.to_str().unwrap(), 9).await;

        let error = started.err().unwrap().to_string();
        assert!(error.contains("limiting how often"), "{error}");
    }

    #[test]
    fn the_url_is_read_from_cloudflareds_banner_only() {
        let cases = [
            (
                "2026-12-06T02:16:05Z INF |  https://bright-fox-0.trycloudflare.com      |",
                Some("https://bright-fox-0.trycloudflare.com"),
            ),
            (
                "INF Requesting new quick Tunnel on trycloudflare.com...",
                None,
            ),
            (
                "INF subject to https://www.cloudflare.com/website-terms/",
                None,
            ),
        ];
        for (line, url) in cases {
            assert_eq!(quick_url(line).as_deref(), url, "{line}");
        }
    }
}
