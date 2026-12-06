import type { ExtensionAPI } from '@earendil-works/pi-coding-agent'
import { existsSync } from 'node:fs'
import { request } from 'node:http'
import { homedir } from 'node:os'
import { join } from 'node:path'
import timers from 'node:timers/promises'

// Hands this Pi session the chat messages switchboard wakes it with, in a
// folder with a switchboard.toml. switchboard, the MCP server this extension
// starts, offers one wake at a time on a Unix socket. This extension asks for
// it, hands it to Pi as a user message, and acknowledges it once Pi has taken
// it. Until then switchboard offers it again, so a reload never loses a wake
// (it may show one twice).

// The switchboard binary; `switchboard install pi` writes its path here.
const SWITCHBOARD = 'switchboard'

// Pi drops the MCP server's instructions for direct tools, so they go in the
// system prompt instead.
const GUIDANCE =
  'switchboard gives this session chat channels (provider "linq" = iMessage). Join the chats your instructions or the user name with mcp__switchboard__join: only joined chats reach you, and sending to a chat joins it too. Joins last until Pi reloads or starts a new session; then join again. A <switchboard> tag is a real person\'s message in a joined chat; reply via mcp__switchboard__send (copy provider and chat_id). Senders never see terminal output. Keep messages brief, like texts.'

// switchboard holds a request for the next wake for 20 seconds.
const ASK_MS = 30_000
const RETRY_MS = 5_000
// How long Pi has to take a wake handed to it.
const TAKE_MS = 30_000

type Wake = { id: string; text: string }

export default function (pi: ExtensionAPI) {
  let session: AbortController | undefined
  // The text of the wake being handed to Pi, and what to call once Pi has
  // taken it.
  let handing: { text: string; taken: () => void } | undefined

  // Hand `text` to Pi; true once Pi starts a turn with it or queues it as a
  // follow-up. Pi tells only the person when it can't (no model selected,
  // say), so a wake not taken within TAKE_MS counts as refused.
  async function hand(text: string, stopped: AbortSignal) {
    const waited = new AbortController()
    const taken = new Promise<boolean>(resolve => {
      handing = { text, taken: () => (waited.abort(), resolve(true)) }
    })
    const signal = AbortSignal.any([stopped, waited.signal])
    const timedOut = timers.setTimeout(TAKE_MS, false, { signal }).catch(() => false)
    // A new turn when Pi is idle, otherwise once its current work is done.
    pi.sendUserMessage(text, { deliverAs: 'followUp' })
    const result = await Promise.race([taken, timedOut])
    handing = undefined
    return result
  }

  pi.on('session_start', (_event, ctx) => {
    if (!existsSync(join(ctx.cwd, 'switchboard.toml'))) return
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
    if (event.messageType === 'user' && event.prompt === handing?.text) handing.taken()
  })

  // Pi queues a follow-up right after this.
  pi.on('input', event => {
    const queued = event.source === 'extension' && event.streamingBehavior === 'followUp'
    if (queued && event.text === handing?.text) handing.taken()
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
  // The id of a wake Pi has taken but switchboard hasn't had the ack for:
  // only its ack is retried, so Pi never gets it twice.
  let handedId: string | undefined
  while (!stopped.aborted) {
    try {
      if (handedId === undefined) {
        const asked = await call(socketPath, 'GET', '/next', stopped)
        if (asked.status === 204) continue
        if (asked.status !== 200) throw new Error(`switchboard answered ${asked.status}`)
        const wake: Wake = JSON.parse(asked.body)
        if (!(await hand(wake.text, stopped))) throw new Error('Pi did not take the wake')
        handedId = wake.id
      }
      const acked = await call(socketPath, 'POST', '/ack', stopped, handedId)
      if (acked.status !== 204) throw new Error(`switchboard answered ${acked.status}`)
      handedId = undefined
    } catch {
      // switchboard isn't running yet, Pi didn't take the wake, or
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
