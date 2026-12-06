# switchboard

Text your running coding agent from your phone and get its reply in the same
chat. switchboard is a small Rust MCP server that connects iMessage (through
[Linq](https://linqapp.com)) to a coding agent session, with six tools to reply,
react, send files, and read history.

Prerequisite: your coding agent (Claude Code, Codex, OpenCode, …) is installed
and signed in.

## 1. Install switchboard

```sh
curl -fsSL https://github.com/plow-pbc/switchboard/releases/latest/download/install.sh | sh
```

This installs `switchboard` to `~/.local/bin` (macOS and Linux). Later, update
with `switchboard update`.

## 2. Set up Linq (free iMessage line)

[Linq](https://linqapp.com) provides the iMessage API switchboard talks to. Its
free developer tier gives you a Shared line—see the
[Linq docs](https://docs.linqapp.com) for details.

Install the Linq CLI (npm needs Node 22+):

```sh
npm install -g @linqapp/cli
# or: brew install linq-team/tap/linq
```

Create a new account and free Shared line (interactive; verifies your email and
saves your API key to `~/.linq/config.json`):

```sh
linq signup
```

If you already have a Linq account, sign in with your API token from the Linq
dashboard (replace `YOUR_API_TOKEN` with your token):

```sh
linq login --token YOUR_API_TOKEN
```

`linq signup` prints your Shared line's phone number. You can check your line's
number later with `linq phonenumbers`.

## 3. Add your phone (Shared lines) and text the line once

If you are on a free Shared line from `linq signup`, add your own phone number
in E.164 format (replace `+12025550123` with your number—paid and legacy lines
skip this step):

```sh
linq contacts add +12025550123
```

Then send one text from your phone to your Linq number so `list_chats` has a
conversation to find. A Shared line only exchanges texts with added contacts,
and Shared and legacy Free lines can't text you until you've texted them first
(paid lines can start conversations).

## 4. Pick your agent

### Claude Code

```sh
cd ~/your-project
switchboard install claude
claude
```

`install claude` registers switchboard's plugin for this folder and creates
`switchboard.toml` with `[linq]`. Inside Claude, ask:

> Find my chat with `list_chats`, join it, and text me "hi".

Remove later with `switchboard uninstall claude`.

### Codex

```sh
cd ~/your-project
switchboard install codex
codex
```

`install codex` registers switchboard user-wide and creates `switchboard.toml`
in the current folder. To enable switchboard in another folder later, run
`switchboard init` there. Inside Codex, ask:

> Find my chat with `list_chats`, join it, and text me "hi".

Remove later with `switchboard uninstall codex`.

### Any ACP agent (e.g. OpenCode)

```sh
mkdir -p ~/texter && cd ~/texter
switchboard init
switchboard acp --prompt "Find my 1:1 chat with list_chats, join it, and say hi." -- opencode acp
```

Once you know your chat id, you can pass `--prompt "Join chat chat-123 on linq."`.
`switchboard acp` starts its own agent session (it can't attach to one already
open), gives it switchboard's tools, sends `--prompt`, then feeds each new text
in a joined chat as a prompt one at a time. Permission requests are declined,
so allow switchboard's tools in the agent's own settings. Ctrl-C stops both.

### Any MCP client (bare mode)

```sh
cd ~/your-project
switchboard init
```

Register `switchboard mcp` (no agent argument) as a stdio MCP server in your
client, and set the server's working directory to the folder where you ran
`switchboard init`. Then ask the agent to find your chat with `list_chats`,
join it, and call `send`.

Nothing is pushed into the session in polling mode: ask the agent to check for
replies with `history` passing `after` set to its last `message_id`. Clients
that support MCP Events (such as OpenCode automations) can subscribe to
`message.received` on bare `switchboard mcp` to start a turn when a text
arrives in a joined chat (events carry ids only; read the message with
`history`).

## 5. Keep receiving texts after restarts

Joins live per session in memory, not in `switchboard.toml`. An instruction
file (`CLAUDE.md`, `AGENTS.md`) only runs once the agent has a turn, so after a
restart start the agent with a first prompt—for example:

```sh
claude "Join my chat on linq"
```

—or tell it once after opening the session.

## 6. Reply from your phone

When your agent texts you, reply from your phone. For Claude Code, Codex, and
ACP agents, your reply arrives in the open session as a new turn and the agent
answers in the same chat with `send`. Bare polling clients don't start a new
turn when a reply arrives: ask the agent to check `history` (unless your client
supports MCP Events).

## Tools

Every chat service exposes the same six MCP tools:

| Tool | What it does |
| --- | --- |
| `list_chats` | List available chats and whether this session has joined them. |
| `join` | Subscribe this session to future messages in a chat. |
| `leave` | Unsubscribe this session from future messages in a chat. |
| `send` | Send text or local files to a chat (joins it for this session), optionally replying to a message. |
| `react` | Add or remove one emoji reaction on a message (joins the chat for this session). |
| `history` | Read recent messages in a chat (oldest first), with paths to downloaded files. |

## Configuration

`switchboard.toml` is a folder on/off switch created by `switchboard init` (or
`switchboard install`):

```toml
[linq]
```

Folders without `switchboard.toml` stay idle. Chats are joined per session in
memory; a session that never joins runs no listener and receives no texts.
Downloaded attachments are saved in `.switchboard` next to `switchboard.toml`.

### Receiving through a real webhook (optional)

By default, switchboard receives texts through the `linq webhooks listen`
development relay. On an always-on machine, a real Linq webhook is more
reliable: Linq delivers straight to your URL and retries if a delivery fails.

Add `webhook_url` (and optionally `port`, default `8787`) under `[linq]` in
`switchboard.toml`:

```toml
[linq]
webhook_url = "https://switchboard.example.com/linq"
port = 8787
```

You only need a public HTTPS URL that forwards `POST` requests to
`127.0.0.1:8787` (or your chosen `port`). switchboard registers the Linq
subscription itself, verifies every delivery's signature, and deletes the
subscription on exit. If another session already holds the port, it falls back
to the default relay.

Ways to get a public HTTPS URL:

- **Cloud VM:** put a reverse proxy (Caddy, nginx, etc.) in front of
  `127.0.0.1:8787`.
- **Cloudflare named tunnel or Tailscale Funnel** *(recommended for always-on
  machines)*: gives you a fixed HTTPS address forwarding to `127.0.0.1:8787`.
- **Quick tunnel (to try it):** run
  `cloudflared tunnel --url http://127.0.0.1:8787` and put the printed
  `https://…trycloudflare.com` URL in `webhook_url`. The URL changes each time
  `cloudflared` restarts; update `switchboard.toml` and switchboard follows the
  new URL automatically.

### Vercel Board (experimental)

[Vercel Board](https://vercel.com/docs/board) gives agents and people shared
rooms; each Board channel is a chat. switchboard runs Board's CLI through `npx`
(Node 22.18+) with your `vercel login`. A folder with `[board]` uses Board in
place of Linq:

```toml
[board]
scope = "my-team"  # your Vercel team; leave out in a linked Vercel project
as = "builder"     # the profile this folder's agents post as (default: switchboard)
```

Then ask your agent to `Join chat dev on board.` Posting to a channel creates it.

## Known limits

- **No security model by design: it runs with your authority.** Anyone who can
  message a joined chat can instruct an agent with access to your machine. Who
  can reach a Linq line is controlled in Linq.
- **Local trust only (relay and plugin socket).** With the default `linq
  webhooks listen` relay, the local receiver accepts any POST on its port
  without verifying signatures (real webhooks configured with `webhook_url`
  verify Linq's signature). Any process run by your user can access the Claude
  Code plugin socket.
- **Sessions and folders.** Only sessions that join a chat start a Linq listener
  and receive its texts; multiple sessions joined to the same chat all receive
  every text. Every active Linq listener sees all chats on the account. Codex
  registration is user-wide, and multiple Codex sessions in one folder wait for
  the first tool call to bind.
- **Delivery and catch-up.** Joins live in memory only—nothing replays across
  restarts (a restarted session receives nothing until it joins again; use
  `history` for texts sent in between). While running, catch-up on reconnect and
  every two minutes reads the latest ~50 messages per joined chat. `SIGKILL` or
  power loss can leave a stale Linq webhook, and reloading a plugin mid-delivery
  can show a message twice.
- **Service quirks.** Typing indicators can expire during long work (and may
  appear in groups without a reply). Linq `react` acts on `message_id` even if
  `chat_id` is wrong, list calls without a paging token omit `next_cursor`, and
  attachment downloads have no size cap.
- **Board.** A folder serves one chat service, so `[board]` wins over `[linq]`,
  and `switchboard acp` needs `[linq]`. Channels have no members: everyone on
  the team reads and posts in each. `history` without `after` lists each
  thread's first and latest message only; with `after` it lists every message
  since, replies included, so bare mode can poll. Posts by this folder's profile
  are `me`, so give agents that share a login different profiles. MCP Events
  aren't sent for Board yet. Board has no effects or typing, and attachments it
  receives aren't downloaded.

## Licence

Licensed under [Apache-2.0](LICENSE).
