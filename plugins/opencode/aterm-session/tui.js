// Publishes the session this OpenCode TUI shows to aterm, which names and resumes the pane from it.
// Install: ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session

import { existsSync, mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { isAbsolute, join } from "node:path"

const POLL_MS = 500
const DEFAULT_TITLE = /^(New|Child) session - \d{4}-\d{2}-\d{2}T/
const CONVERSATION_FLAGS = new Set(["c", "continue", "no-continue"])
const CONVERSATION_VALUE_FLAGS = new Set(["s", "session", "p", "prompt"])
const KEPT_BOOL_FLAGS = new Set([
  "standalone",
  "no-standalone",
  "auto",
  "no-auto",
  "print-logs",
  "no-print-logs",
  "wizard",
  "no-wizard",
  "yolo",
  "no-yolo",
  "dangerously-skip-permissions",
  "no-dangerously-skip-permissions",
])
const KEPT_VALUE_FLAGS = new Set(["server", "log-level", "completions"])
const BOOL_VALUES = new Set(["true", "false", "yes", "no", "on", "off", "1", "0", "y", "n"])
const STATUS_EVENTS = [
  "session.renamed",
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "permission.asked",
  "permission.replied",
  "form.created",
  "form.replied",
  "form.cancelled",
]

function isBoolValue(token) {
  return typeof token === "string" && BOOL_VALUES.has(token.toLowerCase())
}

function stripUrlCredentials(url) {
  const schemeEnd = url.indexOf("://")
  const authorityStart = schemeEnd === -1 ? 0 : schemeEnd + 3
  const rest = url.slice(authorityStart)
  const delim = rest.search(/[/?#]/)
  const authority = delim === -1 ? rest : rest.slice(0, delim)
  const at = authority.lastIndexOf("@")
  if (at === -1) return url
  return url.slice(0, authorityStart) + rest.slice(at + 1)
}

function sanitizeLaunchArgs(argv) {
  const out = []
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === "--") break
    if (arg.startsWith("--")) {
      const raw = arg.slice(2)
      const eq = raw.indexOf("=")
      const name = eq === -1 ? raw : raw.slice(0, eq)
      const hasValue = eq !== -1
      if (CONVERSATION_FLAGS.has(name)) {
        if (!hasValue && isBoolValue(argv[i + 1])) i++
        continue
      }
      if (CONVERSATION_VALUE_FLAGS.has(name)) {
        if (!hasValue && i + 1 < argv.length) i++
        continue
      }
      if (name === "server" && hasValue) {
        const prefix = arg.slice(0, arg.indexOf("=") + 1)
        out.push(prefix + stripUrlCredentials(arg.slice(prefix.length)))
        continue
      }
      out.push(arg)
      if (!hasValue && KEPT_BOOL_FLAGS.has(name) && isBoolValue(argv[i + 1])) {
        out.push(argv[++i])
      } else if (!hasValue && KEPT_VALUE_FLAGS.has(name) && i + 1 < argv.length) {
        const value = argv[++i]
        out.push(name === "server" ? stripUrlCredentials(value) : value)
      }
      continue
    }
    if (arg.startsWith("-") && arg.length > 1) {
      const eq = arg.indexOf("=")
      const letters = eq === -1 ? arg.slice(1) : arg.slice(1, eq)
      const eqTail = eq === -1 ? "" : arg.slice(eq)
      // Handle single and bundled short flags such as `-c`, `-p`, `-cp`, `-cp=val`, `-cs=val`.
      let kept = ""
      let consumedNext = false
      let droppedEq = false
      for (let j = 0; j < letters.length; j++) {
        const ch = letters[j]
        const isLast = j === letters.length - 1
        if (CONVERSATION_FLAGS.has(ch)) {
          if (isLast) {
            if (eq !== -1) droppedEq = true
            else if (isBoolValue(argv[i + 1])) consumedNext = true
          }
          continue
        }
        if (CONVERSATION_VALUE_FLAGS.has(ch)) {
          if (eq !== -1) droppedEq = true
          else if (isLast && i + 1 < argv.length) consumedNext = true
          break
        }
        kept += ch
      }
      if (kept.length > 0) out.push(`-${kept}${droppedEq ? "" : eqTail}`)
      if (consumedNext) i++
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
  const family = api.data.session.family?.(rootId) ?? []
  const ids = [...new Set([sessionId, rootId, ...family])]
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

    const launchArgs = sanitizeLaunchArgs(process.argv.slice(2))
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
