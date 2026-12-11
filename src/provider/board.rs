//! Vercel Board through its CLI: a chat is a Board channel, and each action
//! or read is one run of the CLI with `--json`, which holds the login. New
//! posts come from a long-running `tail --json`, one event per line.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Mutex, Notify, OnceCell};

use crate::config;
use crate::error::{Code, ToolError};
use crate::provider::{Attachment, Chat, Inbound, Listing, Message, Page, Provider, instant};

pub struct BoardProvider {
    /// The CLI and the arguments every run starts with.
    cli: Vec<String>,
    /// Whether `listen` starts `tail`.
    receiving: bool,
    /// This session's actor ID, its login plus its profile: what that
    /// posted is from `"me"`.
    me: OnceCell<String>,
    tail: OnceCell<Mutex<Tail>>,
    started: Notify,
    /// Set once `tail` has started, so the next `receive` catches up on
    /// what was posted before its starting point.
    catch_up: Cell<bool>,
}

impl BoardProvider {
    /// Board as the `[board]` table of the config at `path` sets it up. The
    /// profile (`as`) keeps the agent's posts apart from its person's, who
    /// has the same login.
    pub fn new(path: &Path, receiving: bool) -> Result<BoardProvider, String> {
        let mut cli = ["npx", "--yes", "@vercel/board"].map(String::from).to_vec();
        if let Some(scope) = config::setting(path, "board", "scope")? {
            cli.extend(["--scope".to_owned(), scope]);
        }
        let profile = config::setting(path, "board", "as")?;
        let profile = profile.unwrap_or_else(|| "switchboard".to_owned());
        cli.extend(["--as".to_owned(), profile]);
        Ok(BoardProvider::with(cli, receiving))
    }

    fn with(cli: Vec<String>, receiving: bool) -> BoardProvider {
        BoardProvider {
            cli,
            receiving,
            me: OnceCell::new(),
            tail: OnceCell::new(),
            started: Notify::new(),
            catch_up: Cell::new(false),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.cli[0]);
        command.args(&self.cli[1..]).args(args).arg("--json");
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        command
    }

    /// Run the CLI with `input` on stdin and read its answer. Once it has
    /// started, a failure is `failure`: `OutcomeUnknown` for a write, which
    /// may have happened anyway. The CLI explains one as `{ "message": … }`
    /// on stderr.
    async fn run<T: DeserializeOwned>(
        &self,
        args: &[&str],
        input: &str,
        failure: Code,
    ) -> Result<T, ToolError> {
        #[derive(Deserialize)]
        struct Failure {
            message: String,
            reason: Option<String>,
        }
        let mut child = self.command(args).spawn().map_err(|e| {
            let message = format!("Couldn't run the Board CLI: {e}.");
            ToolError::new(Code::OperationFailed, message)
        })?;
        let failed = |message| ToolError::new(failure, message);
        let broke = |e| failed(format!("The Board CLI failed: {e}."));
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(input.as_bytes()).await.map_err(broke)?;
        drop(stdin);
        let output = child.wait_with_output().await.map_err(broke)?;
        if !output.status.success() {
            let Ok(failure) = serde_json::from_slice::<Failure>(&output.stderr) else {
                let message = String::from_utf8_lossy(&output.stderr);
                return Err(failed(format!("Board: {message}")));
            };
            let message = format!("Board: {}", failure.message);
            return Err(match failure.reason.as_deref() {
                Some("message_not_found") => ToolError::new(Code::NotFound, message),
                _ => failed(message),
            });
        }
        let unreadable = |e| failed(format!("Couldn't read the Board CLI's answer: {e}."));
        serde_json::from_slice(&output.stdout).map_err(unreadable)
    }

    async fn me(&self) -> Result<&str, ToolError> {
        let whoami = async || {
            let whoami: Actor = self.run(&["whoami"], "", Code::OperationFailed).await?;
            Ok::<_, ToolError>(whoami.actor)
        };
        Ok(self.me.get_or_try_init(whoami).await?)
    }

    async fn message(&self, posted: Posted) -> Result<Message, ToolError> {
        let me = posted.by.actor == self.me().await?;
        Ok(Message {
            id: posted.id,
            from: if me {
                "me".to_owned()
            } else {
                posted.author.handle
            },
            sent: posted.created_at,
            text: posted.text,
            reply_to: posted.reply_to.or(posted.re),
            // Attachments aren't downloaded.
            files: vec![Attachment::Unavailable; posted.attachments.len()],
            reactions: vec![],
        })
    }
}

/// A message as the CLI prints it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Posted {
    id: String,
    channel: String,
    text: String,
    /// The thread's root, for a reply.
    re: Option<String>,
    /// The message replied to, when it isn't the root.
    reply_to: Option<String>,
    created_at: String,
    by: Actor,
    author: Handle,
    attachments: Vec<Value>,
}

/// A channel's threads as `read <channel>` prints them.
#[derive(Deserialize)]
struct Threads {
    threads: Vec<Thread>,
    older: Option<String>,
}

/// One thread as `read <channel>` sums it up: its root, how many replies it
/// has, and the latest of them.
#[derive(Deserialize)]
struct Thread {
    message: Posted,
    replies: usize,
    last: Option<Posted>,
}

/// One thread as `read <id>` prints it: its root and its replies.
#[derive(Deserialize)]
struct Whole {
    message: Posted,
    replies: Vec<Posted>,
}

/// The most replies `read <id>` lists, the newest, and threads `read
/// <channel> --after` lists, the oldest by latest activity.
const MOST: usize = 500;

#[derive(Deserialize)]
struct Actor {
    actor: String,
}

#[derive(Deserialize)]
struct Handle {
    handle: String,
}

/// One event `tail` prints.
#[derive(Deserialize)]
struct Event {
    cursor: String,
    #[serde(rename = "type")]
    kind: String,
    message: Option<Posted>,
}

/// How long `tail` may take to print the board's newest event. A board
/// with no events has none to print.
const NEWEST_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(5)
};

/// A running `tail --json`, and the last event's cursor, where a restart
/// goes on from.
struct Tail {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    cursor: Option<String>,
}

impl Tail {
    /// Start `tail` after `cursor`, or else at the board's newest event:
    /// it prints that first, which only gives where it starts, so this
    /// returns once nothing new can be missed. On a board with no events it
    /// returns after `NEWEST_WAIT`, with no cursor.
    async fn start(service: &BoardProvider, cursor: Option<String>) -> std::io::Result<Tail> {
        let mut args = vec!["tail"];
        match &cursor {
            Some(cursor) => args.extend(["--after", cursor]),
            None => args.extend(["--last", "1"]),
        }
        // A process group of its own, so stopping it stops npx's child too.
        let mut child = service
            .command(&args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
        let cursor = match cursor {
            Some(cursor) => Some(cursor),
            None => match tokio::time::timeout(NEWEST_WAIT, lines.next_line()).await {
                Ok(newest) => {
                    let newest = newest?.unwrap_or_default();
                    Some(serde_json::from_str::<Event>(&newest)?.cursor)
                }
                Err(_) => None,
            },
        };
        Ok(Tail {
            child,
            lines,
            cursor,
        })
    }
}

impl Drop for Tail {
    fn drop(&mut self) {
        // With the `kill` command: sending a signal directly needs unsafe code.
        if let Some(id) = self.child.id() {
            let group = format!("-{id}");
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &group])
                .status();
        }
    }
}

impl Provider for BoardProvider {
    /// The board's channels: everyone on the team can post in each.
    async fn list_chats(&self, page: Page) -> Result<Listing<Chat>, ToolError> {
        #[derive(Deserialize)]
        struct Channels {
            channels: Vec<Channel>,
            next: Option<String>,
        }
        #[derive(Deserialize)]
        struct Channel {
            path: String,
        }
        let limit = page.limit.to_string();
        let mut args = vec!["channels", "--limit", &limit];
        args.extend(page.cursor.iter().flat_map(|c| ["--after", c.as_str()]));
        let listed: Channels = self.run(&args, "", Code::OperationFailed).await?;
        let chat = |channel: Channel| Chat {
            id: channel.path,
            title: None,
            group: true,
        };
        Ok(Listing {
            items: listed.channels.into_iter().map(chat).collect(),
            next_cursor: listed.next,
        })
    }

    /// A reply in `reply_to`'s thread, or else a new thread in the channel,
    /// which the first post creates.
    async fn send(
        &self,
        chat_id: &str,
        text: Option<&str>,
        reply_to: Option<&str>,
        files: &[PathBuf],
        effect: Option<&str>,
    ) -> Result<String, ToolError> {
        #[derive(Deserialize)]
        struct Sent {
            message: Posted,
        }
        if effect.is_some() {
            return Err(ToolError::new(Code::NotSupported, "Board has no effects."));
        }
        let mut args = vec!["post", reply_to.unwrap_or(chat_id), "--file", "-"];
        let files: Vec<_> = files.iter().map(|file| file.to_string_lossy()).collect();
        args.extend(files.iter().flat_map(|file| ["--attach", file]));
        let text = text.unwrap_or_default();
        let sent: Sent = self.run(&args, text, Code::OutcomeUnknown).await?;
        Ok(sent.message.id)
    }

    /// Board reacts by message ID alone, so `chat_id` is not used.
    async fn react(
        &self,
        _chat_id: &str,
        message_id: &str,
        emoji: &str,
        remove: bool,
    ) -> Result<(), ToolError> {
        let mut args = vec!["react", message_id, emoji];
        args.extend(remove.then_some("--remove"));
        let reacted = self.run::<Value>(&args, "", Code::OutcomeUnknown).await;
        reacted.map(drop)
    }

    /// The channel's latest `limit` threads, each as its root and latest
    /// reply: the CLI lists a channel by thread, without earlier replies.
    async fn history(&self, chat_id: &str, page: Page) -> Result<Listing<Message>, ToolError> {
        let limit = page.limit.to_string();
        let mut args = vec!["read", chat_id, "--limit", &limit];
        args.extend(page.cursor.iter().flat_map(|c| ["--before", c.as_str()]));
        let read: Threads = self.run(&args, "", Code::OperationFailed).await?;
        let mut items = Vec::new();
        for thread in read.threads {
            for posted in std::iter::once(thread.message).chain(thread.last) {
                items.push(self.message(posted).await?);
            }
        }
        items.sort_by_key(|message| (instant(&message.sent), message.id.clone()));
        Ok(Listing {
            items,
            next_cursor: read.older,
        })
    }

    /// The oldest `limit` messages after `after`, replies included, in
    /// `history`'s order: by time, then ID. `read <channel> --after` finds
    /// the threads with activity since; one with replies its summary leaves
    /// out is read whole.
    async fn history_after(
        &self,
        chat_id: &str,
        after: &str,
        limit: usize,
    ) -> Result<Vec<Message>, ToolError> {
        let key = |posted: &Posted| (instant(&posted.created_at), posted.id.clone());
        let failure = Code::OperationFailed;
        let most = MOST.to_string();
        // A full page may leave out messages after `after`, so it can't be
        // used without a gap.
        let too_many = || {
            let message = format!("Board history reached the {MOST}-item read limit.");
            ToolError::new(failure, message).with_next("Read history without after.")
        };
        let whole = async |id: &str| {
            let read: Whole = self
                .run(&["read", id, "--limit", &most], "", failure)
                .await?;
            if read.replies.len() >= MOST {
                return Err(too_many());
            }
            Ok((read.message, read.replies))
        };
        let (root, replies) = whole(after).await?;
        let anchor = std::iter::once(root)
            .chain(replies)
            .find(|posted| posted.id == after)
            .ok_or_else(|| ToolError::new(Code::NotFound, "Board has no such message."))?;
        let args = ["read", chat_id, "--after", after, "--limit", &most];
        let read: Threads = self.run(&args, "", failure).await?;
        if read.threads.len() >= MOST {
            return Err(too_many());
        }
        let mut newer = Vec::new();
        for thread in read.threads {
            // What a thread got after the listing waits for the next call,
            // since threads started meanwhile aren't in it.
            let latest = key(thread.last.as_ref().unwrap_or(&thread.message));
            let (root, replies) = if thread.replies > 1 {
                whole(&thread.message.id).await?
            } else {
                (thread.message, thread.last.into_iter().collect())
            };
            let posts = std::iter::once(root).chain(replies);
            newer.extend(posts.filter(|p| key(p) > key(&anchor) && key(p) <= latest));
        }
        newer.sort_by_key(key);
        let mut items = Vec::new();
        for posted in newer.into_iter().take(limit) {
            items.push(self.message(posted).await?);
        }
        Ok(items)
    }

    async fn typing(&self, _chat_id: &str, on: bool) -> Result<(), ToolError> {
        match on {
            true => Err(ToolError::new(Code::NotSupported, "Board has no typing.")),
            false => Ok(()),
        }
    }

    /// Starts `tail` once, in a receiving service, after checking with
    /// `whoami` that the CLI reaches the board.
    async fn listen(&self) -> Result<(), ToolError> {
        if !self.receiving || self.tail.initialized() {
            return Ok(());
        }
        self.me().await?;
        let start = async || {
            let tail = Tail::start(self, None).await.map_err(|e| {
                let message = format!("Couldn't start the Board CLI's tail: {e}.");
                ToolError::new(Code::OperationFailed, message)
            })?;
            Ok::<_, ToolError>(Mutex::new(tail))
        };
        self.tail.get_or_try_init(start).await?;
        self.catch_up.set(true);
        self.started.notify_one();
        Ok(())
    }

    /// The next post `tail` prints. A `tail` that exits starts again after
    /// the last event it printed.
    async fn receive(&self) -> Inbound {
        let tail = loop {
            match self.tail.get() {
                Some(tail) => break tail,
                None => self.started.notified().await,
            }
        };
        let mut tail = tail.lock().await;
        if self.catch_up.replace(false) {
            return Inbound::CatchUp;
        }
        loop {
            let Ok(Some(line)) = tail.lines.next_line().await else {
                // A pause, so a CLI that fails at once doesn't spin.
                tokio::time::sleep(Duration::from_secs(1)).await;
                // Without a cursor, the restart may take a new post as where it
                // starts, so the caller catches up.
                let resumes = tail.cursor.is_some();
                match Tail::start(self, tail.cursor.clone()).await {
                    Ok(restarted) if resumes => *tail = restarted,
                    Ok(restarted) => {
                        *tail = restarted;
                        return Inbound::CatchUp;
                    }
                    Err(error) => eprintln!("switchboard: couldn't restart Board's tail: {error}"),
                }
                continue;
            };
            let Ok(event) = serde_json::from_str::<Event>(&line) else {
                continue;
            };
            tail.cursor = Some(event.cursor);
            let Some(posted) = event.message.filter(|_| event.kind == "message.posted") else {
                continue;
            };
            let chat_id = posted.channel.clone();
            match self.message(posted).await {
                Ok(message) => return Inbound::Message { chat_id, message },
                Err(error) => eprintln!("switchboard: {}", error.message),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::tests::{test_folder, write_script};

    /// A fake Board CLI in a fresh folder: a shell script that saves each
    /// run's arguments to `args`, answers `whoami` as `user-123+bot`, and
    /// otherwise runs `rest`.
    fn fake_board(name: &str, rest: &str) -> (BoardProvider, PathBuf) {
        let folder = test_folder(name);
        std::fs::create_dir_all(&folder).unwrap();
        let script = folder.join("board");
        let body = format!(
            "#!/bin/sh\ncd '{}'\necho \"$*\" >> args\n\
             case \"$*\" in *whoami*) echo '{{\"actor\":\"user-123+bot\"}}'; exit 0;; esac\n{rest}\n",
            folder.display()
        );
        write_script(&script, &body);
        let cli = vec![
            script.to_string_lossy().into_owned(),
            "--as".into(),
            "bot".into(),
        ];
        (BoardProvider::with(cli, true), folder)
    }

    /// A message as the CLI prints it, posted by `by`.
    fn posted(id: &str, by: &str, created_at: &str) -> String {
        format!(
            r#"{{"id":"{id}","channel":"room","text":"text of {id}","re":null,"replyTo":null,"createdAt":"{created_at}","by":{{"actor":"{by}"}},"author":{{"handle":"{by}"}},"attachments":[]}}"#
        )
    }

    fn event(cursor: &str, kind: &str, message: &str) -> String {
        format!(r#"{{"cursor":"{cursor}","type":"{kind}","message":{message}}}"#)
    }

    #[tokio::test]
    async fn send_replies_in_the_thread_with_the_text_on_stdin() {
        let answer = format!(r#"{{"message":{}}}"#, posted("msg-2", "user-123+bot", "t"));
        let rest = format!("cat > text\necho '{answer}'");
        let (service, folder) = fake_board("board-send", &rest);

        let sent = service.send("room", Some("**hi**"), Some("msg-1"), &[], None);

        assert_eq!(sent.await.unwrap(), "msg-2");
        let args = std::fs::read_to_string(folder.join("args")).unwrap();
        assert_eq!(args, "--as bot post msg-1 --file - --json\n");
        assert_eq!(
            std::fs::read_to_string(folder.join("text")).unwrap(),
            "**hi**"
        );
    }

    #[tokio::test]
    async fn history_lists_each_thread_s_root_and_latest_reply_oldest_first() {
        let thread = |root: &str, last: &str| {
            let replies = usize::from(last != "null");
            format!(r#"{{"message":{root},"replies":{replies},"last":{last}}}"#)
        };
        let threads = [
            thread(&posted("msg-2", "user-456", "2026-12-04T18:05:00Z"), "null"),
            thread(
                &posted("msg-1", "user-456", "2026-12-04T18:00:00Z"),
                &posted("msg-3", "user-123+bot", "2026-12-04T18:10:00Z"),
            ),
        ];
        let rest = format!(
            r#"echo '{{"threads":[{}],"older":"page-2"}}'"#,
            threads.join(",")
        );
        let (service, _) = fake_board("board-history", &rest);

        let page = Page {
            limit: 20,
            cursor: None,
        };
        let history = service.history("room", page).await.unwrap();

        let read: Vec<_> = history.items.iter().map(|m| (&*m.id, &*m.from)).collect();
        assert_eq!(
            read,
            [
                ("msg-1", "user-456"),
                ("msg-2", "user-456"),
                ("msg-3", "me")
            ]
        );
        assert_eq!(history.next_cursor.as_deref(), Some("page-2"));
    }

    #[tokio::test]
    async fn history_after_lists_newer_messages_and_replies_across_threads_oldest_first() {
        // msg-2 is a reply in msg-1's thread. Since then: a reply there
        // (msg-4), a new thread (msg-3, with reply msg-5), and a reply
        // (msg-6) in a thread older than all of them (msg-0).
        let at = |minute: u32| format!("2026-12-04T18:{minute:02}:00Z");
        let post = |id: &str, minute| posted(id, "user-456", &at(minute));
        let whole = format!(
            r#"{{"message":{},"replies":[{},{}]}}"#,
            post("msg-1", 1),
            post("msg-2", 2),
            post("msg-4", 4)
        );
        let thread = |root: &str, replies, last: &str| {
            format!(r#"{{"message":{root},"replies":{replies},"last":{last}}}"#)
        };
        let threads = [
            thread(&post("msg-1", 1), 2, &post("msg-4", 4)),
            thread(&post("msg-3", 3), 1, &post("msg-5", 5)),
            thread(&post("msg-0", 0), 1, &post("msg-6", 6)),
        ];
        let rest = format!(
            "case \"$*\" in
             *'read msg-2 '*|*'read msg-1 '*) echo '{whole}';;
             *'read room --after msg-2 '*) echo '{{\"threads\":[{}]}}';;
             *) exit 1;;
esac",
            threads.join(",")
        );
        let (service, folder) = fake_board("board-after", &rest);

        let newer = service.history_after("room", "msg-2", 3).await.unwrap();

        let ids: Vec<_> = newer.iter().map(|message| &*message.id).collect();
        assert_eq!(ids, ["msg-3", "msg-4", "msg-5"]);
        let args = std::fs::read_to_string(folder.join("args")).unwrap();
        assert!(args.contains("read msg-1 --limit 500"), "{args}");
        assert!(
            !args.contains("read msg-3"),
            "a summary that shows every reply is enough"
        );
    }

    #[tokio::test]
    async fn history_after_leaves_replies_posted_after_the_listing_for_the_next_call() {
        // The listing sees msg-1's thread up to msg-2 and msg-3's up to
        // msg-5. msg-1's thread is read whole, then gets msg-6; msg-3's is
        // read after that, with msg-7. Returning msg-7 would let the next
        // call skip msg-6, as it would a thread started after the listing.
        let at = |minute: u32| format!("2026-12-04T18:{minute:02}:00Z");
        let post = |id: &str, minute| posted(id, "user-456", &at(minute));
        let whole = |root: String, replies: &[String]| {
            format!(r#"{{"message":{root},"replies":[{}]}}"#, replies.join(","))
        };
        let thread = |root: String, last: String| {
            format!(r#"{{"message":{root},"replies":2,"last":{last}}}"#)
        };
        let rest = format!(
            "case \"$*\" in\n\
             *'read msg-0 '*) echo '{}';;\n\
             *'read msg-1 '*) echo '{}';;\n\
             *'read msg-3 '*) echo '{}';;\n\
             *) echo '{{\"threads\":[{},{}]}}';;\nesac",
            whole(post("msg-0", 0), &[]),
            whole(post("msg-1", 1), &[post("msg-1a", 1), post("msg-2", 2)]),
            whole(
                post("msg-3", 3),
                &[post("msg-4", 4), post("msg-5", 5), post("msg-7", 7)]
            ),
            thread(post("msg-1", 1), post("msg-2", 2)),
            thread(post("msg-3", 3), post("msg-5", 5)),
        );
        let (service, _) = fake_board("board-after-race", &rest);

        let newer = service.history_after("room", "msg-0", 20).await.unwrap();

        let ids: Vec<_> = newer.iter().map(|message| &*message.id).collect();
        assert_eq!(ids, ["msg-1", "msg-1a", "msg-2", "msg-3", "msg-4", "msg-5"]);
    }

    #[tokio::test]
    async fn history_after_rejects_full_pages() {
        // At the CLI's limit, a thread read whole (here the one `after` is
        // in) or the channel listing may leave out what came after.
        let post = |id: &str| posted(id, "user-456", "2026-12-04T18:00:00Z");
        let replies = vec![post("msg-2"); MOST].join(",");
        let long_thread = format!(r#"{{"message":{},"replies":[{replies}]}}"#, post("msg-1"));
        let thread = format!(r#"{{"message":{},"replies":0,"last":null}}"#, post("msg-1"));
        let full_listing = format!(
            "case \"$*\" in\n\
             *'read msg-0 '*) echo '{{\"message\":{},\"replies\":[]}}';;\n\
             *) echo '{{\"threads\":[{}]}}';;\nesac",
            post("msg-0"),
            vec![thread; MOST].join(",")
        );
        let cases = [
            ("board-after-long", format!("echo '{long_thread}'")),
            ("board-after-full", full_listing),
        ];
        for (name, rest) in cases {
            let (service, _) = fake_board(name, &rest);

            let error = service.history_after("room", "msg-0", 20).await;

            let error = error.unwrap_err();
            assert_eq!(error.code, Code::OperationFailed, "{name}");
            assert!(error.message.contains("read limit"), "{name}");
        }
    }

    #[tokio::test]
    async fn history_after_a_missing_message_is_not_found() {
        let failure = r#"{"reason":"message_not_found","message":"no such message"}"#;
        let (service, _) = fake_board(
            "board-after-missing",
            &format!("echo '{failure}' >&2\nexit 1"),
        );

        let error = service
            .history_after("room", "msg-9", 20)
            .await
            .unwrap_err();

        assert_eq!(error.code, Code::NotFound);
    }

    #[tokio::test]
    async fn a_failed_post_may_have_been_posted() {
        let failure = r#"{"message":"the board didn't answer"}"#;
        let (service, _) = fake_board("board-post-fails", &format!("echo '{failure}' >&2\nexit 1"));

        let error = service
            .send("room", Some("hi"), None, &[], None)
            .await
            .unwrap_err();

        assert_eq!(error.code, Code::OutcomeUnknown);
    }

    #[tokio::test]
    async fn tail_starts_from_the_newest_event_and_resumes_after_the_last_one() {
        // The first run takes a moment to print the board's newest event,
        // which sets where it starts; then a post by someone else, sent
        // while the caller caught up; then it exits. The run after it
        // prints this session's own post.
        let at = "2026-12-04T18:00:00Z";
        let rest = format!(
            "if [ -e started ]; then echo '{}'; sleep 5; fi\n\
             touch started\nsleep 0.1\ntouch positioned\necho '{}'\necho '{}'",
            event(
                "cursor-2",
                "message.posted",
                &posted("msg-2", "user-123+bot", at)
            ),
            event(
                "cursor-0",
                "message.posted",
                &posted("msg-0", "user-456", at)
            ),
            event(
                "cursor-1",
                "message.posted",
                &posted("msg-1", "user-456", at)
            ),
        );
        let (service, folder) = fake_board("board-tail", &rest);

        service.listen().await.unwrap();

        assert!(
            folder.join("positioned").exists(),
            "listen waits for the start"
        );
        assert_eq!(service.receive().await, Inbound::CatchUp);
        let mut received = Vec::new();
        for _ in 0..2 {
            let Inbound::Message { chat_id, message } = service.receive().await else {
                panic!("expected a message");
            };
            received.push(format!("{chat_id} {} {}", message.id, message.from));
        }
        assert_eq!(received, ["room msg-1 user-456", "room msg-2 me"]);
        let args = std::fs::read_to_string(folder.join("args")).unwrap();
        assert!(args.contains("tail --last 1 --json"), "{args}");
        assert!(args.contains("tail --after cursor-1 --json"), "{args}");
    }

    #[tokio::test]
    async fn on_a_board_with_no_events_tail_starts_without_waiting_for_one() {
        // `--last 1` prints nothing until the board's first post.
        let at = "2026-12-04T18:00:00Z";
        let first = event(
            "cursor-1",
            "message.posted",
            &posted("msg-1", "user-456", at),
        );
        // A run after the first, which would resume after msg-1, prints nothing.
        let rest = format!(
            "if [ -e started ]; then sleep 5; fi\ntouch started\nsleep 1\necho '{first}'\nsleep 5"
        );
        let (service, _) = fake_board("board-empty", &rest);

        service.listen().await.unwrap();

        assert_eq!(service.receive().await, Inbound::CatchUp);
        let received = tokio::time::timeout(Duration::from_secs(3), service.receive());
        let Ok(Inbound::Message { message, .. }) = received.await else {
            panic!("expected a message");
        };
        assert_eq!(message.id, "msg-1");
    }

    #[tokio::test]
    async fn a_restart_without_a_cursor_catches_up() {
        // The first run prints nothing and exits; the restart prints a post
        // at once, which it takes as where it starts.
        let at = "2026-12-04T18:00:00Z";
        let post = event(
            "cursor-1",
            "message.posted",
            &posted("msg-1", "user-456", at),
        );
        let rest =
            format!("if [ -e started ]; then echo '{post}'; sleep 5; fi\ntouch started\nsleep 0.5");
        let (service, _) = fake_board("board-restart-catch-up", &rest);
        service.listen().await.unwrap();
        assert_eq!(service.receive().await, Inbound::CatchUp);

        let received = tokio::time::timeout(Duration::from_secs(3), service.receive());

        assert_eq!(received.await, Ok(Inbound::CatchUp));
    }

    /// An agent tool that takes every wake and keeps it.
    #[derive(Default)]
    struct Agent(std::cell::RefCell<Vec<String>>);

    impl crate::agent::AgentTool for Agent {
        async fn deliver(&self, wake: &str) -> bool {
            self.0.borrow_mut().push(wake.to_owned());
            true
        }
    }

    #[tokio::test]
    async fn a_session_with_a_saved_channel_listens_and_catches_up_from_its_start() {
        // The session starts at 18:02. Before then: msg-1, a thread's root.
        // While it started: msg-2, that thread's latest reply, which also
        // comes live; and msg-3, a new thread.
        let at = |time: &str| format!("2026-12-04T18:{time}Z");
        let thread = |root: String, replies: usize, last: String| {
            format!(r#"{{"message":{root},"replies":{replies},"last":{last}}}"#)
        };
        let reply = posted("msg-2", "user-456", &at("02:11"));
        let threads = [
            thread(posted("msg-1", "user-456", &at("00:00")), 1, reply.clone()),
            thread(posted("msg-3", "user-456", &at("02:20")), 0, "null".into()),
        ];
        let newest = event(
            "cursor-0",
            "message.posted",
            &posted("msg-0", "user-456", &at("00:00")),
        );
        let rest = format!(
            "case \"$*\" in\n\
             *tail*) echo '{newest}'; echo '{}'; sleep 5;;\n\
             *'read room '*) echo '{{\"threads\":[{}]}}';;\n\
             *) exit 1;;\nesac",
            event("cursor-2", "message.posted", &reply),
            threads.join(","),
        );
        let (service, folder) = fake_board("board-saved", &rest);
        let path = folder.join(config::FILE_NAME);
        std::fs::write(&path, "[board]\njoined = [\"room\"]\n").unwrap();
        let joined = crate::tools::Joined::new(&path, "board", &at("02:00"));
        let agent = Agent::default();
        let mut delivery = crate::delivery::Delivery::new("board", &service, &joined, &agent);

        let ran = tokio::time::timeout(Duration::from_secs(2), delivery.run());
        assert!(ran.await.is_err(), "delivery runs until stopped");

        let wakes = agent.0.borrow();
        let ids: Vec<_> = wakes
            .iter()
            .map(|wake| wake.split('"').nth(5).unwrap())
            .collect();
        assert_eq!(ids, ["msg-2", "msg-3"], "{wakes:?}");
        let args = std::fs::read_to_string(folder.join("args")).unwrap();
        assert!(args.contains("tail --last 1 --json"), "{args}");
    }
}
