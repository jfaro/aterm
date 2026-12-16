// Publishes the session this OpenCode TUI shows to aterm, which names, tracks, and resumes the pane from it.
// Install: ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session

import { existsSync, mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { isAbsolute, join } from "node:path"

const POLL_MS = 500
// OpenCode emits `experimental.job.updated` (completed) before waking the parent
// with `<background-result>`, so delay same-session `working -> idle` slightly.
const IDLE_SETTLE_MS = 400
const DEFAULT_TITLE = /^(New|Child) session - \d{4}-\d{2}-\d{2}T/
const SKIP_VALUE_FLAGS = new Set(["prompt", "session", "log-level", "completions"])
const BOOL_FLAGS = new Set([
  "continue",
  "no-continue",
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
const FALSE_VALUES = new Set(["false", "no", "off", "0", "n"])
const BOOL_VALUES = new Set(["true", "yes", "on", "1", "y", ...FALSE_VALUES])
const STATUS_EVENTS = [
  "session.created",
  "session.deleted",
  "session.renamed",
  "session.execution.started",
  "session.execution.succeeded",
  "session.execution.failed",
  "session.execution.interrupted",
  "experimental.job.updated",
  "permission.asked",
  "permission.replied",
  "form.created",
  "form.replied",
  "form.cancelled",
]

function isBoolValue(token) {
  return typeof token === "string" && BOOL_VALUES.has(token.toLowerCase())
}

function isFalseValue(token) {
  return typeof token === "string" && FALSE_VALUES.has(token.toLowerCase())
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

// Allowlist only the flags worth replaying on restore (`--standalone`, `--auto`,
// `--server`, and an optional directory). Everything else (prompts, sessions,
// bundled short flags) is dropped so secrets never reach the sidecar file.
function sanitizeLaunchArgs(argv) {
  const out = []
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]
    if (arg === "--") break
    if (arg.startsWith("--")) {
      const raw = arg.slice(2)
      const eq = raw.indexOf("=")
      const name = eq === -1 ? raw : raw.slice(0, eq)
      const value = eq === -1 ? undefined : raw.slice(eq + 1)
      if (name === "standalone" || name === "auto") {
        let explicit = value
        if (explicit === undefined && isBoolValue(argv[i + 1])) explicit = argv[++i]
        if (!isFalseValue(explicit)) out.push(`--${name}`)
        continue
      }
      if (name === "server") {
        const url = value !== undefined ? value : argv[++i]
        if (url !== undefined) out.push("--server", stripUrlCredentials(url))
        continue
      }
      if (value === undefined) {
        if (SKIP_VALUE_FLAGS.has(name) && i + 1 < argv.length) i++
        else if (BOOL_FLAGS.has(name) && isBoolValue(argv[i + 1])) i++
      }
      continue
    }
    if (arg.startsWith("-") && arg.length > 1) {
      if (!arg.includes("=")) {
        const last = arg[arg.length - 1]
        if ((last === "p" || last === "s") && i + 1 < argv.length) i++
        else if (last === "c" && isBoolValue(argv[i + 1])) i++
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
  const family = api.data.session.family?.(rootId) ?? []
  const ids = [...new Set([sessionId, rootId, ...family])]
  for (const id of ids) {
    const perms = api.data.session.permission?.list(id) ?? []
    const forms = api.data.session.form?.list(id) ?? []
    if (perms.length > 0 || forms.length > 0) return "blocked"
  }
  for (const id of ids) {
    if (api.data.session.status?.(id) === "running") return "working"
  }
  const jobs = api.data.job?.list?.(rootId) ?? []
  if (jobs.some((job) => job?.status === "running")) return "working"
  return "idle"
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
    let syncedRootId = null
    let published = ""
    let publishedSessionId = null
    let publishedStatus = null
    let idleTimer = null
    let failed = false

    const clearIdleTimer = () => {
      if (idleTimer !== null) {
        clearTimeout(idleTimer)
        idleTimer = null
      }
    }

    const runPublish = (allowIdle) => {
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
        const rootId = sessionId ? (api.data.session.root?.(sessionId) ?? sessionId) : null
        if (rootId && rootId !== syncedRootId) {
          syncedRootId = rootId
          Promise.resolve(api.data.job?.sync?.(rootId)).catch(() => {})
        }
        const status = sessionStatus(api, sessionId)
        if (
          status === "idle" &&
          !allowIdle &&
          publishedStatus === "working" &&
          sessionId === publishedSessionId
        ) {
          if (idleTimer === null) {
            idleTimer = setTimeout(() => {
              idleTimer = null
              runPublish(true)
            }, IDLE_SETTLE_MS)
          }
          return
        }
        clearIdleTimer()
        const title = sessionId ? api.data.session.get(sessionId)?.title : undefined
        const entry = JSON.stringify({
          sessionId,
          title: title && !DEFAULT_TITLE.test(title) ? title : null,
          args: launchArgs,
          status,
        })
        if (entry === published && existsSync(file)) return
        mkdirSync(dir, { recursive: true, mode: 0o700 })
        writeFileSync(`${file}.tmp`, entry)
        renameSync(`${file}.tmp`, file)
        published = entry
        publishedSessionId = sessionId
        publishedStatus = status
      } catch (error) {
        if (failed) return
        failed = true
        api.ui.toast.show({ variant: "error", title: "aterm", message: `Cannot publish the session: ${error}` })
      }
    }

    const publish = () => runPublish(false)
    const remove = () => rmSync(file, { force: true })
    process.on("exit", remove)
    const unsubs = STATUS_EVENTS.map((event) => api.data.on?.(event, publish)).filter(Boolean)
    const timer = setInterval(publish, POLL_MS)
    publish()

    return () => {
      clearIdleTimer()
      clearInterval(timer)
      for (const unsub of unsubs) unsub()
      process.off("exit", remove)
      remove()
    }
  },
}
