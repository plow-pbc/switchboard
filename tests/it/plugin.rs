//! The socket of an agent tool woken through its plugin, driven by a fake
//! plugin.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;
use switchboard::agent::AgentTool;
use switchboard::agent::plugin::{PluginSocket, socket_path};
use switchboard::delivery::Delivery;
use switchboard::provider::Message;
use switchboard::tools::Joined;

use crate::fake::{FakeProvider, message};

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
    socket_path(&home, "agent", 4242)
}

#[tokio::test]
async fn a_wake_is_delivered_once_the_plugin_acknowledges_it() {
    let socket = new_socket();
    let agent = PluginSocket::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);

    let session = async {
        let wake = plugin.next().await;
        assert_eq!(wake["text"], "<switchboard>hello</switchboard>");
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    tokio::join!(agent.deliver("<switchboard>hello</switchboard>"), session);
}

#[tokio::test]
async fn an_unacknowledged_wake_is_offered_again() {
    // The plugin reloads before acknowledging, or acknowledges a wake that
    // is no longer on offer: either way it gets the same wake again.
    for stray_ack in [None, Some("an-earlier-wake")] {
        let socket = new_socket();
        let agent = PluginSocket::listen(socket.clone()).unwrap();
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
        tokio::join!(agent.deliver("wake"), session);
    }
}

#[tokio::test]
async fn wakes_go_out_one_after_another() {
    let socket = new_socket();
    let agent = PluginSocket::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);

    let deliveries = async {
        agent.deliver("first").await;
        agent.deliver("second").await;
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
    let agent = PluginSocket::listen(socket.clone()).unwrap();
    let folder = std::fs::metadata(folder).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
    drop(agent);
    assert!(!socket.exists());
}

#[tokio::test]
async fn a_stale_socket_file_is_replaced() {
    let socket = new_socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "left by an earlier switchboard").unwrap();
    let agent = PluginSocket::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);
    let session = async {
        let wake = plugin.next().await;
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    tokio::join!(agent.deliver("wake"), session);
}

#[tokio::test(start_paused = true)]
async fn a_wake_no_plugin_takes_is_dropped_and_delivery_moves_on() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    let path = crate::config_file();
    std::fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    let joined = Joined::new(&path, "linq", "2026-12-04T18:00:00Z");
    let socket = new_socket();
    let agent = PluginSocket::listen(socket.clone()).unwrap();
    let delivery = Delivery::new("linq", &service, &joined, &agent);
    let from_them = |id: &str| Message {
        sent: "2026-12-04T18:02:11Z".to_owned(),
        ..message(id, "hi")
    };

    // No plugin is running: the wake is given up on, with the clock paused
    // so the wait passes at once. Code that waits forever fails here.
    let first = from_them("msg-1");
    delivery.arrived("chat-123", &first).await;
    tokio::time::timeout(Duration::from_secs(3600), delivery.give())
        .await
        .expect("delivery gives up on a wake no plugin takes");

    // A plugin shows up for the next message, in real time.
    tokio::time::resume();
    let plugin = Plugin::new(&socket);
    let session = async {
        let wake = plugin.next().await;
        assert!(wake["text"].as_str().unwrap().contains("msg-2"), "{wake}");
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    let second = from_them("msg-2");
    delivery.arrived("chat-123", &second).await;
    tokio::join!(delivery.give(), session);

    // msg-2 was taken, so only msg-1 is offered again.
    let session = async {
        let wake = plugin.next().await;
        assert!(wake["text"].as_str().unwrap().contains("msg-1"), "{wake}");
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    let again = async {
        delivery.arrived("chat-123", &second).await;
        delivery.arrived("chat-123", &first).await;
        delivery.give().await;
    };
    tokio::join!(again, session);

    // One that comes again while offered, as a Board post in both startup
    // history and the live tail does, is offered once more when not taken.
    tokio::time::pause();
    let third = from_them("msg-3");
    delivery.arrived("chat-123", &third).await;
    let again_then_taken = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        delivery.arrived("chat-123", &third).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        tokio::time::resume();
        let wake = plugin.next().await;
        assert!(wake["text"].as_str().unwrap().contains("msg-3"), "{wake}");
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    tokio::join!(delivery.give(), again_then_taken);
}
