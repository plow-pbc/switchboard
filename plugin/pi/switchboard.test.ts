// Runs switchboard.ts against a stub Pi and a stand-in switchboard on a real
// Unix socket: `node --test plugin/pi/switchboard.test.ts`.

import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { type TestContext, test } from 'node:test'

import extension from './switchboard.ts'

// What Pi and switchboard saw, in order.
let seen: string[] = []

const wake = '<switchboard provider="linq" chat_id="chat-1" message_id="msg-1">\n  <text>hello</text>\n</switchboard>'
const handed = `pi: ${wake} {"deliverAs":"followUp"}`

// How the stub Pi answers a message: it starts it at once (idle), queues it
// until `finishTurn` (busy), or drops it, as Pi does with no model selected
// (refuse).
type Answer = 'idle' | 'busy' | 'refuse'

// A stub Pi with the extension loaded, answering each message with the next
// of `answers`, then as idle. Another extension's input hook may rewrite each
// message first.
function loadPi(answers: Answer[] = [], inputHook = (text: string) => text) {
  const handlers: Record<string, Function> = {}
  const servers: Record<string, unknown> = {}
  let idle = true
  let queued: string[] = []
  const start = (text: string) => {
    seen.push('pi: message started')
    handlers.message_start?.({ message: { role: 'user', content: [{ type: 'text', text }] } })
  }
  const pi = {
    on: (event: string, handler: Function) => (handlers[event] = handler),
    registerMcpServer: (name: string, config: unknown) => (servers[name] = config),
    sendUserMessage: (text: string, options: unknown) => {
      seen.push(`pi: ${text} ${JSON.stringify(options)}`)
      const answer = answers.shift() ?? 'idle'
      if (answer === 'busy') idle = false
      // Pi gets to the message after sendUserMessage returns, and runs input
      // hooks before it starts or queues it.
      setImmediate(() => {
        const input = inputHook(text)
        if (answer === 'idle') start(input)
        if (answer === 'busy') queued.push(input)
      })
    },
  }
  ;(extension as any)(pi)
  return {
    handlers,
    servers,
    ctx: (cwd: string) => ({ cwd, isIdle: () => idle, hasPendingMessages: () => queued.length > 0 }),
    finishTurn: () => {
      for (const text of queued) start(text)
      ;(queued = []), (idle = true)
    },
  }
}

// Like switchboard, offers `wake` until it is acknowledged, then waits; fails
// the first `failedAcks` acks.
function standIn(socket: string, wake: { id: string; text: string }, failedAcks = 0) {
  let acked = false
  return createServer((asked, answer) => {
    if (asked.url === '/next') {
      if (acked) return // held, as switchboard holds a request with no wake
      answer.end(JSON.stringify(wake))
      return
    }
    let id = ''
    asked.on('data', chunk => (id += chunk))
    asked.on('end', () => {
      if (failedAcks-- > 0) {
        seen.push(`failed ack: ${id}`)
        answer.statusCode = 500
        return answer.end()
      }
      seen.push(`ack: ${id}`)
      acked = true
      answer.statusCode = 204
      answer.end()
    })
  }).listen(socket)
}

// A switchboard folder in a temporary home, with a stand-in switchboard.
function project(t: TestContext, failedAcks = 0) {
  seen = []
  const home = mkdtempSync(join(tmpdir(), 'sb-'))
  t.after(() => rmSync(home, { recursive: true, force: true }))
  mkdirSync(join(home, '.switchboard', 'run'), { recursive: true })
  process.env.HOME = home
  writeFileSync(join(home, 'switchboard.toml'), '[linq]\n')
  const socket = join(home, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: wake }, failedAcks)
  t.after(() => switchboard.close())
  return home
}

// Run until `done`, moving the mock clock on 5 seconds at a time.
async function tickUntil(t: TestContext, done: () => boolean) {
  while (!done()) {
    await new Promise(resolve => setImmediate(resolve))
    t.mock.timers.tick(5_000)
  }
}

test('a wake Pi starts at once is acknowledged', async t => {
  const folder = project(t)
  const { handlers, servers, ctx } = loadPi()

  handlers.session_start({ reason: 'startup' }, ctx(folder))
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  // A follow-up starts a new turn when Pi is idle.
  assert.deepEqual(seen, [handed, 'pi: message started', 'ack: wake-1'])
  assert.deepEqual(servers.switchboard, {
    command: 'switchboard',
    args: ['mcp', 'pi'],
    cwd: folder,
    exposure: 'direct',
  })
  const prompt = { systemPromptOptions: { sections: {} as Record<string, string> } }
  handlers.before_agent_start(prompt)
  assert.match(prompt.systemPromptOptions.sections.switchboard, /mcp__switchboard__send/)
  assert.match(prompt.systemPromptOptions.sections.switchboard, /mcp__switchboard__join/)

  handlers.session_shutdown({ reason: 'quit' })
})

test('a wake queued behind a long turn is acknowledged once it starts, and handed over once', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const folder = project(t)
  const { handlers, ctx, finishTurn } = loadPi(['busy'])

  handlers.session_start({ reason: 'startup' }, ctx(folder))
  let ticks = 0
  await tickUntil(t, () => ++ticks > 40) // 200 seconds of turn
  assert.deepEqual(seen, [handed])
  finishTurn()
  await tickUntil(t, () => seen.includes('ack: wake-1'))
  assert.deepEqual(seen, [handed, 'pi: message started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a wake another extension rewrites is acknowledged once it starts', async t => {
  const folder = project(t)
  const { handlers, ctx } = loadPi([], text => `Context: on branch main.\n\n${text}`)

  handlers.session_start({ reason: 'startup' }, ctx(folder))
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  assert.deepEqual(seen, [handed, 'pi: message started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a wake Pi refuses is not acknowledged but handed over again', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const folder = project(t)
  const { handlers, ctx } = loadPi(['refuse'])

  handlers.session_start({ reason: 'startup' }, ctx(folder))
  await tickUntil(t, () => seen.includes('ack: wake-1'))
  assert.deepEqual(seen, [handed, handed, 'pi: message started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a wake whose ack fails is acknowledged again, not handed over again', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  const folder = project(t, 2)
  const { handlers, ctx } = loadPi()

  handlers.session_start({ reason: 'startup' }, ctx(folder))
  await tickUntil(t, () => seen.includes('ack: wake-1'))
  const failed = 'failed ack: wake-1'
  assert.deepEqual(seen, [handed, 'pi: message started', failed, failed, 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a session started twice takes each wake once', async t => {
  // Pi 1.5 emits session_start twice for a new session started over RPC.
  const folder = project(t)
  const { handlers, ctx } = loadPi()

  handlers.session_start({ reason: 'new' }, ctx(folder))
  handlers.session_start({ reason: 'new' }, ctx(folder))
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  await new Promise(resolve => setTimeout(resolve, 50))
  assert.deepEqual(seen, [handed, 'pi: message started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a folder without switchboard.toml gets no server and no wakes', t => {
  const { handlers, servers, ctx } = loadPi()
  const empty = mkdtempSync(join(tmpdir(), 'sb-'))
  t.after(() => rmSync(empty, { recursive: true, force: true }))
  handlers.session_start({ reason: 'startup' }, ctx(empty))
  const prompt = { systemPromptOptions: { sections: {} as Record<string, string> } }
  handlers.before_agent_start(prompt)
  assert.deepEqual(servers, {})
  assert.deepEqual(prompt.systemPromptOptions.sections, {})
})
