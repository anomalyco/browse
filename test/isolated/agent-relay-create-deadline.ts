import { beforeEach, expect, test } from "bun:test"
import { installChrome, settle } from "../chrome-stub"

// Verifies tabs.create enforces CREATE_BUDGET_MS across the mute-setting read and AgentWindow.open(), and still
// binds/aborts (or retains a WAL marker for) a late-returning open. Run by ../isolated.test.ts in its own process.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 400 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}

const wal = async () =>
  ((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating ?? []) as { id: string; tabId?: number }[]

const { TabCleanup } = await import("../../src/background/tab-cleanup")
const { createRelayCommands } = await import("../../src/background/agent-relay/commands")
const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")

function makeCommandHarness() {
  const replies: Record<string, unknown>[] = []
  const socket = {
    readyState: 1, // WebSocket.OPEN
    send: (data: string) => {
      replies.push(JSON.parse(data) as Record<string, unknown>)
    },
  } as unknown as WebSocket & { readyState: number }
  const ctx = {
    socket: socket as WebSocket | undefined,
    log: createAgentRelayLog(),
    relayTabs: new Set<number>(),
    attachingTabs: new Map<number, number>(),
    badges: new Map(),
    pageStatuses: new Map(),
    cdp: { count: 0, errors: 0 },
    notify: () => {},
    badgesChanged: () => {},
    forget: () => {},
    send: () => true,
    reload: () => {},
  }
  const commands = createRelayCommands(ctx as never, {
    sendCommand: async () => ({}),
    evictForeignFrames: async () => 0,
    group: async () => 1,
    ungroup: async () => {},
    consumeCanceledUngroup: () => false,
    netQuiet: { query: async () => ({ armed: false }) } as never,
  })
  return { socket, replies, commands }
}

const includesKey = (keys: unknown, target: string) => {
  const list = Array.isArray(keys) ? keys : typeof keys === "string" ? [keys] : Object.keys((keys as object) ?? {})
  return list.includes(target)
}

beforeEach(async () => {
  stub.state.windows.clear()
  stub.state.tabs.clear()
  stub.state.groups.clear()
  stub.state.focusedWindowId = undefined
  stub.state.lastFocusedWindowId = undefined
  await stub.chrome.storage.local.remove(["tabCleanupCreating", "agentTabsWindow", "muteTabs"])
  await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
})

test("replies with tagged timeout within CREATE_BUDGET_MS when the mute-setting read hangs", async () => {
  const { socket, replies, commands } = makeCommandHarness()
  const realGet = stub.chrome.storage.local.get
  const realCreate = stub.chrome.tabs.create
  const realSetTimeout = globalThis.setTimeout
  const scheduled: number[] = []
  let releaseGet: (() => void) | undefined
  let createCalls = 0
  stub.chrome.storage.local.get = (keys) => {
    if (includesKey(keys, "muteTabs")) {
      return new Promise((resolve) => {
        releaseGet = () => resolve({})
      })
    }
    return realGet(keys)
  }
  stub.chrome.tabs.create = async (options) => {
    createCalls++
    return realCreate(options)
  }
  globalThis.setTimeout = ((fn: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
    if (typeof ms === "number" && ms > 1_000) {
      scheduled.push(ms)
      return realSetTimeout(fn, 10, ...args)
    }
    return realSetTimeout(fn, ms, ...args)
  }) as typeof setTimeout
  const started = performance.now()
  try {
    await commands.handle(socket, JSON.stringify({ id: 1, method: "tabs.create", params: { url: "about:blank" } }))
  } finally {
    globalThis.setTimeout = realSetTimeout
    stub.chrome.storage.local.get = realGet
    stub.chrome.tabs.create = realCreate
    releaseGet?.()
  }
  expect(performance.now() - started).toBeLessThan(1_000)
  expect(scheduled.length).toBeGreaterThanOrEqual(1)
  expect(scheduled[0]).toBeLessThanOrEqual(12_000)
  expect(createCalls).toBe(0)
  expect(await wal()).toEqual([])
  expect(replies[0]).toMatchObject({ id: 1, err: { code: "timeout", ms: 12_000 } })
})

test("replies with tagged timeout when AgentWindow.open hangs, and cleans up (or retains WAL for) a late-returning tab", async () => {
  const { socket, replies, commands } = makeCommandHarness()
  const realGet = stub.chrome.storage.local.get
  const realCreate = stub.chrome.tabs.create
  const realRemove = stub.chrome.tabs.remove
  const realNow = performance.now.bind(performance)
  const winId = [...stub.state.windows.keys()][0]!

  async function startHungOpen(id: number) {
    let offset = 0
    let resolveLate: ((tab: Awaited<ReturnType<typeof realCreate>>) => void) | undefined
    performance.now = () => realNow() + offset
    stub.chrome.storage.local.get = async (keys) => {
      const value = await realGet(keys)
      if (includesKey(keys, "muteTabs")) offset = 11_950
      return value
    }
    stub.chrome.tabs.create = () =>
      new Promise((resolve) => {
        resolveLate = resolve
      })
    const started = realNow()
    try {
      await commands.handle(socket, JSON.stringify({ id, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }))
      expect(realNow() - started).toBeLessThan(1_000)
      expect(resolveLate).toBeDefined()
    } finally {
      performance.now = realNow
      stub.chrome.storage.local.get = realGet
      stub.chrome.tabs.create = realCreate
    }
    return resolveLate!
  }

  // 1. Late-returning tab after timeout is bound, closed, and cleared from the WAL.
  const resolveFirst = await startHungOpen(2)
  expect(replies[0]).toMatchObject({ id: 2, err: { code: "timeout", ms: 12_000 } })
  const lateTab = await realCreate({ windowId: winId, url: "about:blank", active: false })
  resolveFirst(lateTab)
  await until(async () => !stub.state.tabs.has(lateTab.id) && (await wal()).length === 0)
  expect(await TabCleanup.isTracked(lateTab.id)).toBe(false)

  // 2. If closing the late-returning tab fails, its WAL marker is retained so reconcileCreates closes it later.
  const resolveSecond = await startHungOpen(3)
  expect(replies[1]).toMatchObject({ id: 3, err: { code: "timeout", ms: 12_000 } })
  const failedLateTab = await realCreate({ windowId: winId, url: "about:blank", active: false })
  let removeAttempted = false
  stub.chrome.tabs.remove = async () => {
    removeAttempted = true
    throw new Error("Tabs cannot be edited right now")
  }
  try {
    resolveSecond(failedLateTab)
    await until(async () => removeAttempted && (await wal()).length === 1)
    for (let i = 0; i < 10; i++) await settle()
  } finally {
    stub.chrome.tabs.remove = realRemove
  }
  expect(stub.state.tabs.has(failedLateTab.id)).toBe(true)
  const closed = await TabCleanup.reconcileCreates(() => false)
  expect(closed.map((t) => t.tabId)).toEqual([failedLateTab.id])
  expect(stub.state.tabs.has(failedLateTab.id)).toBe(false)
  expect(await wal()).toEqual([])

  // 3. A late-returning tab that was independently tracked is kept open and tracked, with its WAL marker cleared.
  const resolveThird = await startHungOpen(4)
  expect(replies[2]).toMatchObject({ id: 4, err: { code: "timeout", ms: 12_000 } })
  const trackedLateTab = await realCreate({ windowId: winId, url: "about:blank", active: false })
  TabCleanup.track(trackedLateTab.id)
  resolveThird(trackedLateTab)
  await until(async () => (await wal()).length === 0)
  for (let i = 0; i < 10; i++) await settle()
  expect(stub.state.tabs.has(trackedLateTab.id)).toBe(true)
  expect(await TabCleanup.isTracked(trackedLateTab.id)).toBe(true)
  expect(await wal()).toEqual([])
})

test("aborts with tagged timeout when commit resolves after the deadline before the timeout timer fires", async () => {
  const { socket, replies, commands } = makeCommandHarness()
  const realNow = performance.now.bind(performance)
  const realCreate = stub.chrome.tabs.create
  const realSet = stub.chrome.storage.local.set

  for (const [id, jumpTo] of [[10, 12_000], [11, 12_050]] as const) {
    let now = 1_000
    let createdId: number | undefined
    let jumped = false
    performance.now = () => now
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      createdId = tab.id
      return tab
    }
    stub.chrome.storage.local.set = async (items) => {
      await realSet(items)
      if (!jumped && "tabCleanup" in (items as Record<string, unknown>)) {
        jumped = true
        now = 1_000 + jumpTo
      }
    }
    try {
      await commands.handle(socket, JSON.stringify({ id, method: "tabs.create", params: { url: "https://example.com/" } }))
    } finally {
      performance.now = realNow
      stub.chrome.tabs.create = realCreate
      stub.chrome.storage.local.set = realSet
    }
    expect(jumped).toBe(true)
    expect(createdId).toBeDefined()
    expect(replies.find((r) => r.id === id)).toMatchObject({ id, err: { code: "timeout", ms: 12_000 } })
    expect(stub.state.tabs.has(createdId!)).toBe(false)
    expect(await TabCleanup.isTracked(createdId!)).toBe(false)
    const saved = ((await stub.chrome.storage.local.get("tabCleanup")).tabCleanup ?? {}) as Record<string, unknown>
    expect(saved[String(createdId!)]).toBeUndefined()
    expect(await wal()).toEqual([])
  }
})

test("requires creation-result tabs[0] ownership proof instead of querying a new window's current first tab", async () => {
  const { socket, replies, commands } = makeCommandHarness()
  const realCreateWindow = stub.chrome.windows.create
  const realQuery = stub.chrome.tabs.query
  const realGet = stub.chrome.storage.local.get
  const realNow = performance.now.bind(performance)

  // Prepare a window whose first tab is an unrelated inactive about:blank user tab, then omit `tabs` from create().
  const win = await realCreateWindow({ url: "about:blank", focused: false })
  const userTabId = win.tabs[0]!.id
  await stub.chrome.tabs.create({ windowId: win.id, url: "https://other.example/", active: true })
  const unpopulated = { ...win, tabs: undefined } as unknown as Awaited<ReturnType<typeof realCreateWindow>>

  let queryCalls = 0
  stub.chrome.tabs.query = async (query) => {
    if (query?.windowId === win.id) queryCalls++
    return realQuery(query)
  }
  try {
    // 1. Synchronous (within-budget) create without tabs[0] fails without querying or binding the user tab.
    stub.chrome.windows.create = async () => unpopulated
    try {
      await commands.handle(socket, JSON.stringify({ id: 20, method: "tabs.create", params: { url: "about:blank", newWindow: true } }))
    } finally {
      stub.chrome.windows.create = realCreateWindow
    }
    expect(replies.find((r) => r.id === 20)).toMatchObject({ id: 20, error: "The new window has no tab" })
    expect(queryCalls).toBe(0)
    expect(stub.state.tabs.has(userTabId)).toBe(true)
    expect(await wal()).toEqual([])

    // 2. Late-returning create after timeout without tabs[0] never queries, binds, or closes the user tab.
    let offset = 0
    let resolveLate: ((value: Awaited<ReturnType<typeof realCreateWindow>>) => void) | undefined
    performance.now = () => realNow() + offset
    stub.chrome.storage.local.get = async (keys) => {
      const value = await realGet(keys)
      if (includesKey(keys, "muteTabs")) offset = 11_950
      return value
    }
    stub.chrome.windows.create = () =>
      new Promise((resolve) => {
        resolveLate = resolve
      })
    await commands.handle(socket, JSON.stringify({ id: 21, method: "tabs.create", params: { url: "about:blank", newWindow: true } }))
    expect(replies.find((r) => r.id === 21)).toMatchObject({ id: 21, err: { code: "timeout", ms: 12_000 } })
    expect(resolveLate).toBeDefined()
    resolveLate!(unpopulated)
    for (let i = 0; i < 10; i++) await settle()
  } finally {
    performance.now = realNow
    stub.chrome.storage.local.get = realGet
    stub.chrome.windows.create = realCreateWindow
    stub.chrome.tabs.query = realQuery
  }
  expect(queryCalls).toBe(0)
  expect(stub.state.tabs.has(userTabId)).toBe(true)
  expect(await TabCleanup.isTracked(userTabId)).toBe(false)
  expect(await wal()).toEqual([])
})

test("invalidates a timed-out close before releasing its fence so a late tabs.get cannot remove an adopted tab", async () => {
  const winId = [...stub.state.windows.keys()][0]!
  const otherTabId = [...stub.state.tabs.keys()][0]!
  const tab = await stub.chrome.tabs.create({ windowId: winId, url: "about:blank", active: false })
  const session = TabCleanup.startCreate("about:blank")
  await session.bind(tab.id)

  const realGet = stub.chrome.tabs.get
  const realRemove = stub.chrome.tabs.remove
  const realSetTimeout = globalThis.setTimeout
  let resolveStalledGet: ((value: Awaited<ReturnType<typeof realGet>>) => void) | undefined
  let removeCalls = 0

  stub.chrome.tabs.get = (id) => {
    if (id === tab.id && !resolveStalledGet) {
      return new Promise((resolve) => {
        resolveStalledGet = resolve
      })
    }
    return realGet(id)
  }
  stub.chrome.tabs.remove = async (ids) => {
    const list = Array.isArray(ids) ? ids : [ids]
    if (list.includes(tab.id)) removeCalls++
    return realRemove(ids)
  }
  globalThis.setTimeout = ((fn: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
    if (typeof ms === "number" && ms >= 5_000) return realSetTimeout(fn, 10, ...args)
    return realSetTimeout(fn, ms, ...args)
  }) as typeof setTimeout

  try {
    await session.abort()
    expect(resolveStalledGet).toBeDefined()
    expect((await wal()).map((entry) => entry.tabId)).toEqual([tab.id])

    // User adopts the tab (activates it), reconcileCreates prunes the WAL (proving fence release), then user switches away.
    await stub.chrome.tabs.update(tab.id, { active: true })
    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    expect(await wal()).toEqual([])
    await stub.chrome.tabs.update(otherTabId, { active: true })
    expect(stub.state.tabs.get(tab.id)?.active).toBe(false)

    // The stalled read now resolves with the inactive about:blank tab; the disarmed close must not remove it.
    resolveStalledGet!({ ...stub.state.tabs.get(tab.id)! })
    for (let i = 0; i < 10; i++) await settle()
  } finally {
    globalThis.setTimeout = realSetTimeout
    stub.chrome.tabs.get = realGet
    stub.chrome.tabs.remove = realRemove
  }

  expect(removeCalls).toBe(0)
  expect(stub.state.tabs.has(tab.id)).toBe(true)
})

test("aborts with tagged timeout when the deadline expires in the microtask between beforeSend and send", async () => {
  const { socket, replies, commands } = makeCommandHarness()
  const realNow = performance.now.bind(performance)
  const realCreate = stub.chrome.tabs.create
  const realSet = stub.chrome.storage.local.set

  let now = 1_000
  let createdId: number | undefined
  let commitPersisted = false
  let beforeSendChecked = false
  let expiredInMicrotask = false

  performance.now = () => {
    if (commitPersisted && !beforeSendChecked) {
      beforeSendChecked = true
      // Let beforeSend's post-commit check pass, then cross the deadline before `await hook.beforeSend()` resumes.
      queueMicrotask(() => {
        now = 1_000 + 12_000
        expiredInMicrotask = true
      })
      return 1_000 + 11_999
    }
    return now
  }
  stub.chrome.tabs.create = async (options) => {
    const tab = await realCreate(options)
    createdId = tab.id
    return tab
  }
  stub.chrome.storage.local.set = async (items) => {
    await realSet(items)
    if ("tabCleanup" in (items as Record<string, unknown>)) commitPersisted = true
  }

  try {
    await commands.handle(socket, JSON.stringify({ id: 30, method: "tabs.create", params: { url: "https://example.com/" } }))
  } finally {
    performance.now = realNow
    stub.chrome.tabs.create = realCreate
    stub.chrome.storage.local.set = realSet
  }

  expect(beforeSendChecked).toBe(true)
  expect(expiredInMicrotask).toBe(true)
  expect(createdId).toBeDefined()
  expect(replies).toHaveLength(1)
  expect(replies[0]).toMatchObject({ id: 30, err: { code: "timeout", ms: 12_000 } })
  expect(replies[0]!.result).toBeUndefined()
  expect(stub.state.tabs.has(createdId!)).toBe(false)
  expect(await TabCleanup.isTracked(createdId!)).toBe(false)
  const saved = ((await stub.chrome.storage.local.get("tabCleanup")).tabCleanup ?? {}) as Record<string, unknown>
  expect(saved[String(createdId!)]).toBeUndefined()
  expect(await wal()).toEqual([])
})
