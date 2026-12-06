import type { ExtensionAPI, ExtensionContext } from '@earendil-works/pi-coding-agent'
import { existsSync } from 'node:fs'
import { request } from 'node:http'
import { homedir } from 'node:os'
import { join } from 'node:path'
import timers from 'node:timers/promises'

// Hands this Pi session the chat messages switchboard wakes it with, in a
// folder with a switchboard.toml. switchboard, the MCP server this extension
// starts, offers one wake at a time on a Unix socket. This extension asks for
// it, hands it to Pi as a user message, and acknowledges it once Pi has
// started that message. A reload or new session starts switchboard afresh.

// The switchboard binary; `switchboard install pi` writes its path here.
const SWITCHBOARD = 'switchboard'

// Pi drops the MCP server's instructions for direct tools, so they go in the
// system prompt instead.
const GUIDANCE =
  'switchboard gives this session chat channels (provider "linq" = iMessage). Join the chats your instructions or the user name with mcp__switchboard__join: only joined chats reach you, and sending to a chat joins it too. Joins last until Pi reloads or starts a new session; then join again. A <switchboard> tag is a real person\'s message in a joined chat; reply via mcp__switchboard__send (copy provider and chat_id). Senders never see terminal output. Keep messages brief, like texts.'

// switchboard holds a request for the next wake for 20 seconds.
const ASK_MS = 30_000
const RETRY_MS = 5_000
// How often to check on a wake Pi hasn't started yet.
const TAKE_MS = 30_000

type Wake = { id: string; text: string }

export default function (pi: ExtensionAPI) {
  let session: AbortController | undefined
  let ctx: ExtensionContext
  // How to recognise the wake handed to Pi, and what to call once Pi starts
  // it.
  let handing: { id: string; started: () => void } | undefined

  // Hand `text` to Pi: true once Pi starts it as a user message, which it
  // does at once when idle and after its current work otherwise. Pi tells
  // only the person when it can't (no model selected, say), so a wake not
  // started while Pi sits idle with nothing queued was refused: false.
  async function hand(text: string, stopped: AbortSignal) {
    const waited = new AbortController()
    // Other extensions may add to the message: its tag's message id, which
    // the message's own text can't forge, still identifies it.
    const id = text.match(/ message_id="[^"]*"/)?.[0] ?? text
    const started = new Promise<boolean>(resolve => {
      handing = { id, started: () => (waited.abort(), resolve(true)) }
    })
    const signal = AbortSignal.any([stopped, waited.signal])
    const refused = (async () => {
      for (;;) {
        await timers.setTimeout(TAKE_MS, undefined, { signal })
        if (ctx.isIdle() && !ctx.hasPendingMessages()) return false
      }
    })().catch(() => false)
    pi.sendUserMessage(text, { deliverAs: 'followUp' })
    const result = await Promise.race([started, refused])
    handing = undefined
    return result
  }

  pi.on('session_start', (_event, context) => {
    if (!existsSync(join(context.cwd, 'switchboard.toml'))) return
    ctx = context
    pi.registerMcpServer('switchboard', {
      command: SWITCHBOARD,
      args: ['mcp', 'pi'],
      cwd: ctx.cwd,
      exposure: 'direct',
    })
    // Pi can start a session twice (it does after /new): keep one loop.
    session?.abort()
    session = new AbortController()
    void take(hand, session.signal)
  })

  pi.on('before_agent_start', event => {
    if (session) event.systemPromptOptions.sections.switchboard = GUIDANCE
  })

  pi.on('message_start', ({ message }) => {
    if (message.role !== 'user' || !handing) return
    const { content } = message
    const parts = typeof content === 'string' ? [content] : content.map(part => (part.type === 'text' ? part.text : ''))
    if (parts.join('').includes(handing.id)) handing.started()
  })

  pi.on('session_shutdown', () => {
    session?.abort()
    session = undefined
  })
}

type Hand = (text: string, stopped: AbortSignal) => Promise<boolean>

async function take(hand: Hand, stopped: AbortSignal) {
  // switchboard serves the Pi process that started it.
  const socketPath = join(homedir(), '.switchboard', 'run', `pi-${process.pid}.sock`)
  // The id of a wake Pi has started but switchboard hasn't had the ack for:
  // only its ack is retried, so Pi never gets it twice.
  let handedId: string | undefined
  while (!stopped.aborted) {
    try {
      if (handedId === undefined) {
        const asked = await call(socketPath, 'GET', '/next', stopped)
        if (asked.status === 204) continue
        if (asked.status !== 200) throw new Error(`switchboard answered ${asked.status}`)
        const wake: Wake = JSON.parse(asked.body)
        if (!(await hand(wake.text, stopped))) throw new Error('Pi refused the wake')
        handedId = wake.id
      }
      const acked = await call(socketPath, 'POST', '/ack', stopped, handedId)
      if (acked.status !== 204) throw new Error(`switchboard answered ${acked.status}`)
      handedId = undefined
    } catch {
      // switchboard isn't running yet, Pi refused the wake, or
      // switchboard didn't take the ack: try again in a while, unless the
      // session has ended.
      await timers.setTimeout(RETRY_MS, undefined, { signal: stopped }).catch(() => undefined)
    }
  }
}

// One HTTP request to switchboard over its socket.
function call(socketPath: string, method: string, path: string, stopped: AbortSignal, body?: string) {
  const signal = AbortSignal.any([stopped, AbortSignal.timeout(ASK_MS)])
  return new Promise<{ status: number; body: string }>((resolve, reject) => {
    const sent = request({ socketPath, method, path, signal }, answer => {
      let body = ''
      answer.setEncoding('utf8')
      answer.on('data', chunk => (body += chunk))
      answer.on('end', () => resolve({ status: answer.statusCode ?? 0, body }))
      answer.on('error', reject)
    })
    sent.on('error', reject)
    sent.end(body)
  })
}
