// Runs deliver.ts against a stub Claude Code host: `node --test plugin/`.

import assert from 'node:assert/strict'
import { test } from 'node:test'

import { register } from './deliver.ts'

test('a wake whose ack fails is acknowledged again, not submitted again', async () => {
  const submitted: object[] = []
  const acked: string[] = []
  let ackAttempts = 0
  let sleeps = 0
  let start: ((...args: any[]) => Promise<unknown>) | undefined

  let stopped: () => void
  const unloaded = new Promise<void>(resolve => (stopped = resolve))

  // Like switchboard, offers the wake until it is acknowledged; the first ack
  // is lost on the way.
  const $ = {
    process: { hookEnv: async () => ({ CLAUDE_PID: '4242' }) },
    env: { get: async () => '/home/user-123' },
    http: {
      fetch: async (url: string, init: { body?: string }) => {
        if (url.endsWith('/next')) {
          if (acked.length > 0) throw new Error('switchboard stopped')
          return { status: 200, ok: true, text: '{"id":"wake-1","text":"hello"}' }
        }
        if (ackAttempts++ === 0) throw new Error('connection reset')
        acked.push(init.body!)
        return { status: 204, ok: true, text: '' }
      },
    },
    prompt: {
      submit: async (args: object) => {
        submitted.push(args)
        return {}
      },
    },
    // The second retry fails, as it would once the module unloads, which
    // ends the loop.
    clock: {
      sleep: async () => {
        if (++sleeps < 2) return
        stopped()
        throw new Error('unloaded')
      },
    },
  }
  ;(register as any)((event: string, handler: typeof start) => {
    if (event === 'session.start') start = handler
  })

  await start!($, {}, async () => undefined)
  await unloaded

  // Not waiting for idle lets a wake into a turn already running.
  assert.deepEqual(submitted, [{ text: 'hello', wait: false }])
  assert.deepEqual(acked, ['wake-1'])
})
