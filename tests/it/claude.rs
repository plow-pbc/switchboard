//! The Claude Code agent tool's socket, driven by a fake plugin.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use reqwest::StatusCode;
use serde_json::Value;
use switchboard::agent::AgentTool;
use switchboard::claude::{ClaudeCode, socket_path};

/// The plugin's side: HTTP over the session's socket.
pub struct Plugin {
    client: reqwest::Client,
}

impl Plugin {
    pub fn new(socket: &Path) -> Plugin {
        let client = reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .unwrap();
        Plugin { client }
    }

    pub async fn next(&self) -> Value {
        let response = self.client.get("http://switchboard/next").send().await;
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    pub async fn ack(&self, id: &str) {
        let request = self
            .client
            .post("http://switchboard/ack")
            .body(id.to_owned());
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}

/// A socket path of its own under the system's temporary folder, kept short
/// enough for a Unix socket.
pub fn new_socket() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let home = PathBuf::from(format!("/tmp/sb-{}-{n}", std::process::id()));
    socket_path(&home, 4242)
}

#[tokio::test]
async fn a_wake_is_delivered_once_the_plugin_acknowledges_it() {
    let socket = new_socket();
    let claude = ClaudeCode::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);

    let session = async {
        let wake = plugin.next().await;
        assert_eq!(wake["text"], "<switchboard>hello</switchboard>");
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    tokio::join!(claude.deliver("<switchboard>hello</switchboard>"), session);
}

#[tokio::test]
async fn an_unacknowledged_wake_is_offered_again() {
    // The plugin reloads before acknowledging, or acknowledges a wake that
    // is no longer on offer: either way it gets the same wake again.
    for stray_ack in [None, Some("an-earlier-wake")] {
        let socket = new_socket();
        let claude = ClaudeCode::listen(socket.clone()).unwrap();
        let plugin = Plugin::new(&socket);

        let session = async {
            let first = plugin.next().await;
            if let Some(id) = stray_ack {
                plugin.ack(id).await;
            }
            let again = plugin.next().await;
            assert_eq!(again, first);
            plugin.ack(again["id"].as_str().unwrap()).await;
        };
        tokio::join!(claude.deliver("wake"), session);
    }
}

#[tokio::test]
async fn wakes_go_out_one_after_another() {
    let socket = new_socket();
    let claude = ClaudeCode::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);

    let deliveries = async {
        claude.deliver("first").await;
        claude.deliver("second").await;
    };
    let session = async {
        for text in ["first", "second"] {
            let wake = plugin.next().await;
            assert_eq!(wake["text"], text);
            plugin.ack(wake["id"].as_str().unwrap()).await;
        }
    };
    tokio::join!(deliveries, session);
}

#[tokio::test]
async fn the_socket_is_private_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let socket = new_socket();
    // A folder anyone can open, left by something else, is tightened.
    let folder = socket.parent().unwrap();
    std::fs::create_dir_all(folder).unwrap();
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let claude = ClaudeCode::listen(socket.clone()).unwrap();
    let folder = std::fs::metadata(folder).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
    drop(claude);
    assert!(!socket.exists());
}

#[tokio::test]
async fn a_stale_socket_file_is_replaced() {
    let socket = new_socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "left by an earlier switchboard").unwrap();
    let claude = ClaudeCode::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);
    let session = async {
        let wake = plugin.next().await;
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    tokio::join!(claude.deliver("wake"), session);
}
