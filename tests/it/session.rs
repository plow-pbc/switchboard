//! A whole session: the MCP server and delivery running together, from the
//! fake chat service to a fake Claude Code plugin over the real socket; and
//! the `switchboard mcp claude|codex|pi` binary starting and stopping.

use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use switchboard::agent::AgentTool;
use switchboard::agent::plugin::{PluginSocket, socket_path};
use switchboard::config::{self, Config};
use switchboard::mcp::POLLING_INSTRUCTIONS;
use switchboard::provider::Message;
use switchboard::session::run;
use switchboard::tools::Tools;

use crate::fake::{FakeProvider, message};
use crate::mcp::{Agent, connect};
use crate::plugin::{Plugin, new_socket};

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
async fn a_message_reaches_the_plugin_and_the_tools_show_joins() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    service.add_chat("chat-456", None, false);
    let path = crate::config_file();
    let tools = Rc::new(Tools::new("linq", service, Config::load(&path).unwrap()));
    let socket = new_socket();
    let claude = PluginSocket::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);
    let (mut agent, input, output) = connect();

    let session = run(tools.clone(), claude, input, output);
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
                {"provider": "linq", "chat_id": "chat-123", "title": null, "group": false, "joined": true},
                {"provider": "linq", "chat_id": "chat-456", "title": null, "group": false, "joined": false},
            ])
        );
        let chat_456 = json!({"provider": "linq", "chat_id": "chat-456"});
        call(&mut agent, "join", chat_456).await;
        let listed = call(&mut agent, "list_chats", json!({})).await;
        assert_eq!(listed["chats"][1]["joined"], true);
        // The agent tool closes switchboard's stdin when the session ends.
        drop(agent);
    };
    let (ran, ()) = tokio::join!(session, agent_and_chat);
    assert_eq!(ran, Ok(()));
    assert!(!socket.exists(), "the socket is removed on the way out");
}

#[tokio::test]
async fn the_tools_answer_while_a_saved_chat_s_listener_starts() {
    let service = FakeProvider::new();
    service.add_chat("chat-123", None, false);
    // The listener a saved chat starts takes a while.
    let started = service.hold_next_call();
    let path = crate::config_file();
    fs::write(&path, "[linq]\njoined = [\"chat-123\"]\n").unwrap();
    let tools = Rc::new(Tools::new("linq", service, Config::load(&path).unwrap()));
    let socket = new_socket();
    let claude = PluginSocket::listen(socket.clone()).unwrap();
    let plugin = Plugin::new(&socket);
    let (mut agent, input, output) = connect();

    let session = run(tools.clone(), claude, input, output);
    let agent_and_chat = async {
        let listed = agent.request("tools/list", json!({})).await;
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 6);
        assert_eq!(tools.service().calls(), 1, "still starting");
        started.notify_one();
        tools.service().push("chat-123", from_them("msg-1"));
        let wake = plugin.next().await;
        assert!(wake["text"].as_str().unwrap().contains("msg-1"), "{wake}");
        plugin.ack(wake["id"].as_str().unwrap()).await;
        drop(agent);
    };
    let (ran, ()) = tokio::join!(session, agent_and_chat);
    assert_eq!(ran, Ok(()));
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
        FakeProvider::new(),
        Config::load(&path).unwrap(),
    ));
    let calls = Rc::default();
    let watcher = Watcher {
        calls: Rc::clone(&calls),
    };
    let (mut agent, input, output) = connect();

    let session = run(tools, watcher, input, output);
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

/// `switchboard mcp`, with `agent` after it if given, started by this test
/// process as the agent tool would start it, in `home/project`.
fn start_switchboard(
    home: &Path,
    agent: Option<&str>,
    path: &str,
) -> (Child, BufReader<ChildStdout>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_switchboard"))
        .arg("mcp")
        .args(agent)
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
    for agent in [Some("claude"), Some("codex"), Some("pi"), None] {
        let home = new_home(&format!("idle-{}", agent.unwrap_or("bare")));
        let (mut child, mut stdout) = start_switchboard(&home, agent, "/usr/bin:/bin");

        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "list_chats", "arguments": {}}});
        let reply = request(&mut child, &mut stdout, list);
        assert_eq!(reply["result"]["isError"], true, "{agent:?}");
        let error = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(error.contains("not_supported"), "{agent:?}: {error}");

        // Only bare mode speaks 2026-07-28, and it offers no events here.
        let meta = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}});
        let events = json!({"jsonrpc": "2.0", "id": 2, "method": "events/list",
            "params": {"_meta": meta}});
        let reply = request(&mut child, &mut stdout, events);
        match agent {
            None => assert_eq!(reply["result"]["events"], json!([])),
            Some(_) => assert_eq!(reply["error"]["code"], -32601, "{agent:?}"),
        }

        drop(child.stdin.take());
        assert!(child.wait().unwrap().success(), "{agent:?}");
        assert!(
            !home.join(".switchboard").exists(),
            "{agent:?}: no socket, no listener"
        );
    }
}

/// A home whose project folder sets up Linq, logged in to the Linq CLI,
/// with `script` standing in for the CLI. Returns the home and the `PATH`
/// that finds the stand-in.
fn linq_home(test: &str, script: &str) -> (PathBuf, String) {
    let home = new_home(test);
    fs::write(home.join("project").join(config::FILE_NAME), "[linq]\n").unwrap();
    fs::create_dir_all(home.join(".linq")).unwrap();
    let linq_config = json!({"profiles": {"default": {"token": "fake-token"}}});
    fs::write(home.join(".linq/config.json"), linq_config.to_string()).unwrap();
    fs::create_dir_all(home.join("bin")).unwrap();
    let linq = home.join("bin/linq");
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
    (home, path)
}

#[test]
fn bare_mcp_serves_the_linq_tools_without_a_listener() {
    // Running the stand-in at all would leave `ran` behind.
    let script = "#!/bin/sh\ntouch \"$HOME/ran\"\necho 'Listening for events'\nsleep 5\n";
    let (home, path) = linq_home("bare", script);
    let (mut child, mut stdout) = start_switchboard(&home, None, &path);

    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18"}});
    let reply = request(&mut child, &mut stdout, initialize);
    assert_eq!(reply["result"]["instructions"], POLLING_INSTRUCTIONS);
    let call = |id: u32, name: &str, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}})
    };
    let chat = json!({"provider": "linq", "chat_id": "chat-123"});
    let joined = request(&mut child, &mut stdout, call(2, "join", chat));
    assert_eq!(joined["result"]["isError"], false, "{joined}");
    let both = json!({"provider": "linq", "chat_id": "chat-123", "after": "msg-1", "cursor": "c"});
    let refused = request(&mut child, &mut stdout, call(3, "history", both));
    let error = refused["result"]["content"][0]["text"].as_str().unwrap();
    assert!(error.contains("invalid_argument"), "{error}");

    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let config = fs::read_to_string(home.join("project").join(config::FILE_NAME)).unwrap();
    assert!(
        config.starts_with("[linq]\njoined = [\"chat-123\"]\n\n[linq.joined_at]\nchat-123 = "),
        "the join is saved: {config}"
    );
    assert!(!home.join("ran").exists(), "the Linq CLI never ran");
    assert!(!home.join(".switchboard").exists(), "no wake");
}

#[test]
fn bare_mcp_with_a_saved_chat_never_listens() {
    // The stand-in for the Linq CLI and for npx, which runs the Board CLI.
    let script = "#!/bin/sh\ntouch \"$HOME/ran\"\nsleep 5\n";
    for provider in ["linq", "board"] {
        let (home, path) = linq_home(&format!("saved-{provider}-bare"), script);
        fs::copy(home.join("bin/linq"), home.join("bin/npx")).unwrap();
        let saved = format!("[{provider}]\njoined = [\"chat-123\"]\n");
        fs::write(home.join("project").join(config::FILE_NAME), saved).unwrap();
        let (mut child, mut stdout) = start_switchboard(&home, None, &path);

        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let tools = &request(&mut child, &mut stdout, list)["result"]["tools"];
        assert_eq!(tools.as_array().unwrap().len(), 6, "{provider}");

        drop(child.stdin.take());
        assert!(child.wait().unwrap().success(), "{provider}");
        assert!(!home.join("ran").exists(), "{provider}");
    }
}

#[tokio::test]
async fn one_session_in_a_folder_receives_until_it_exits_and_the_next_one_started_takes_over() {
    // A stand-in for npx, which runs the Board CLI: its `tail` gives where
    // it starts, then a post once the test says a channel is joined, and a
    // second later so its whole-second time is after that join.
    let script = r#"#!/bin/sh
echo "$*" >> "$HOME/runs"
case "$*" in
*whoami*) echo '{"actor":"user-123+bot"}';;
*tail*) echo '{"cursor":"cursor-0","type":"channel.created","message":null}'
  until [ -e "$HOME/joined" ]; do sleep 0.05; done
  sleep 1
  printf '{"cursor":"cursor-1","type":"message.posted","message":{"id":"msg-1","channel":"room","text":"hi","re":null,"replyTo":null,"createdAt":"%s","by":{"actor":"user-456"},"author":{"handle":"user-456"},"attachments":[]}}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  sleep 5;;
*read*) echo '{"threads":[]}';;
*channels*) echo '{"channels":[]}';;
*) exit 1;;
esac
"#;
    let (home, path) = linq_home("board-one", script);
    fs::copy(home.join("bin/linq"), home.join("bin/npx")).unwrap();
    let project = home.join("project");
    // No chat saved: the first session listens anyway, for another's join.
    fs::write(project.join(config::FILE_NAME), "[board]\n").unwrap();
    // Each through a shell of its own, so each has its own plugin socket.
    // Started once the one before answers, by when it has tried the lock.
    let start = || {
        let mut child = Command::new("sh")
            .args(["-c", "\"$0\" mcp claude; exit $?"])
            .arg(env!("CARGO_BIN_EXE_switchboard"))
            .current_dir(&project)
            .env("HOME", &home)
            .env("PATH", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
        let reply = request(&mut child, &mut stdout, initialize);
        let instructions = reply["result"]["instructions"].as_str().unwrap().to_owned();
        (child, stdout, instructions)
    };
    let tails = || {
        fs::read_to_string(home.join("runs"))
            .unwrap_or_default()
            .matches("tail")
            .count()
    };
    let receives = async |child: &Child| {
        let plugin = Plugin::new(&socket_path(&home, "claude", child.id()));
        let wake = plugin.next().await;
        let text = wake["text"].as_str().unwrap();
        assert!(
            text.contains(" chat_id=\"room\" message_id=\"msg-1\" "),
            "{text}"
        );
        plugin.ack(wake["id"].as_str().unwrap()).await;
    };
    let elsewhere = "Another switchboard session in this folder receives";

    let (mut first, _, said) = start();
    assert!(!said.contains(elsewhere), "{said}");
    let (mut second, mut second_out, said) = start();
    assert!(said.contains(elsewhere), "{said}");
    // The second's tools work, and its join reaches the first, which listened
    // with nothing saved; the second never listens itself.
    let call = |id: u32, name: &str, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}})
    };
    let listed = request(
        &mut second,
        &mut second_out,
        call(2, "list_chats", json!({})),
    );
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    let room = json!({"provider": "board", "chat_id": "room"});
    let joined = request(&mut second, &mut second_out, call(3, "join", room));
    let text = joined["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(elsewhere), "{joined}");
    fs::write(home.join("joined"), "").unwrap();
    receives(&first).await;
    assert_eq!(tails(), 1);

    // Once the first exits, the second still doesn't take over; a session
    // started after it does.
    drop(first.stdin.take());
    assert!(first.wait().unwrap().success());
    let (third, _, said) = start();
    assert!(!said.contains(elsewhere), "{said}");
    receives(&third).await;
    assert_eq!(tails(), 2);
    for mut child in [second, third] {
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn dir_serves_the_named_folder_from_anywhere() {
    let (home, path) = linq_home("dir", "#!/bin/sh\nsleep 5\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_switchboard"))
        .arg("mcp")
        .arg("--dir")
        .arg(home.join("project"))
        .current_dir(&home)
        .env("HOME", &home)
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let join = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "join", "arguments": {"provider": "linq", "chat_id": "chat-123"}}});
    let joined = request(&mut child, &mut stdout, join);
    assert_eq!(joined["result"]["isError"], false, "{joined}");

    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn dir_that_is_not_a_folder_fails() {
    let home = new_home("dir-bad");
    let file = home.join("project").join(config::FILE_NAME);
    fs::write(&file, "[linq]\n").unwrap();
    for dir in [home.join("missing"), file] {
        let out = Command::new(env!("CARGO_BIN_EXE_switchboard"))
            .arg("mcp")
            .arg("-C")
            .arg(&dir)
            .env("HOME", &home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success());
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(
            error.contains(&format!("can't serve {}", dir.display())),
            "{error}"
        );
    }
}

#[test]
fn signed_out_the_session_starts_and_join_says_so() {
    let home = new_home("signed-out");
    fs::write(home.join("project").join(config::FILE_NAME), "[linq]\n").unwrap();
    let (mut child, mut stdout) = start_switchboard(&home, Some("claude"), "/usr/bin:/bin");

    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18"}});
    let reply = request(&mut child, &mut stdout, initialize);
    assert!(reply["result"]["instructions"].is_string(), "{reply}");
    let join = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "join", "arguments": {"provider": "linq", "chat_id": "chat-123"}}});
    let reply = request(&mut child, &mut stdout, join);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let error = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        error.contains("operation_failed")
            && error.contains("`linq signup`")
            && error.contains("`linq login --token YOUR_API_TOKEN`"),
        "{error}"
    );

    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

#[test]
fn sigterm_stops_the_linq_listener_and_removes_the_socket() {
    // A stand-in for the Linq CLI's listener, which notes the SIGINT that
    // makes the real one delete its webhook subscription.
    let script = "#!/bin/sh\n\
         trap 'touch \"$HOME/interrupted\"; exit 0' INT\n\
         echo 'Listening for events'\n\
         while true; do sleep 0.05; done\n";
    for agent in ["claude", "pi"] {
        let (home, path) = linq_home(&format!("sigterm-{agent}"), script);
        let (mut child, mut stdout) = start_switchboard(&home, Some(agent), &path);
        // This test process is the agent tool that started switchboard.
        let socket = socket_path(&home, agent, std::process::id());
        assert!(
            eventually(|| socket.exists()),
            "{agent}: the plugin's socket is served"
        );
        assert_eq!(ack(&socket), "HTTP/1.1 204 No Content\r\n", "{agent}");
        let run = fs::read_dir(socket.parent().unwrap()).unwrap();
        assert_eq!(run.count(), 1, "{agent}: one socket, its own");
        let join = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "join", "arguments": {"provider": "linq", "chat_id": "chat-123"}}});
        let joined = request(&mut child, &mut stdout, join);
        assert_eq!(joined["result"]["isError"], false, "{agent}: {joined}");

        // The agent tool may still hold switchboard's stdin open when it
        // signals it.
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
}

/// Acknowledge a wake on `socket` as a plugin does, returning the status
/// line of the answer.
fn ack(socket: &Path) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    let request = "POST /ack HTTP/1.1\r\nHost: switchboard\r\nContent-Length: 6\r\n\r\nwake-1";
    stream.write_all(request.as_bytes()).unwrap();
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).unwrap();
    status
}
