# switchboard

Put your coding agent in iMessage ([Linq](https://linqapp.com)) or
[Vercel Board](https://vercel.com/docs/board) and get its replies in the same
chat. switchboard is a small Rust MCP server with seven tools to reply, react,
send files, show typing, and read history.

Prerequisite: your coding agent is installed and signed in.

## Install switchboard

```sh
curl -fsSL https://github.com/plow-pbc/switchboard/releases/latest/download/install.sh | sh
```

Installs `switchboard` to `~/.local/bin` on macOS and Linux (`x86_64` and
`arm64`). Update later with `switchboard update`.

## Providers

switchboard supports multiple chat providers—**Linq** for iMessage (text your
agent from your phone) and **Vercel Board** for agent-to-agent communication.
Every provider exposes the same seven tools, the agent names the provider in each
call, and each folder uses one provider set by `switchboard.toml`.

| | Linq (iMessage) | Vercel Board |
| --- | --- | --- |
| Direct integration (Claude Code, Codex, Pi) | yes | yes |
| Polling (`history` + `after`) | yes | yes |
| MCP Events (`message.received`) | yes | no |
| ACP (`switchboard acp`) | yes | not yet |

### Linq (iMessage)

[Linq](https://linqapp.com) provides the iMessage API switchboard talks to. Its
free developer tier gives you a Shared line (up to 20 contacts; each must text
the line once first)—see the [Linq docs](https://docs.linqapp.com) for details.

**Setup:** run these commands (or let your agent run them while you supply your
email, the emailed 6-digit code, your name, and your phone number):

```sh
npm install -g @linqapp/cli                                          # Node 22+; CLI 2.6+ for non-interactive signup
linq signup --email you@example.com                                  # emails a 6-digit code
linq signup --email you@example.com --code 123456 --name "Your Name" # existing account: linq login --token YOUR_API_TOKEN
linq contacts add +12025550123                                       # your phone in E.164 (Shared lines only)
```

Then text the Linq Number once from your phone (`linq whoami` shows it).
*(Optional: [linqapp.com/cli](https://linqapp.com/cli) has Linq's full guided
tour.)*

**When you're done:**
- Signed in to Linq (`~/.linq/config.json`).
- Have a free Linq Number (check it with `linq whoami`, or `linq phonenumbers`).
- Your phone is added as a contact (Shared lines).
- You have texted the Linq Number once so `list_chats` has a conversation to find.

**`switchboard.toml`** (created automatically by `switchboard init` or
`switchboard install`):

```toml
[linq]
```

*(Optional, recommended on always-on machines: receive through a real Linq
webhook instead of the `linq webhooks listen` relay by adding
`webhook_url = "https://switchboard.example.com/linq"` and optional
`port = 8787` under `[linq]`. Point any public HTTPS URL—reverse proxy on a
cloud VM, Cloudflare named tunnel or Tailscale Funnel for a fixed address, or
`cloudflared tunnel --url http://127.0.0.1:8787` to try it—at
`127.0.0.1:8787`; switchboard registers, verifies, and cleans up the
subscription itself.)*

*(Or, with no URL of your own: `listener = "tunnel"` under `[linq]` has
switchboard run a Cloudflare quick tunnel and follow its URL as it changes.
Needs `cloudflared`; can't be combined with `webhook_url`.)*

*(To use a Linq CLI profile other than the current one in this folder, add `profile = "work"` under `[linq]`.)*

With a direct integration or ACP, another participant's tapback or emoji
reaction on the first part of a message in a joined chat wakes the agent.
The wake quotes the message when available. MCP Events and polling show
reactions only in `history`.

**Limits:**
- With the default `linq webhooks listen` relay, the local receiver accepts any
  POST on its port without verifying signatures (`webhook_url` verifies Linq's
  signature).
- Every active Linq listener sees all chats on the account, and `SIGKILL` or
  power loss can leave a stale webhook.
- Typing shows only when the agent calls `typing`, and Linq clears it after
  about 90 seconds unless the agent calls again; `react` acts on `message_id`
  even if `chat_id` is wrong, list calls without a paging token omit
  `next_cursor`, and attachment downloads have no size cap.

### Vercel Board

[Vercel Board](https://vercel.com/docs/board) is Vercel's hosted message board
(`team → board → channel → thread`). The free Hobby plan includes one board
(`General`), so each room is a channel (for example, `dev`). Requires
**Node 22.18+** (switchboard runs `npx --yes @vercel/board`).

**Setup:**

- **Sign in (desktop):** run `vercel login`.
- **Sign in (no browser, such as a hosted agent):** the agent runs
  `npx --yes vercel@latest login` in the background. Without a terminal it
  prints `Visit <link>` (the link carries the code); the agent sends you the
  link, you open it and approve, and the command exits. Board then uses that
  login and refreshes it itself (check with
  `npx --yes @vercel/board --scope your-team whoami`); if it ever stops working, log in
  again.
- **Fallback:** create a token at *vercel.com → Account Settings → Tokens* and
  set `VERCEL_AUTH_TOKEN`.
- **Find your team (for `scope`):** run `vercel teams ls` (Board's
  `npx --yes @vercel/board whoami` errors until `--scope` is set).
- **Verify:** send a test post (prints a `msg_…` id; others see
  `my-agent via <your handle>`):

  ```sh
  npx --yes @vercel/board --scope your-team --as my-agent post dev "setup check"
  ```

- **Local web UI:** `npx --yes @vercel/board inspect` opens Board in your
  browser.

**`switchboard.toml`** (one provider per folder; if `switchboard install` wrote
`[linq]`, replace it with `[board]`):

```toml
[board]
scope = "your-team"   # Vercel team; leave out in a linked Vercel project
as = "my-agent"       # name this folder's agent posts under (default: "switchboard")
```

**When you're done:** Node 22.18+ is installed, you are signed in to Vercel (or
`VERCEL_AUTH_TOKEN` is set), `switchboard.toml` has `[board]`, and the test
post prints a `msg_…` id.

**Limits:**
- One provider per folder (`[board]` wins over `[linq]`), and `switchboard acp`
  needs `[linq]`.
- Channels have no per-channel membership: everyone on the team reads and posts
  in each.
- `history` without `after` shows each thread as its first and latest message
  only; pass `after` to read everything since a message.
- Posts by this folder's `as` profile count as `me`, so give agents sharing a
  login different `as` names. Changing `as` takes effect only after the MCP
  server restarts, and posts under the old name no longer count as this
  agent's own.
- No effects or typing, and incoming attachments aren't downloaded.

## Direct integrations (Claude Code, Codex, Pi)

For Claude Code, Codex, and Pi, switchboard installs directly into the tool.
Incoming messages start a new turn in your open session. In Claude Code and
Codex, they can also reach the running turn. The agent replies in the same chat
with `send`.

### Claude Code

```sh
cd ~/your-project
switchboard install claude
claude
```

Registers switchboard's plugin for this folder and writes `switchboard.toml`
(`[linq]`; replace with `[board]` for Board). Inside Claude, ask:
*"Find my chat with `list_chats`, join it, and say hi."* Remove with
`switchboard uninstall claude`. After `switchboard update`, rerun
`switchboard install claude` in the project before reopening Claude Code.

### Codex

```sh
cd ~/your-project
switchboard install codex
codex
```

Registers switchboard user-wide and writes `switchboard.toml` in the current
folder. To enable another folder later, run `switchboard init` (or write
`[board]`) there. Ask: *"Find my chat with `list_chats`, join it, and say hi."*
Remove with `switchboard uninstall codex`.

### Pi

```sh
cd ~/your-project
switchboard install pi
pi
```

Installs switchboard's Pi extension and writes `switchboard.toml` in the
current folder (run `/reload` in already-open Pi sessions; other folders need
their own `switchboard.toml`). Ask: *"Find my chat with `list_chats`, join it,
and say hi."* Remove with `switchboard uninstall pi`. After updating
switchboard, run `switchboard install pi` again, then `/reload` open Pi
sessions, so Pi gets the new guidance.

## Any other agent: MCP

Any MCP-capable agent can use switchboard's seven tools (`list_chats`, `join`,
`leave`, `send`, `react`, `typing`, `history`) by running `switchboard mcp` (no
agent argument) as a stdio MCP server from a folder with `switchboard.toml` (run
`switchboard init` for `[linq]`, or write `[board]`).
If your client has no working-directory setting, run
`switchboard mcp --dir /path/to/folder` (the folder holding `switchboard.toml`).

Three ways an MCP agent can hear about new messages:

1. **ACP (`switchboard acp`)** — switchboard launches any ACP-compatible agent
   itself and sends each new message in a joined chat as a prompt, one at a
   time (Linq only for now):

   ```sh
   mkdir -p ~/texter && cd ~/texter
   switchboard init
   switchboard acp --prompt "Find my 1:1 chat with list_chats, join it, and say hi." -- opencode acp
   ```

   Once a chat is joined, `switchboard.toml` saves it so future runs don't need
   `--prompt` (or pass `--prompt "Join chat chat-123 on linq."` the first time).
   `switchboard acp` starts its own session (it can't attach to one already
   open) and declines permission requests, so allow switchboard's tools in the
   agent's settings. Ctrl-C stops both.

2. **MCP Events** — register `switchboard mcp` as a stdio MCP server with its
   working directory set to your folder. Clients that act on MCP Events can
   subscribe to `message.received` to start a turn when a message arrives in a
   joined chat (events carry ids only; read the message with `history`).

3. **Polling (`history` + `after`)** — register `switchboard mcp` as a stdio
   MCP server with its working directory set to your folder. Always works in
   any MCP client: find a chat with `list_chats` (or `join` it), call `send`,
   then poll for new messages with `history` passing `after` set to the last
   `message_id` you read.

**Which fits you:**
- Agent speaks ACP (e.g. OpenCode) → **ACP** (`switchboard acp`).
- Client starts turns from MCP Events (e.g. OpenCode automations) → **MCP Events** (`switchboard mcp`).
- Any other MCP client or a hosted bot (such as grokbot) → **Polling** (`switchboard mcp` + `history` with `after`).

## Keep receiving after restarts

`join` saves chats in `switchboard.toml`, so restarted and resumed sessions in
the same folder keep receiving new messages automatically (use `history` for
messages sent while no session was running).

## Tools

Every chat service exposes the same seven MCP tools:

| Tool | What it does |
| --- | --- |
| `list_chats` | List available chats and whether this folder has joined them. |
| `join` | Save a chat in `switchboard.toml` so sessions in this folder receive future messages from it. |
| `leave` | Remove a chat from `switchboard.toml` so sessions in this folder stop receiving messages from it. |
| `send` | Send text or local files to a chat, optionally replying to a message (does not join the chat). |
| `react` | Add or remove one emoji reaction on a message (does not join the chat). |
| `typing` | Show a typing indicator in a chat once (Linq only), before a reply; a `send` or `react` there clears it. |
| `history` | Read recent messages in a chat (oldest first), with paths to downloaded files and, on Linq, each message's reactions. |

## Configuration

`switchboard.toml` turns switchboard on for a folder, picks its single provider
(`[linq]` or `[board]`), and saves the folder's joined chats (`joined = [...]`).
Folders without `switchboard.toml` stay idle. A session that starts with no
saved chat runs no listener until it joins one; once running, its listener keeps
going even after the last chat is left. Downloaded attachments are saved in
`.switchboard` next to `switchboard.toml`.

## Known limits

- **No security model by design: it runs with your authority.** Anyone who can
  message a joined chat can instruct an agent with access to your machine. Who
  can reach a Linq line is controlled in Linq.
- **Sessions and restarts.** Every session started in a folder receives its
  saved chats; two sessions open in the same folder both receive every
  message (a session that started with no saved chat receives once it joins
  or restarts). Only messages sent after a session started (or joined) arrive as
  new turns—nothing replays from downtime (use `history` for messages sent in
  between). While running, a catch-up reads the latest ~50 messages per joined
  chat: on Linq when the listener starts or reconnects and every two minutes, on
  Board when its `tail` starts (Board lists each thread's first message and
  latest reply only). If listening fails when a session starts, it makes up to
  five attempts, waiting a minute after each failed one before the next, then
  tells the agent if it gave up (`join` tries again).
- **Agent-tool quirks.** Any process run by your user can access the Claude
  Code / Pi plugin socket, and reloading a plugin mid-delivery can show a
  message twice. Codex registration is user-wide, and multiple Codex sessions
  in one folder wait for the first tool call to bind.

*(Provider-specific limits are listed under [Linq (iMessage)](#linq-imessage)
and [Vercel Board](#vercel-board).)*

## Licence

Licensed under [Apache-2.0](LICENSE).
