//! A whole session: the MCP server and delivery running together, from the
//! fake chat service to a fake Claude Code plugin over the real socket; and
//! the `switchboard mcp claude|codex` binary starting and stopping.

use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use switchboard::agent::AgentTool;
use switchboard::chat::Message;
use switchboard::claude::{ClaudeCode, socket_path};
use switchboard::config::{self, Config};
use switchboard::session::run;
use switchboard::tools::Tools;

use crate::claude::{Plugin, new_socket};
use crate::fake::{FakeService, message};
use crate::mcp::{Agent, connect};

/// Call a tool over MCP and return its JSON result.
async fn call(agent: &mut Agent, name: &str, arguments: Value) -> Value {
    let reply = agent
        .request("tools/call", json!({"name": name, "arguments": arguments}))
        .await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

/// A message sent now, after the test joined its chat.
fn from_them(id: &str) -> Message {
    let sent = config::now();
    Message {
        sent,
        ..message(id, "hi")
    }
}

#[tokio::test]
async fn a_message_reaches_the_plugin_and_the_tools_show_joins_and_unread() {
    let service = FakeService::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    let path = crate::config_file();
    let tools = Rc::new(Tools::new("linq", service, Config::load(&path).unwrap()));
    let socket = new_socket();
    let claude = ClaudeCode::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);
    let (mut agent, input, output) = connect();
    let record = path.with_file_name("delivered.json");

    let session = run(tools.clone(), claude, &record, input, output);
    let agent_and_chat = async {
        let chat_123 = json!({"provider": "linq", "chat_id": "chat-123"});
        call(&mut agent, "join", chat_123).await;
        tools.service().push("chat-456", from_them("msg-1"));
        tools.service().push("chat-123", from_them("msg-2"));

        let wake = plugin.next().await;
        let text = wake["text"].as_str().unwrap();
        assert!(
            text.contains(" chat_id=\"chat-123\" message_id=\"msg-2\" "),
            "{text}"
        );
        plugin.ack(wake["id"].as_str().unwrap()).await;

        let listed = call(&mut agent, "list_chats", json!({})).await;
        assert_eq!(
            listed["chats"],
            json!([
                {"provider": "linq", "chat_id": "chat-123", "title": null, "group": false, "joined": true, "unread": 0},
                {"provider": "linq", "chat_id": "chat-456", "title": null, "group": false, "joined": false, "unread": 1},
            ])
        );
        let chat_456 = json!({"provider": "linq", "chat_id": "chat-456"});
        call(&mut agent, "join", chat_456).await;
        let listed = call(&mut agent, "list_chats", json!({})).await;
        assert_eq!(listed["chats"][1]["joined"], true);
        assert_eq!(listed["chats"][1]["unread"], 0);
        // The agent tool closes switchboard's stdin when the session ends.
        drop(agent);
    };
    let (ran, ()) = tokio::join!(session, agent_and_chat);
    assert_eq!(ran, Ok(()));
    assert!(!socket.exists(), "the socket is removed on the way out");
}

/// An agent tool that never takes a wake and keeps the params of each tool
/// call it sees.
struct Watcher {
    calls: Rc<RefCell<Vec<Value>>>,
}

impl AgentTool for Watcher {
    async fn deliver(&self, _: &str) -> bool {
        std::future::pending().await
    }

    fn saw_call(&self, params: &Value) {
        self.calls.borrow_mut().push(params.clone());
    }
}

#[tokio::test]
async fn the_agent_tool_sees_each_tool_call() {
    let path = crate::config_file();
    let tools = Rc::new(Tools::new(
        "linq",
        FakeService::new(),
        Config::load(&path).unwrap(),
    ));
    let calls = Rc::default();
    let watcher = Watcher {
        calls: Rc::clone(&calls),
    };
    let (mut agent, input, output) = connect();
    let record = path.with_file_name("delivered.json");

    let session = run(tools, watcher, &record, input, output);
    let agent_calls = async {
        let params =
            json!({"name": "list_chats", "arguments": {}, "_meta": {"threadId": "thread-1"}});
        agent.request("tools/call", params).await;
        drop(agent);
    };
    let (ran, ()) = tokio::join!(session, agent_calls);

    assert_eq!(ran, Ok(()));
    let seen = calls.borrow();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["_meta"]["threadId"], "thread-1");
}

/// A home folder of its own, kept short enough for the socket path under it.
fn new_home(test: &str) -> PathBuf {
    let home = PathBuf::from(format!("/tmp/sb-{test}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(home.join("project")).unwrap();
    home
}

/// `switchboard mcp <agent>` started by this test process, as the agent
/// tool would start it, in `home/project`.
fn start_switchboard(home: &Path, agent: &str, path: &str) -> (Child, BufReader<ChildStdout>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_switchboard"))
        .args(["mcp", agent])
        .current_dir(home.join("project"))
        .env("HOME", home)
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (child, stdout)
}

/// Send one request and read its reply.
fn request(child: &mut Child, stdout: &mut BufReader<ChildStdout>, request: Value) -> Value {
    let stdin = child.stdin.as_mut().unwrap();
    writeln!(stdin, "{request}").unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

/// Wait up to five seconds for `done`.
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !done() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    done()
}

#[test]
fn a_folder_without_a_config_serves_the_tools_and_stays_idle() {
    for agent in ["claude", "codex"] {
        let home = new_home(&format!("idle-{agent}"));
        let (mut child, mut stdout) = start_switchboard(&home, agent, "/usr/bin:/bin");

        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_chats", "arguments": {}}});
        let reply = request(&mut child, &mut stdout, list);
        assert_eq!(reply["result"]["isError"], true, "{agent}");
        let error = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(error.contains("not_supported"), "{agent}: {error}");

        drop(child.stdin.take());
        assert!(child.wait().unwrap().success(), "{agent}");
        assert!(
            !home.join(".switchboard").exists(),
            "{agent}: no socket, no listener"
        );
    }
}

#[test]
fn sigterm_stops_the_linq_listener_and_removes_the_socket() {
    let home = new_home("sigterm");
    fs::write(home.join("project").join(config::FILE_NAME), "[linq]\n").unwrap();
    fs::create_dir_all(home.join(".linq")).unwrap();
    let linq_config = json!({"profiles": {"default": {"token": "fake-token"}}});
    fs::write(home.join(".linq/config.json"), linq_config.to_string()).unwrap();
    // A stand-in for the Linq CLI's listener, which notes the SIGINT that
    // makes the real one delete its webhook subscription.
    fs::create_dir_all(home.join("bin")).unwrap();
    let linq = home.join("bin/linq");
    let script = "#!/bin/sh\n\
         trap 'touch \"$HOME/interrupted\"; exit 0' INT\n\
         echo 'Listening for events'\n\
         while true; do sleep 0.05; done\n";
    // Written from a child shell, so this process never holds the script
    // open for writing: on Linux, a process another test starts meanwhile
    // would inherit that handle, and running the script would fail with
    // "Text file busy".
    let write = "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"";
    let written = Command::new("sh")
        .args(["-c", write, "sh", script])
        .arg(&linq)
        .status()
        .unwrap();
    assert!(written.success());

    let path = format!("{}:/usr/bin:/bin", home.join("bin").display());
    let (mut child, mut stdout) = start_switchboard(&home, "claude", &path);
    // This test process is the Claude Code that started switchboard.
    let socket = socket_path(&home, std::process::id());
    assert!(
        eventually(|| socket.exists()),
        "the plugin's socket is served"
    );
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(request(&mut child, &mut stdout, ping)["result"], json!({}));

    // Claude Code may still hold switchboard's stdin open when it signals it.
    let stdin = child.stdin.take();
    let pid = child.id().to_string();
    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(
        eventually(|| child.try_wait().unwrap().is_some()),
        "it exits"
    );
    assert!(child.wait().unwrap().success());
    drop(stdin);
    assert!(eventually(|| home.join("interrupted").exists()));
    assert!(!socket.exists());
}
