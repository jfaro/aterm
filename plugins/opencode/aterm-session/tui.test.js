import assert from "node:assert/strict"
import { mkdtempSync, readFileSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { describe, it } from "node:test"
import plugin from "./tui.js"

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

function createHarness({
  route = { type: "session", sessionID: "ses_root" },
  rootById = {},
  familyByRoot = {},
  statuses = {},
  permissions = {},
  jobsByRoot = {},
} = {}) {
  const dir = mkdtempSync(join(tmpdir(), "aterm-session-test-"))
  const socket = join(dir, "aterm.sock")
  const sidecar = join(`${socket}.opencode`, `${process.pid}.json`)
  const listeners = new Map()

  const state = {
    route,
    rootById: { ...rootById },
    familyByRoot: { ...familyByRoot },
    statuses: { ...statuses },
    permissions: { ...permissions },
    jobsByRoot: { ...jobsByRoot },
  }

  const api = {
    ui: {
      router: { current: () => state.route },
      toast: { show: () => {} },
    },
    data: {
      on(event, fn) {
        let set = listeners.get(event)
        if (!set) {
          set = new Set()
          listeners.set(event, set)
        }
        set.add(fn)
        return () => set.delete(fn)
      },
      session: {
        get: () => undefined,
        root: (id) => state.rootById[id] ?? id,
        family: (rootId) => state.familyByRoot[rootId] ?? [rootId],
        status: (id) => state.statuses[id] ?? "idle",
        permission: { list: (id) => state.permissions[id] ?? [] },
        form: { list: () => [] },
      },
      job: {
        list: (rootId) => state.jobsByRoot[rootId] ?? [],
      },
    },
  }

  const prevSocket = process.env.ATERM_SOCKET
  process.env.ATERM_SOCKET = socket

  return {
    state,
    emit(event, payload = {}) {
      for (const fn of listeners.get(event) ?? []) fn(payload)
    },
    read() {
      return JSON.parse(readFileSync(sidecar, "utf8"))
    },
    async start() {
      const cleanup = await plugin.setup(api)
      return () => {
        cleanup?.()
        if (prevSocket === undefined) delete process.env.ATERM_SOCKET
        else process.env.ATERM_SOCKET = prevSocket
        rmSync(dir, { recursive: true, force: true })
      }
    },
  }
}

describe("aterm-session status reporting", () => {
  it("reports working while a child subagent is running after the parent pauses", async () => {
    const h = createHarness({
      familyByRoot: { ses_root: ["ses_root", "ses_child"] },
      rootById: { ses_child: "ses_root" },
      statuses: { ses_root: "idle", ses_child: "running" },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")
    } finally {
      stop()
    }
  })

  it("reports idle when only a root-owned background shell job is running", async () => {
    const h = createHarness({
      statuses: { ses_root: "idle" },
      jobsByRoot: {
        ses_root: [{ id: "sh_1", kind: "shell", status: "running", sessionID: "ses_root" }],
      },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "idle")
    } finally {
      stop()
    }
  })

  it("reports working while a child-owned background shell job is running", async () => {
    const h = createHarness({
      familyByRoot: { ses_root: ["ses_root", "ses_child"] },
      rootById: { ses_child: "ses_root" },
      statuses: { ses_root: "idle", ses_child: "idle" },
      jobsByRoot: {
        ses_root: [{ id: "sh_1", kind: "shell", status: "running", sessionID: "ses_child" }],
      },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")
    } finally {
      stop()
    }
  })

  it("reports working while a non-shell background job is running", async () => {
    const h = createHarness({
      statuses: { ses_root: "idle" },
      jobsByRoot: {
        ses_root: [{ id: "cm_1", kind: "codemode", status: "running", sessionID: "ses_root" }],
      },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")
    } finally {
      stop()
    }
  })

  it("prioritizes blocked over working when any session in the family waits on input", async () => {
    const h = createHarness({
      familyByRoot: { ses_root: ["ses_root", "ses_child"] },
      rootById: { ses_child: "ses_root" },
      statuses: { ses_root: "idle", ses_child: "running" },
      permissions: { ses_child: [{ id: "perm_1" }] },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "blocked")
    } finally {
      stop()
    }
  })

  it("does not blip to idle during the job completion to parent wake handover", async () => {
    const h = createHarness({
      statuses: { ses_root: "idle" },
      jobsByRoot: {
        ses_root: [{ id: "cm_1", kind: "codemode", status: "running", sessionID: "ses_root" }],
      },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")

      h.state.jobsByRoot.ses_root = []
      h.emit("experimental.job.updated", { data: { info: { id: "cm_1", status: "completed" } } })
      assert.equal(h.read().status, "working")

      await sleep(80)
      assert.equal(h.read().status, "working")
      h.state.statuses.ses_root = "running"
      h.emit("session.execution.started", { data: { sessionID: "ses_root" } })
      assert.equal(h.read().status, "working")

      await sleep(250)
      h.state.statuses.ses_root = "idle"
      h.emit("session.execution.succeeded", { data: { sessionID: "ses_root" } })
      assert.equal(h.read().status, "working")

      await sleep(200)
      assert.equal(h.read().status, "working")

      await sleep(250)
      assert.equal(h.read().status, "idle")
    } finally {
      stop()
    }
  })

  it("keeps working across child-to-root navigation during handover", async () => {
    const h = createHarness({
      route: { type: "session", sessionID: "ses_child" },
      familyByRoot: { ses_root: ["ses_root", "ses_child"] },
      rootById: { ses_child: "ses_root" },
      statuses: { ses_root: "idle", ses_child: "running" },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")

      h.state.statuses.ses_child = "idle"
      h.state.route = { type: "session", sessionID: "ses_root" }
      h.emit("session.execution.succeeded", { data: { sessionID: "ses_child" } })
      assert.equal(h.read().sessionId, "ses_root")
      assert.equal(h.read().status, "working")

      await sleep(450)
      assert.equal(h.read().status, "idle")
    } finally {
      stop()
    }
  })

  it("publishes idle immediately when switching to an idle session", async () => {
    const h = createHarness({
      statuses: { ses_root: "running", ses_other: "idle" },
    })
    const stop = await h.start()
    try {
      assert.equal(h.read().status, "working")

      h.state.route = { type: "session", sessionID: "ses_other" }
      h.emit("session.renamed")
      assert.equal(h.read().sessionId, "ses_other")
      assert.equal(h.read().status, "idle")
    } finally {
      stop()
    }
  })
})
