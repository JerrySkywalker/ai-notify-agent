import { spawnSync } from 'node:child_process'

const config = /* AINOTIFY_CONFIG */ null

export default {
  id: 'ainotify-opencode',
  async setup(ctx) {
    const abort = new AbortController()
    const executions = new Map()
    async function capture() {
      for await (const event of ctx.event.subscribe({ signal: abort.signal })) {
        const sessionId = event.data?.sessionID
        if (!sessionId) continue
        if (event.type === 'session.execution.started') {
          executions.set(sessionId, { parts: new Map(), messageId: null, cwd: null, finished: false })
          continue
        }
        const execution = executions.get(sessionId)
        if (!execution) continue
        if (event.type === 'session.step.started') {
          execution.parts.clear()
          execution.messageId = event.data.assistantMessageID
          execution.finished = false
        } else if (event.type === 'session.text.ended') {
          const { assistantMessageID, ordinal, text } = event.data
          if (execution.messageId !== assistantMessageID) execution.parts.clear()
          execution.messageId = assistantMessageID
          execution.parts.set(ordinal, text)
          execution.cwd = event.location?.directory
        } else if (event.type === 'session.step.ended') {
          execution.finished = event.data.finish === 'stop'
          if (execution.finished && event.data.assistantMessageID !== execution.messageId) {
            execution.parts.clear()
            execution.messageId = event.data.assistantMessageID
          }
          execution.cwd = event.location?.directory ?? execution.cwd
        } else if (event.type === 'session.execution.succeeded') {
          executions.delete(sessionId)
          if (!execution.finished || !execution.cwd || !execution.messageId) continue
          const message = [...execution.parts.entries()].sort(([a], [b]) => a - b).map(([, text]) => text).join('\n\n')
          const payload = JSON.stringify({ session_id: sessionId, message_id: execution.messageId,
            occurred_at_ms: event.created, cwd: execution.cwd, message })
          // OpenCode CLI can exit as soon as it sees success. Persist the spool before yielding.
          const result = spawnSync(config.binary, config.arguments, { input: payload, windowsHide: true, timeout: 5000 })
          if (result.error || result.status !== 0) console.error('AINotify could not record the OpenCode completion')
        } else if (event.type === 'session.execution.failed' || event.type === 'session.execution.interrupted') {
          executions.delete(sessionId)
        }
      }
    }
    void capture().catch((error) => {
      if (!abort.signal.aborted) console.error('AINotify OpenCode listener:', error.message)
    })
    return () => abort.abort()
  },
}
