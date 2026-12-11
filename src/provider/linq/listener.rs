//! Inbound messages: the Linq CLI's `webhooks listen` runs as a child process
//! and forwards each event as one HTTP POST to a port on this machine.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::routing::post;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::message::{Received, parse_received};

/// A running `linq webhooks listen` child and the local server it forwards
/// to. Dropping it stops the child with SIGINT and deletes the webhook
/// subscription the CLI created, which the CLI leaves in place when it exits.
pub struct Listener {
    child: Child,
    server: JoinHandle<()>,
    messages: mpsc::UnboundedReceiver<Received>,
    /// The Linq CLI, run again to delete the subscription.
    program: String,
    /// The Linq CLI profile it runs with, if not the current one.
    profile: Option<String>,
    /// The subscription's id, once the CLI has said it.
    subscription: Option<String>,
}

impl Listener {
    /// Start receiving on a free local port and start `program` (the Linq
    /// CLI, `linq`) forwarding to it. Returns once the CLI says its webhook
    /// subscription is live, so nothing sent after that is missed.
    pub async fn start(program: &str, profile: Option<&str>) -> io::Result<Listener> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let forward_to = format!("http://{}", socket.local_addr()?);

        // The CLI prints the webhook signing secret and can print message
        // bodies, so its output is matched against and only the lines
        // `shown` lets through are passed on.
        let mut child = tokio::process::Command::new(program)
            .args(["webhooks", "listen", "--forward-to", &forward_to])
            .args(profile.into_iter().flat_map(|name| ["--profile", name]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped");

        let (sender, messages) = mpsc::unbounded_channel();
        let app = Router::new().route("/", post(receive)).with_state(sender);
        let server = tokio::spawn(async move {
            let _ = axum::serve(socket, app).await;
        });
        // Owned before waiting for the CLI, so a start that fails or is
        // cancelled while waiting still stops it on drop.
        let mut listener = Listener {
            child,
            server,
            messages,
            program: program.to_string(),
            profile: profile.map(str::to_owned),
            subscription: None,
        };

        let mut lines = BufReader::new(stdout).lines();
        loop {
            let Some(line) = lines.next_line().await? else {
                return Err(io::Error::other(
                    "the Linq CLI exited before it was listening",
                ));
            };
            if let Some(id) = line.strip_prefix("Webhook created: ") {
                listener.subscription = Some(id.trim().to_string());
            }
            if line.contains("Listening for events") {
                break;
            }
        }
        // Keep reading so the CLI never blocks on a full pipe.
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(notice) = notice(&line) {
                    eprintln!("switchboard: Linq listener {notice}");
                }
            }
        });
        Ok(listener)
    }

    /// The next message received, in arrival order, or `None` once the CLI
    /// has exited and every message it forwarded has been taken.
    pub async fn next(&mut self) -> Option<Received> {
        tokio::select! {
            biased;
            received = self.messages.recv() => received,
            _ = self.child.wait() => None,
        }
    }
}

/// What to show for a line the CLI prints once listening: a fixed notice for
/// each of its reconnect messages, so a listener that stopped receiving
/// shows. The line itself is never shown: the CLI prints the signing secret
/// and events, and the rest of a line may hold anything.
fn notice(line: &str) -> Option<&'static str> {
    [
        ("Disconnected. Reconnecting", "disconnected; reconnecting"),
        ("Reconnected to relay", "reconnected"),
        ("Reconnect failed:", "reconnect failed"),
        (
            "Warning: Failed to update webhook target",
            "failed to update webhook target",
        ),
    ]
    .into_iter()
    .find(|(start, _)| line.starts_with(start))
    .map(|(_, notice)| notice)
}

/// Deletes subscription `$2` with the Linq CLI `$1`, in profile `$3` if set,
/// showing a fixed line instead of the CLI's output if that fails.
const DELETE: &str = "\"$1\" webhooks delete \"$2\" ${3:+--profile \"$3\"} >/dev/null 2>&1 || \
    echo \"switchboard: couldn't delete the Linq listener's webhook\" >&2";

/// Every event that reaches here gets a 200, even one we skip.
async fn receive(State(sender): State<mpsc::UnboundedSender<Received>>, body: Bytes) {
    if let Some(received) = parse_received(&body) {
        let _ = sender.send(received);
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.server.abort();
        // No id means the CLI has already exited. Signal it with the `kill`
        // command, since sending a signal directly needs unsafe code.
        if let Some(id) = self.child.id() {
            let _ = Command::new("kill")
                .args(["-INT", &id.to_string()])
                .status();
        }
        // Not waited for, so switchboard can exit at once; a failed delete
        // says so on switchboard's stderr. stdout is the MCP channel, so it
        // gets nothing. It runs in a process group of its own: Codex stops an
        // MCP server by signalling the server's whole group, which would cut
        // the delete short.
        if let Some(subscription) = &self.subscription {
            let deleting = Command::new("sh")
                .args(["-c", DELETE, "sh", &self.program, subscription])
                .args(&self.profile)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .process_group(0)
                .spawn();
            if deleting.is_err() {
                eprintln!("switchboard: couldn't delete the Linq listener's webhook");
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::*;
    use crate::provider::tests::{test_folder, write_script};

    /// A stand-in for the Linq CLI: it writes its arguments to `args`, prints
    /// to stdout and stderr, and writes `interrupted` when it gets SIGINT.
    /// `webhooks delete` writes the id it was given to `deleted`, and its
    /// process id and process group id to `delete-group`.
    fn fake_linq(folder: &Path) -> PathBuf {
        fake_linq_running(
            folder,
            &format!("{LISTENING}\nwhile true; do sleep 0.05; done"),
        )
    }

    /// The line the CLI prints once its webhook subscription is live.
    pub(crate) const LISTENING: &str = "echo 'Listening for events... (Ctrl+C to stop)'";

    /// The fake CLI, running `rest` after its setup.
    pub(crate) fn fake_linq_running(folder: &Path, rest: &str) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let script = folder.join("linq");
        let body = format!(
            "#!/bin/sh\n\
             cd '{}'\n\
             if [ \"$2\" = delete ]; then\n\
                 echo \"$$ $(ps -o pgid= -p $$)\" > delete-group\n\
                 echo \"$3\" > deleted\n\
                 echo \"$@\" > delete-args\n\
                 exit 0\n\
             fi\n\
             trap 'echo yes > interrupted; exit 0' INT\n\
             echo \"$@\" > args\n\
             echo 'Webhook created: sub-123'\n\
             echo 'signing secret: fake-secret'\n\
             echo 'fake-secret' >&2\n\
             {rest}\n",
            folder.display()
        );
        write_script(&script, &body);
        script
    }

    /// Wait for the fake CLI to write `file`, then return its contents.
    async fn read_when_written(file: PathBuf) -> String {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&file)
                && !text.is_empty()
            {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} was never written", file.display());
    }

    async fn post(url: &str, body: String) -> reqwest::Response {
        reqwest::Client::new()
            .post(url)
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// Check that `received` is message `message_id` in `received_event`'s chat.
    fn assert_message(received: Option<Received>, message_id: &str) {
        let Some(Received::Message {
            chat_id, message, ..
        }) = received
        else {
            panic!("not a message: {received:?}");
        };
        assert_eq!(
            (chat_id.as_str(), message.id.as_str()),
            ("chat-123", message_id)
        );
    }

    fn received_event(message_id: &str) -> String {
        serde_json::json!({
            "event_type": "message.received",
            "data": {
                "id": message_id,
                "chat": {"id": "chat-123"},
                "sender_handle": {"handle": "+15555550100", "is_me": false},
                "parts": [{"type": "text", "value": "hello"}],
                "sent_at": "2026-12-04T18:02:11Z",
            },
        })
        .to_string()
    }

    #[test]
    fn only_reconnect_messages_are_shown() {
        // Only a fixed notice, whatever follows the message's start.
        let shown_lines = [
            (
                "Disconnected. Reconnecting in 2s...",
                "disconnected; reconnecting",
            ),
            ("Reconnected to relay", "reconnected"),
            ("Reconnect failed: whsec_ZmFrZQ== hi", "reconnect failed"),
            (
                "Warning: Failed to update webhook target: 404 not found",
                "failed to update webhook target",
            ),
        ];
        let hidden_lines = [
            "Signing secret: whsec_ZmFrZQ== (this session only)",
            "Signing secret: \u{1b}[2mwhsec_ZmFrZQ==\u{1b}[22m",
            "Webhook created: sub-123",
            "Warning: ignored relay event without a valid webhook signature",
            "18:02:11  message.received  → http://127.0.0.1:5000  [200 OK]  (3ms)",
            "{\"event_type\": \"message.received\", \"data\": {\"text\": \"Warning: hi\"}}",
        ];
        for (line, shown) in shown_lines {
            assert_eq!(notice(line), Some(shown), "{line}");
        }
        assert!(hidden_lines.iter().all(|line| notice(line).is_none()));
    }

    #[tokio::test]
    async fn forwarded_messages_arrive_and_other_posts_are_skipped() {
        let folder = test_folder("forward");
        let mut listener = Listener::start(fake_linq(&folder).to_str().unwrap(), None)
            .await
            .unwrap();
        let args = read_when_written(folder.join("args")).await;
        let url = args
            .trim()
            .strip_prefix("webhooks listen --forward-to ")
            .unwrap();

        let other = post(url, r#"{"event_type": "message.sent"}"#.into()).await;
        let garbage = post(url, "not json".into()).await;
        let first = post(url, received_event("msg-1")).await;
        let second = post(url, received_event("msg-2")).await;

        for response in [other, garbage, first, second] {
            assert_eq!(response.status(), 200);
        }
        assert_message(listener.next().await, "msg-1");
        assert_message(listener.next().await, "msg-2");
    }

    #[tokio::test]
    async fn dropping_the_listener_interrupts_the_cli_and_deletes_its_subscription() {
        let folder = test_folder("interrupt");
        let listener = Listener::start(fake_linq(&folder).to_str().unwrap(), Some("work"))
            .await
            .unwrap();
        let args = read_when_written(folder.join("args")).await;
        assert!(args.ends_with(" --profile work\n"), "{args}");

        drop(listener);

        assert_eq!(read_when_written(folder.join("interrupted")).await, "yes\n");
        let deleted = read_when_written(folder.join("delete-args")).await;
        assert_eq!(deleted, "webhooks delete sub-123 --profile work\n");
        // Not in switchboard's process group.
        let group = read_when_written(folder.join("delete-group")).await;
        let delete_group = group.split_whitespace().nth(1).unwrap();
        let ours = Command::new("ps")
            .args(["-o", "pgid=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        let ours = String::from_utf8(ours.stdout).unwrap();
        assert_ne!(
            delete_group,
            ours.trim(),
            "the delete has a process group of its own"
        );
    }

    #[tokio::test]
    async fn cancelling_start_before_the_cli_is_listening_still_cleans_up() {
        let folder = test_folder("cancel");
        let rest = "echo yes > subscribed\nwhile true; do sleep 0.05; done";
        let never_listening = fake_linq_running(&folder, rest);

        // `subscribed` is written once the CLI has set its SIGINT trap and
        // printed the subscription's id, so the id is already on start's
        // stdout. A yield lets the runtime see that, and start, polled
        // first, reads it before the cancel.
        let subscribed = async {
            read_when_written(folder.join("subscribed")).await;
            tokio::task::yield_now().await;
        };
        tokio::select! {
            biased;
            _ = Listener::start(never_listening.to_str().unwrap(), None) => panic!("started without listening"),
            () = subscribed => {}
        }

        assert_eq!(read_when_written(folder.join("interrupted")).await, "yes\n");
        assert_eq!(read_when_written(folder.join("deleted")).await, "sub-123\n");
    }

    #[tokio::test]
    async fn messages_end_once_the_cli_exits() {
        let folder = test_folder("exit");
        // Forward one event, then exit as the CLI would on a failed login.
        let rest = format!(
            "{LISTENING}\ncurl -s -o /dev/null --data-binary '{}' \"$4\"\nexit 1",
            received_event("msg-1")
        );
        let mut listener =
            Listener::start(fake_linq_running(&folder, &rest).to_str().unwrap(), None)
                .await
                .unwrap();

        assert_message(listener.next().await, "msg-1");
        assert_eq!(listener.next().await, None);
    }

    #[tokio::test]
    async fn start_returns_once_the_subscription_is_live() {
        let folder = test_folder("subscribe");
        let rest = format!("sleep 0.2\ntouch subscribed\n{LISTENING}\nsleep 5");

        let _listener = Listener::start(fake_linq_running(&folder, &rest).to_str().unwrap(), None)
            .await
            .unwrap();

        assert!(folder.join("subscribed").exists());
    }

    #[tokio::test]
    async fn a_cli_that_exits_before_listening_is_an_error() {
        let folder = test_folder("no-subscription");

        let started =
            Listener::start(fake_linq_running(&folder, "exit 1").to_str().unwrap(), None).await;

        assert!(started.is_err());
    }
}
