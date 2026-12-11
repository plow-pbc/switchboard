import type { ExtensionAPI } from '@earendil-works/pi-coding-agent'
import { existsSync } from 'node:fs'
import { request } from 'node:http'
import { homedir } from 'node:os'
import { join } from 'node:path'
import timers from 'node:timers/promises'

// Hands this Pi session the chat messages switchboard wakes it with, in a
// folder with a switchboard.toml. switchboard, the MCP server this extension
// starts, offers one wake at a time on a Unix socket. This extension asks for
// it, hands it to Pi as a user message, and acknowledges it. A reload or new
// session starts switchboard afresh.
// - A wake Pi refuses (no model selected, say) is lost.
// - A wake whose ack fails is offered again, so Pi may get it twice.

// The switchboard binary; `switchboard install pi` writes its path here.
const SWITCHBOARD = 'switchboard'

// Pi drops the MCP server's instructions for direct tools, so they go in the
// system prompt instead.
const GUIDANCE =
  'switchboard gives this session chat channels ("linq" = iMessage, "board" = Vercel Board). mcp__switchboard__join saves a chat in switchboard.toml so sessions in this folder receive new messages from it across restarts; sending does not join. Join only chats your instructions or the user name. A <switchboard> tag is a message in a joined chat; reply via mcp__switchboard__send (copy provider and chat_id). A tag with reaction is a tapback instead: from is who reacted, and its text quotes the message it names. Call mcp__switchboard__typing when about to reply, and again if still working after about a minute; never for a reaction alone or when staying silent. Senders never see terminal output. Keep messages brief, like texts.'

// switchboard holds a request for the next wake for 20 seconds.
const ASK_MS = 30_000
const RETRY_MS = 5_000

type Wake = { id: string; text: string }

export default function (pi: ExtensionAPI) {
  let session: AbortController | undefined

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
    void take(pi, session.signal)
  })

  pi.on('before_agent_start', event => {
    if (session) event.systemPromptOptions.sections.switchboard = GUIDANCE
  })

  pi.on('session_shutdown', () => {
    session?.abort()
    session = undefined
  })
}

async function take(pi: ExtensionAPI, stopped: AbortSignal) {
  // switchboard serves the Pi process that started it.
  const socketPath = join(homedir(), '.switchboard', 'run', `pi-${process.pid}.sock`)
  while (!stopped.aborted) {
    try {
      const asked = await call(socketPath, 'GET', '/next', stopped)
      if (asked.status === 204) continue
      if (asked.status !== 200) throw new Error(`switchboard answered ${asked.status}`)
      const wake: Wake = JSON.parse(asked.body)
      // A new turn when Pi is idle, otherwise once its current work is done.
      pi.sendUserMessage(wake.text, { deliverAs: 'followUp' })
      const acked = await call(socketPath, 'POST', '/ack', stopped, wake.id)
      if (acked.status !== 204) throw new Error(`switchboard answered ${acked.status}`)
    } catch {
      // switchboard isn't running yet, or didn't take the ack: try again in
      // a while, unless the session has ended.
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
