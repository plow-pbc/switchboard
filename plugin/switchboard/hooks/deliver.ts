import type { Register } from 'claude-code'

// Hands this session the chat messages switchboard wakes it with.
// switchboard, this session's MCP server, offers one wake at a time on a Unix
// socket. This module asks for it, submits it as a prompt, and acknowledges it
// once the session has taken it: at once when idle, as a new turn; when busy,
// into the running turn once its current tool call ends, or at the turn's end
// if no tool call is under way. Until then switchboard offers it again, so a
// reload never loses a wake (it may show one twice).

// switchboard holds a request for the next wake for 20 seconds.
const ASK_MS = 30_000
const RETRY_MS = 5_000

type Wake = { id: string; text: string }

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    const started = await next(e)
    const env = await $.process.hookEnv()
    const home = await $.env.get('HOME')
    const socketPath = `${home}/.switchboard/run/claude-${env.CLAUDE_PID}.sock`

    const take = async () => {
      // The id of a wake already submitted as a prompt but not yet
      // acknowledged: only its ack is retried, so it is never submitted twice.
      let submittedId: string | undefined
      for (;;) {
        try {
          if (submittedId === undefined) {
            const asked = await $.http.fetch('http://switchboard/next', { socketPath, timeoutMs: ASK_MS })
            if (asked.status === 204) continue
            if (!asked.ok) throw new Error(`switchboard answered ${asked.status}`)
            const wake: Wake = JSON.parse(asked.text)
            const submitted = await $.prompt.submit({ text: wake.text, wait: false })
            if (submitted.drop !== undefined) throw new Error('the prompt was not taken')
            submittedId = wake.id
          }
          await $.http.fetch('http://switchboard/ack', { method: 'POST', body: submittedId, socketPath })
          submittedId = undefined
        } catch {
          // switchboard isn't running yet, the wake wasn't taken, or its ack
          // didn't arrive: try again in a while. Once this module unloads,
          // the sleep fails and the loop ends.
          await $.clock.sleep(RETRY_MS)
        }
      }
    }
    void take().catch(() => undefined)
    return started
  })
}
