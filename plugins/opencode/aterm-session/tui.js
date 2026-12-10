// Publishes the session this OpenCode TUI shows to aterm, which names and resumes the pane from it.
// Install: ln -s <aterm checkout>/plugins/opencode/aterm-session ~/.config/opencode/plugins/aterm-session

import { mkdirSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { join } from "node:path"

const POLL_MS = 500
const DEFAULT_TITLE = /^(New|Child) session - \d{4}-\d{2}-\d{2}T/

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
    const timer = setInterval(publish, POLL_MS)
    publish()

    return () => {
      clearInterval(timer)
      process.off("exit", remove)
      remove()
    }
  },
}
