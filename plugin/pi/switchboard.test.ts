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

const handed = 'pi: hello {"deliverAs":"followUp"}'

// A stub Pi with the extension loaded.
function loadPi() {
  const handlers: Record<string, Function> = {}
  const servers: Record<string, unknown> = {}
  const pi = {
    on: (event: string, handler: Function) => (handlers[event] = handler),
    registerMcpServer: (name: string, config: unknown) => (servers[name] = config),
    sendUserMessage: (text: string, options: unknown) => seen.push(`pi: ${text} ${JSON.stringify(options)}`),
  }
  ;(extension as any)(pi)
  return { handlers, servers }
}

// A switchboard folder in a temporary home, with a stand-in switchboard that,
// like switchboard, offers one wake until it is acknowledged, then waits.
function project(t: TestContext) {
  seen = []
  const home = mkdtempSync(join(tmpdir(), 'sb-'))
  t.after(() => rmSync(home, { recursive: true, force: true }))
  mkdirSync(join(home, '.switchboard', 'run'), { recursive: true })
  process.env.HOME = home
  writeFileSync(join(home, 'switchboard.toml'), '[linq]\n')
  let acked = false
  const switchboard = createServer((asked, answer) => {
    if (asked.url === '/next') {
      if (acked) return // held, as switchboard holds a request with no wake
      answer.end(JSON.stringify({ id: 'wake-1', text: 'hello' }))
      return
    }
    let id = ''
    asked.on('data', chunk => (id += chunk))
    asked.on('end', () => {
      seen.push(`ack: ${id}`)
      acked = true
      answer.statusCode = 204
      answer.end()
    })
  }).listen(join(home, '.switchboard', 'run', `pi-${process.pid}.sock`))
  t.after(() => switchboard.close())
  return home
}

test('a wake is handed to Pi as a follow-up, then acknowledged', async t => {
  const folder = project(t)
  const { handlers, servers } = loadPi()

  handlers.session_start({ reason: 'startup' }, { cwd: folder })
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  // A follow-up starts a new turn when Pi is idle.
  assert.deepEqual(seen, [handed, 'ack: wake-1'])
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

test('a session started twice takes each wake once', async t => {
  // Pi 1.5 emits session_start twice for a new session started over RPC.
  const folder = project(t)
  const { handlers } = loadPi()

  handlers.session_start({ reason: 'new' }, { cwd: folder })
  handlers.session_start({ reason: 'new' }, { cwd: folder })
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  await new Promise(resolve => setTimeout(resolve, 50))
  assert.deepEqual(seen, [handed, 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
})

test('a folder without switchboard.toml gets no server and no wakes', t => {
  const { handlers, servers } = loadPi()
  const empty = mkdtempSync(join(tmpdir(), 'sb-'))
  t.after(() => rmSync(empty, { recursive: true, force: true }))
  handlers.session_start({ reason: 'startup' }, { cwd: empty })
  const prompt = { systemPromptOptions: { sections: {} as Record<string, string> } }
  handlers.before_agent_start(prompt)
  assert.deepEqual(servers, {})
  assert.deepEqual(prompt.systemPromptOptions.sections, {})
})
