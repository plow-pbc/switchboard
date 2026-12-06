//! Codex: waking a live Codex session by starting a turn on its thread.
//!
//! A Codex session's thread runs in Codex's shared app-server daemon, which
//! starts one switchboard per thread, in the thread's folder. To wake the
//! session, switchboard connects to the daemon's control socket (a WebSocket
//! on a Unix socket, carrying JSON-RPC messages without the `"jsonrpc"`
//! field) and calls `turn/start` on that thread. The session shows the wake
//! as a user turn; a busy session folds it into the turn it is running.
//!
//! Codex doesn't tell an MCP server which thread it serves. switchboard takes
//! the one loaded thread whose folder is its own. With none or several, wakes
//! wait until a tool call names the thread in its `_meta.threadId`. A
//! thread named by a tool call always wins over the folder match.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::agent::AgentTool;

/// How long a wake waits before trying Codex again.
const RETRY: Duration = Duration::from_secs(5);

/// The Codex session switchboard runs in.
pub struct Codex {
    /// The daemon's control socket.
    socket: PathBuf,
    /// The session's folder, which is switchboard's own.
    cwd: PathBuf,
    /// The session's thread id, once known.
    thread: RefCell<Option<String>>,
}

impl Codex {
    pub fn new(socket: PathBuf, cwd: PathBuf) -> Codex {
        Codex {
            socket,
            cwd,
            thread: RefCell::new(None),
        }
    }

    /// The session in `cwd`, on the daemon of `$CODEX_HOME` (by default
    /// `~/.codex`).
    pub fn from_env(cwd: PathBuf) -> Codex {
        let home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
            .unwrap_or_default();
        let socket = home.join("app-server-control/app-server-control.sock");
        Codex::new(socket, cwd)
    }

    /// Start one turn with `wake` on the session's thread.
    async fn start_turn(&self, wake: &str) -> Result<(), String> {
        let mut daemon = Daemon::connect(&self.socket).await?;
        let loaded = daemon.request("thread/loaded/list", json!({})).await?;
        let loaded: Vec<&str> = loaded["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let known = self.thread.borrow().clone();
        let thread = match known {
            Some(thread) => thread,
            None => {
                let found = self.thread_in_cwd(&mut daemon, &loaded).await?;
                self.thread.borrow_mut().get_or_insert(found).clone()
            }
        };
        // A session started with its own settings (`codex -c ...`) runs its
        // thread in a server of its own, so this daemon can't reach it.
        if !loaded.contains(&thread.as_str()) {
            return Err(format!("Codex's daemon hasn't loaded thread {thread}"));
        }
        let input = [json!({"type": "text", "text": wake})];
        let turn = json!({"threadId": thread, "input": input});
        daemon.request("turn/start", turn).await.map(drop)
    }

    /// The one loaded thread whose folder is switchboard's.
    async fn thread_in_cwd(&self, daemon: &mut Daemon, loaded: &[&str]) -> Result<String, String> {
        let mut matches = Vec::new();
        for id in loaded {
            let read = daemon
                .request("thread/read", json!({"threadId": id}))
                .await?;
            if read["thread"]["cwd"].as_str().map(Path::new) == Some(&self.cwd) {
                matches.push(id.to_string());
            }
        }
        if matches.len() == 1 {
            return Ok(matches.remove(0));
        }
        Err(format!(
            "{} Codex threads run in this folder; waiting for a tool call to name one",
            matches.len()
        ))
    }
}

impl AgentTool for Codex {
    async fn deliver(&self, wake: &str) -> bool {
        while let Err(reason) = self.start_turn(wake).await {
            eprintln!("switchboard: can't wake Codex yet: {reason}");
            tokio::time::sleep(RETRY).await;
        }
        true
    }

    /// Learn the session's thread from a `tools/call`'s params, which Codex
    /// tags with `_meta.threadId`. This beats the folder match, which can
    /// pick another session's thread in the same folder.
    fn saw_call(&self, params: &Value) {
        if let Some(thread) = params["_meta"]["threadId"].as_str() {
            self.thread.replace(Some(thread.to_owned()));
        }
    }
}

/// One connection to Codex's app-server daemon.
struct Daemon {
    socket: WebSocketStream<UnixStream>,
    last_id: u64,
}

impl Daemon {
    /// Connect and do the app-server handshake.
    async fn connect(path: &Path) -> Result<Daemon, String> {
        let unreachable = |e: &dyn std::fmt::Display| {
            format!("can't reach Codex's daemon at {}: {e}", path.display())
        };
        let stream = UnixStream::connect(path)
            .await
            .map_err(|e| unreachable(&e))?;
        let (socket, _) = tokio_tungstenite::client_async("ws://localhost/", stream)
            .await
            .map_err(|e| unreachable(&e))?;
        let mut daemon = Daemon { socket, last_id: 0 };
        let client = json!({"name": "switchboard", "version": env!("CARGO_PKG_VERSION")});
        daemon
            .request("initialize", json!({"clientInfo": client}))
            .await?;
        daemon.send(json!({"method": "initialized"})).await?;
        Ok(daemon)
    }

    /// Send a request and wait for its result. Everything else the daemon
    /// sends meanwhile, such as other threads' status, is skipped.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(json!({"id": id, "method": method, "params": params}))
            .await?;
        loop {
            let reply = self.receive().await?;
            if reply["id"] != id || reply.get("method").is_some() {
                continue;
            }
            if let Some(error) = reply.get("error") {
                return Err(format!("Codex refused {method}: {}", error["message"]));
            }
            return Ok(reply["result"].clone());
        }
    }

    async fn send(&mut self, message: Value) -> Result<(), String> {
        let text = message.to_string();
        self.socket
            .send(Message::text(text))
            .await
            .map_err(|e| format!("can't write to Codex's daemon: {e}"))
    }

    async fn receive(&mut self) -> Result<Value, String> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str(&text)
                        .map_err(|e| format!("Codex's daemon sent something not JSON: {e}"));
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err("Codex's daemon closed the connection".to_owned());
                }
                Some(Err(e)) => return Err(format!("can't read from Codex's daemon: {e}")),
                Some(Ok(_)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tokio::net::UnixListener;
    use tokio::sync::mpsc;

    use super::*;

    /// A fake of Codex's daemon with these loaded threads, as (id, folder).
    /// Returns its socket and the params of each `turn/start` it gets.
    fn fake_daemon(
        test: &str,
        threads: &'static [(&'static str, &'static str)],
    ) -> (PathBuf, mpsc::UnboundedReceiver<Value>) {
        let socket = std::env::temp_dir().join(format!(
            "switchboard-codex-{test}-{}.sock",
            std::process::id()
        ));
        fs::remove_file(&socket).ok();
        let listener = UnixListener::bind(&socket).unwrap();
        let (turns, started) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut client = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(text))) = client.next().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let params = &request["params"];
                    let result = match request["method"].as_str().unwrap() {
                        "initialized" => continue,
                        "thread/loaded/list" => {
                            let ids: Vec<&str> = threads.iter().map(|(id, _)| *id).collect();
                            json!({"data": ids, "nextCursor": null})
                        }
                        "thread/read" => {
                            let (id, cwd) = threads
                                .iter()
                                .find(|(id, _)| params["threadId"] == *id)
                                .unwrap();
                            json!({"thread": {"id": id, "cwd": cwd}})
                        }
                        "turn/start" => {
                            turns.send(params.clone()).unwrap();
                            json!({"turn": {"id": "turn-1"}})
                        }
                        _ => json!({}),
                    };
                    // The daemon also sends news nobody asked for.
                    let news = json!({"method": "thread/status/changed", "params": {}});
                    let reply = json!({"id": request["id"], "result": result});
                    for message in [news, reply] {
                        client
                            .send(Message::text(message.to_string()))
                            .await
                            .unwrap();
                    }
                }
            }
        });
        (socket, started)
    }

    fn turn(thread: &str, text: &str) -> Value {
        json!({"threadId": thread, "input": [{"type": "text", "text": text}]})
    }

    #[tokio::test]
    async fn the_one_thread_in_this_folder_gets_the_turn() {
        let threads = &[("thread-1", "/work/other"), ("thread-2", "/work/here")];
        let (socket, mut started) = fake_daemon("one", threads);
        let codex = Codex::new(socket, PathBuf::from("/work/here"));
        codex.deliver("<switchboard>hi</switchboard>").await;
        let expected = turn("thread-2", "<switchboard>hi</switchboard>");
        assert_eq!(started.recv().await.unwrap(), expected);
    }

    #[tokio::test]
    async fn with_several_threads_in_this_folder_a_tool_call_names_the_thread() {
        let threads = &[("thread-1", "/work/here"), ("thread-2", "/work/here")];
        let (socket, mut started) = fake_daemon("several", threads);
        let codex = Codex::new(socket, PathBuf::from("/work/here"));
        let waiting = codex.start_turn("hi").await.unwrap_err();
        assert!(waiting.contains("2 Codex threads"), "{waiting}");

        codex.saw_call(&json!({"name": "list_chats", "_meta": {"threadId": "thread-2"}}));
        codex.start_turn("hi").await.unwrap();
        assert_eq!(started.recv().await.unwrap(), turn("thread-2", "hi"));
    }

    #[tokio::test]
    async fn a_tool_call_replaces_the_thread_found_by_folder() {
        let threads = &[("thread-1", "/work/other"), ("thread-2", "/work/here")];
        let (socket, mut started) = fake_daemon("replaced", threads);
        let codex = Codex::new(socket, PathBuf::from("/work/here"));
        codex.start_turn("first").await.unwrap();
        assert_eq!(started.recv().await.unwrap(), turn("thread-2", "first"));

        codex.saw_call(&json!({"name": "list_chats", "_meta": {"threadId": "thread-1"}}));
        codex.start_turn("second").await.unwrap();
        assert_eq!(started.recv().await.unwrap(), turn("thread-1", "second"));
    }

    #[tokio::test]
    async fn no_turn_starts_without_a_loaded_thread_or_a_daemon() {
        let (socket, _started) = fake_daemon("unloaded", &[("thread-1", "/work/other")]);
        let codex = Codex::new(socket, PathBuf::from("/work/here"));
        let none = codex.start_turn("hi").await.unwrap_err();
        assert!(none.contains("0 Codex threads"), "{none}");
        codex.saw_call(&json!({"_meta": {"threadId": "thread-9"}}));
        let unloaded = codex.start_turn("hi").await.unwrap_err();
        assert!(
            unloaded.contains("hasn't loaded thread thread-9"),
            "{unloaded}"
        );

        let missing = std::env::temp_dir().join("switchboard-codex-no-daemon.sock");
        let codex = Codex::new(missing, PathBuf::from("/work/here"));
        let unreachable = codex.start_turn("hi").await.unwrap_err();
        assert!(unreachable.contains("can't reach"), "{unreachable}");
    }
}
