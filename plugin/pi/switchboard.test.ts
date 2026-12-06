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

// How the stub Pi answers a message: it starts a turn with it (idle),
// queues it as a follow-up (busy), or fails without either (refuse), as Pi
// does with no model selected.
type Answer = 'idle' | 'busy' | 'refuse'

// A stub Pi with the extension loaded, answering each message with the next
// of `answers`, then as idle.
function loadPi(answers: Answer[] = []) {
  const handlers: Record<string, Function> = {}
  const servers: Record<string, unknown> = {}
  const sections = {}
  const pi = {
    on: (event: string, handler: Function) => (handlers[event] = handler),
    registerMcpServer: (name: string, config: unknown) => (servers[name] = config),
    sendUserMessage: (text: string, options: unknown) => {
      seen.push(`pi: ${text} ${JSON.stringify(options)}`)
      const answer = answers.shift() ?? 'idle'
      // Pi gets to the message after sendUserMessage returns.
      setImmediate(() => {
        if (answer === 'idle') {
          seen.push('pi: turn started')
          handlers.before_agent_start({ messageType: 'user', prompt: text, systemPromptOptions: { sections } })
        } else if (answer === 'busy') {
          seen.push('pi: follow-up queued')
          handlers.input({ type: 'input', text, source: 'extension', streamingBehavior: 'followUp' })
        }
      })
    },
  }
  ;(extension as any)(pi)
  return { handlers, servers }
}

// Like switchboard, offers `wake` until it is acknowledged, then waits; drops
// the first `lostAcks` acks on the way, then fails the next `failedAcks`.
function standIn(socket: string, wake: { id: string; text: string }, lostAcks: number, failedAcks = 0) {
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
      if (lostAcks-- > 0) {
        seen.push(`lost ack: ${id}`)
        return asked.socket.destroy()
      }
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

function home(t: TestContext) {
  const home = mkdtempSync(join(tmpdir(), 'sb-'))
  t.after(() => rmSync(home, { recursive: true, force: true }))
  mkdirSync(join(home, '.switchboard', 'run'), { recursive: true })
  process.env.HOME = home
  return home
}

test('a wake Pi starts a turn with is acknowledged', async t => {
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 0)
  const { handlers, servers } = loadPi()

  handlers.session_start({ reason: 'startup' }, { cwd: project })
  while (seen.length < 3) await new Promise(resolve => setTimeout(resolve, 10))
  // A follow-up starts a new turn when Pi is idle.
  assert.deepEqual(seen, ['pi: hello {"deliverAs":"followUp"}', 'pi: turn started', 'ack: wake-1'])
  assert.deepEqual(servers.switchboard, {
    command: 'switchboard',
    args: ['mcp', 'pi'],
    cwd: project,
    exposure: 'direct',
  })
  const prompt = { systemPromptOptions: { sections: {} as Record<string, string> } }
  handlers.before_agent_start(prompt)
  assert.match(prompt.systemPromptOptions.sections.switchboard, /mcp__switchboard__send/)
  assert.match(prompt.systemPromptOptions.sections.switchboard, /mcp__switchboard__join/)

  handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a wake not acknowledged before a reload is handed over again after it', async t => {
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 1)

  let pi = loadPi()
  pi.handlers.session_start({ reason: 'startup' }, { cwd: project })
  while (!seen.includes('lost ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  // The ack was lost and the extension waits to retry it when Pi reloads.
  pi.handlers.session_shutdown({ reason: 'reload' })
  pi = loadPi()
  pi.handlers.session_start({ reason: 'reload' }, { cwd: project })
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  const handed = 'pi: hello {"deliverAs":"followUp"}'
  const started = 'pi: turn started'
  assert.deepEqual(seen, [handed, started, 'lost ack: wake-1', handed, started, 'ack: wake-1'])

  pi.handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a wake whose ack fails is acknowledged again, not handed over again', async t => {
  // Each retry waits 5 seconds: the mock clock skips the wait.
  t.mock.timers.enable({ apis: ['setTimeout'] })
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 0, 2)
  const { handlers } = loadPi()

  handlers.session_start({ reason: 'startup' }, { cwd: project })
  while (!seen.includes('ack: wake-1')) {
    await new Promise(resolve => setImmediate(resolve))
    t.mock.timers.tick(5_000)
  }
  const handed = 'pi: hello {"deliverAs":"followUp"}'
  const failed = 'failed ack: wake-1'
  assert.deepEqual(seen, [handed, 'pi: turn started', failed, failed, 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a session started twice takes each wake once', async t => {
  // Pi 1.5 emits session_start twice after /new.
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 0)
  const { handlers } = loadPi()

  handlers.session_start({ reason: 'new' }, { cwd: project })
  handlers.session_start({ reason: 'new' }, { cwd: project })
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  await new Promise(resolve => setTimeout(resolve, 50))
  assert.deepEqual(seen, ['pi: hello {"deliverAs":"followUp"}', 'pi: turn started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a wake Pi queues as a follow-up while busy is acknowledged', async t => {
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 0)
  const { handlers } = loadPi(['busy'])

  handlers.session_start({ reason: 'startup' }, { cwd: project })
  while (!seen.includes('ack: wake-1')) await new Promise(resolve => setTimeout(resolve, 10))
  assert.deepEqual(seen, ['pi: hello {"deliverAs":"followUp"}', 'pi: follow-up queued', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a wake Pi fails to take is not acknowledged but handed over again', async t => {
  // Pi waits 30 seconds for each hand-over and 5 between tries: the mock
  // clock skips the waits.
  t.mock.timers.enable({ apis: ['setTimeout'] })
  seen = []
  const project = home(t)
  writeFileSync(join(project, 'switchboard.toml'), '[linq]\n')
  const socket = join(project, '.switchboard', 'run', `pi-${process.pid}.sock`)
  const switchboard = standIn(socket, { id: 'wake-1', text: 'hello' }, 0)
  const { handlers } = loadPi(['refuse'])

  handlers.session_start({ reason: 'startup' }, { cwd: project })
  while (!seen.includes('ack: wake-1')) {
    await new Promise(resolve => setImmediate(resolve))
    t.mock.timers.tick(5_000)
  }
  const handed = 'pi: hello {"deliverAs":"followUp"}'
  assert.deepEqual(seen, [handed, handed, 'pi: turn started', 'ack: wake-1'])

  handlers.session_shutdown({ reason: 'quit' })
  switchboard.close()
})

test('a folder without switchboard.toml gets no server and no wakes', t => {
  const { handlers, servers } = loadPi()
  handlers.session_start({ reason: 'startup' }, { cwd: home(t) })
  const prompt = { systemPromptOptions: { sections: {} as Record<string, string> } }
  handlers.before_agent_start(prompt)
  assert.deepEqual(servers, {})
  assert.deepEqual(prompt.systemPromptOptions.sections, {})
})
