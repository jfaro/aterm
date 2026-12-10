// Publishes the session this OpenCode TUI shows to aterm, which names and resumes the pane from it.
// Install: ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session

import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { join } from "node:path"

const POLL_MS = 500
const DEFAULT_TITLE = /^(New|Child) session - \d{4}-\d{2}-\d{2}T/
const STATUS_EVENTS = [
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "permission.asked",
  "permission.replied",
]

function sessionStatus(api, sessionId) {
  if (!sessionId) return "idle"
  const rootId = api.data.session.root?.(sessionId) ?? sessionId
  const family = api.data.session.family?.(rootId) ?? [sessionId]
  const ids = family.includes(sessionId) ? family : [sessionId, ...family]
  for (const id of ids) {
    const perms = api.data.session.permission?.list(id) ?? []
    const forms = api.data.session.form?.list(id) ?? []
    if (perms.length > 0 || forms.length > 0) return "blocked"
  }
  return api.data.session.status?.(sessionId) === "running" ? "working" : "idle"
}

export default {
  id: "aterm.session",
  async setup(api) {
    const socket = process.env.ATERM_SOCKET
    if (!socket) return

    const dir = `${socket}.opencode`
    const file = join(dir, `${process.pid}.json`)
    mkdirSync(dir, { recursive: true, mode: 0o700 })

    let published = ""
    let failed = false
    const publish = () => {
      try {
        const route = api.ui.router.current()
        const sessionId = route.type === "session" ? route.sessionID : null
        const title = sessionId ? api.data.session.get(sessionId)?.title : undefined
        const entry = JSON.stringify({
          sessionId,
          title: title && !DEFAULT_TITLE.test(title) ? title : null,
          args: process.argv.slice(2),
          status: sessionStatus(api, sessionId),
        })
        if (entry === published) return
        writeFileSync(`${file}.tmp`, entry)
        renameSync(`${file}.tmp`, file)
        published = entry
      } catch (error) {
        if (failed) return
        failed = true
        api.ui.toast.show({ variant: "error", title: "aterm", message: `Cannot publish the session: ${error}` })
      }
    }

    const remove = () => rmSync(file, { force: true })
    process.on("exit", remove)
    const unsubs = STATUS_EVENTS.map((event) => api.data.on?.(event, publish)).filter(Boolean)
    const timer = setInterval(publish, POLL_MS)
    publish()

    return () => {
      clearInterval(timer)
      for (const unsub of unsubs) unsub()
      process.off("exit", remove)
      remove()
    }
  },
}
