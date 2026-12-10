// Publishes the session this OpenCode TUI shows to aterm, which names and resumes the pane from it.
// Install: ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session

import { existsSync, mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { isAbsolute, join } from "node:path"

const POLL_MS = 500
const DEFAULT_TITLE = /^(New|Child) session - \d{4}-\d{2}-\d{2}T/
const VALUE_FLAGS = new Set(["s", "session", "p", "prompt", "server", "log-level", "completions"])
const STATUS_EVENTS = [
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "permission.asked",
  "permission.replied",
  "session.form.create",
  "session.form.reply",
  "session.form.cancel",
]

function resolveLaunchArgs(argv) {
  const out = []
  let afterTerminator = false
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (afterTerminator) {
      out.push(arg)
      continue
    }
    if (arg === "--") {
      afterTerminator = true
      out.push(arg)
      continue
    }
    if (arg.startsWith("-")) {
      out.push(arg)
      const raw = arg.startsWith("--") ? arg.slice(2) : arg.slice(1)
      if (!raw.includes("=") && VALUE_FLAGS.has(raw) && i + 1 < argv.length) {
        out.push(argv[++i])
      }
      continue
    }
    // OpenCode already chdir'd to the positional directory, so replace a
    // relative path with process.cwd() to avoid doubling it on restore.
    out.push(isAbsolute(arg) ? arg : process.cwd())
  }
  return out
}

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

    const launchArgs = resolveLaunchArgs(process.argv.slice(2))
    let lastSessionId = null
    let published = ""
    let failed = false
    const publish = () => {
      try {
        const route = api.ui.router.current()
        if (route.type === "session") {
          lastSessionId = route.sessionID ?? null
        } else if (route.type === "home") {
          lastSessionId = null
        }
        const sessionId =
          route.type === "session"
            ? (route.sessionID ?? null)
            : route.type === "home"
              ? null
              : (route.data?.sessionID ?? lastSessionId)
        const title = sessionId ? api.data.session.get(sessionId)?.title : undefined
        const entry = JSON.stringify({
          sessionId,
          title: title && !DEFAULT_TITLE.test(title) ? title : null,
          args: launchArgs,
          status: sessionStatus(api, sessionId),
        })
        if (entry === published && existsSync(file)) return
        mkdirSync(dir, { recursive: true, mode: 0o700 })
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
