//! Inbound messages: the Linq CLI's `webhooks listen` runs as a child process
//! and forwards each event as one HTTP POST to a port on this machine.

use std::io;
use std::process::{Child, Command, Stdio};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::message::{Received, parse_received};

/// A running `linq webhooks listen` child and the local server it forwards
/// to. Dropping it stops the child with SIGINT, which makes the CLI delete
/// the webhook subscription it created.
pub struct Listener {
    child: Child,
    server: JoinHandle<()>,
    messages: mpsc::UnboundedReceiver<Received>,
}

impl Listener {
    /// Start receiving on a free local port and start `program` (the Linq
    /// CLI, `linq`) forwarding to it.
    pub async fn start(program: &str) -> io::Result<Listener> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let forward_to = format!("http://{}", socket.local_addr()?);
        let (sender, messages) = mpsc::unbounded_channel();
        let app = Router::new().fallback(receive).with_state(sender);
        let server = tokio::spawn(async move {
            // The server only stops when the listener is dropped.
            let _ = axum::serve(socket, app).await;
        });

        // The CLI prints the webhook signing secret and can print message
        // bodies, so none of its output may reach switchboard's own.
        let child = Command::new(program)
            .args(["webhooks", "listen", "--forward-to", &forward_to])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Listener {
            child,
            server,
            messages,
        })
    }

    /// The next message received, in arrival order.
    pub async fn next(&mut self) -> Option<Received> {
        self.messages.recv().await
    }
}

/// Every POST gets a 200, even one we skip, so nothing is resent for it.
async fn receive(State(sender): State<mpsc::UnboundedSender<Received>>, body: Bytes) {
    if let Some(received) = parse_received(&body) {
        let _ = sender.send(received);
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.server.abort();
        // `kill` the command, since sending a signal directly needs unsafe code.
        let interrupted = Command::new("kill")
            .args(["-INT", &self.child.id().to_string()])
            .status();
        if interrupted.is_ok_and(|status| status.success()) {
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::*;

    /// A stand-in for the Linq CLI: it writes its arguments to `args`, prints
    /// to stdout and stderr, and writes `interrupted` when it gets SIGINT.
    fn fake_linq(folder: &Path) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        let script = folder.join("linq");
        let body = format!(
            "#!/bin/sh\n\
             cd '{}'\n\
             trap 'echo yes > interrupted; exit 0' INT\n\
             echo \"$@\" > args\n\
             echo 'signing secret: fake-secret'\n\
             echo 'fake-secret' >&2\n\
             while true; do sleep 0.05; done\n",
            folder.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    fn test_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("switchboard-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        folder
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

    #[tokio::test]
    async fn forwarded_messages_arrive_and_other_posts_are_skipped() {
        let folder = test_folder("forward");
        let mut listener = Listener::start(fake_linq(&folder).to_str().unwrap())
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
        let first = listener.next().await.unwrap();
        assert_eq!(first.chat_id, "chat-123");
        assert_eq!(first.message.id, "msg-1");
        assert_eq!(listener.next().await.unwrap().message.id, "msg-2");
    }

    #[tokio::test]
    async fn dropping_the_listener_interrupts_the_cli() {
        let folder = test_folder("interrupt");
        let listener = Listener::start(fake_linq(&folder).to_str().unwrap())
            .await
            .unwrap();
        read_when_written(folder.join("args")).await;

        drop(listener);

        assert_eq!(
            std::fs::read_to_string(folder.join("interrupted")).unwrap(),
            "yes\n"
        );
    }
}
