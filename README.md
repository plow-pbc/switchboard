# switchboard

Text your running coding agent and get its reply in the same chat.

switchboard is a small Rust MCP server that connects a chat service to a
Claude Code or Codex session you already have open. Incoming messages arrive
as a new turn in that session, and six tools let the agent reply, react, send
files, and read recent history without leaving the conversation.

> **Early work in progress:** this repo currently has only the CLI skeleton.
> The MCP server, Linq integration, config, the six tools, and the limits below
> describe the planned first release and are landing over the next few changes.

## How it works

1. Someone texts a chat your session has joined (say, from `+1 555 0100`).
2. switchboard delivers the message into your open agent session as a new turn:

```xml
<switchboard provider="linq" chat_id="chat-123" message_id="msg-456" from="+1 555 0100" group="false" sent="2026-12-04T18:02:11Z">
  <text>Can you send me the slides?</text>
</switchboard>
```

3. Your agent answers in the same chat with switchboard's tools:

```text
send(provider: "linq", chat_id: "chat-123", text: "Here you go", files: ["/path/to/slides.pdf"])
react(provider: "linq", chat_id: "chat-123", message_id: "msg-456", emoji: "👍")
```

## Status

Early v0 — under active development. iMessage through [Linq](https://linqapp.com)
is the first chat service; WhatsApp, Slack, and agent-to-agent rooms are
planned later.

## Install

The switchboard runtime and `install` subcommand are **coming soon** — the
planned first release is still being built. Once ready, you will register
switchboard with your coding agent tool:

```sh
switchboard install claude   # current folder (coming soon)
switchboard install codex    # user-wide (coming soon)
```

`switchboard uninstall claude|codex` reverses it (coming soon). For Linq /
iMessage, you also need the `linq` CLI (Node 22+) signed in to your account.

## Configuration

`switchboard install` creates a `switchboard.toml` with `[linq]` in the folder
where your agent runs, unless one is already there. It lists the chat services
to use and the chats this session listens to:

```toml
[linq]
joined = ["chat-123"]
```

`join` and `leave` rewrite this file so subscriptions survive a restart. A
folder without `switchboard.toml` stays idle. switchboard keeps which messages
it has delivered, and downloaded attachments, in a `.switchboard` folder next
to it.

## Any agent

Use switchboard from any MCP client by registering `switchboard mcp` (no agent
argument) as a stdio MCP server. Run it from a folder whose `switchboard.toml`
has a `[linq]` table (see [Configuration](#configuration)), after `linq login`.

Nothing is pushed into the session in this mode: the agent joins a chat, calls
`send`, and polls for replies with `history` passing `after` set to its last
`message_id`.

Clients that support MCP Events (such as OpenCode automations) can subscribe to
`message.received` on bare `switchboard mcp` to start a turn when a text
arrives. Events carry ids only; the agent reads the message with `history`.

## ACP agents

From a folder whose `switchboard.toml` has a `[linq]` table (see
[Configuration](#configuration)), after `linq login`, start an ACP agent
(tested: `opencode acp`) with `switchboard acp [--prompt TEXT] -- <agent command…>`.

switchboard starts its own session (it can't attach to one you already have
open), gives the agent its tools, sends the optional `--prompt` (e.g. to join a
chat), then sends each new text in a joined chat as a prompt, one at a time;
the agent replies with `send`. Permission requests are declined, so allow
switchboard's tools in the agent's own settings. Ctrl-C stops both.

## Tools

Every chat service exposes the same six MCP tools:

| Tool | What it does |
| --- | --- |
| `list_chats` | List available chats, unread counts, and whether this session has joined them. |
| `join` | Subscribe this folder to a chat (required for `send` and `react`). |
| `leave` | Unsubscribe this session from future messages in a chat. |
| `send` | Send text or local files to a joined chat, optionally replying to a message. |
| `react` | Add or remove one emoji reaction on a message in a joined chat. |
| `history` | Read recent messages in a chat (oldest first), with paths to downloaded files. |

## Known limits

- **No security model by design: it runs with your authority.** Anyone who can
  message a joined chat can instruct an agent with access to your machine. Who
  can reach a Linq line is controlled in Linq.
- **Local trust only.** The local webhook receiver accepts any POST on its port
  without verifying signatures, and any process run by your user can access the
  Claude Code plugin socket.
- **Sessions and folders.** One receiving session per folder; two sessions in
  different folders can join the same chat and both reply. Every Linq listener
  sees all chats on the account. Codex registration is user-wide (any folder
  with `switchboard.toml` starts a listener), and multiple Codex sessions in
  one folder wait for the first tool call to bind.
- **Delivery and catch-up.** First-time texters aren't delivered until an agent
  finds the chat via `list_chats` and calls `join`. Catch-up after downtime
  reads only the latest ~50 messages per joined chat, and a catch-up every two
  minutes delivers messages the Linq listener missed. `SIGKILL` or power loss
  can leave a stale Linq webhook, and reloading a plugin mid-delivery can show
  a message twice.
- **Config and service quirks.** `join` and `leave` rewrite `switchboard.toml`
  non-atomically and drop comments. Typing indicators can expire during long
  work (and may appear in groups without a reply). Linq `react` acts on
  `message_id` even if `chat_id` is wrong, list calls without a paging token
  omit `next_cursor`, and attachment downloads have no size cap.

## Licence

Licensed under [Apache-2.0](LICENSE).
