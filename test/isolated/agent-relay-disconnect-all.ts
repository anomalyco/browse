import { expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// Direct unit test for createAgentRelay().activeCount() and createAgentRelay().disconnectAll():
// verifies exact count reporting, clean cancellation of in-flight CDP commands without re-attaching,
// relay notification, user tab preservation, and idempotency when 0 tabs are active. Run by ../isolated.test.ts.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19932
let socket = installFakeRelaySocket({ port: PORT, token: TOKEN })

let attachCalls = 0
const detached: number[] = []
const realAttach = stub.chrome.debugger.attach as (target: { tabId?: number }, version: string) => Promise<void>
const realDetach = stub.chrome.debugger.detach as (target: { tabId?: number }) => Promise<void>
;(stub.chrome.debugger as unknown as { attach: unknown; detach: unknown }).attach = async (
  target: { tabId?: number },
  version: string,
) => {
  attachCalls++
  return realAttach(target, version)
}
;(stub.chrome.debugger as unknown as { detach: unknown }).detach = async (target: { tabId?: number }) => {
  if (target.tabId !== undefined) detached.push(target.tabId)
  return realDetach(target)
}

let holdCdpMethods = new Set<string>()
const realSendCommand = stub.chrome.debugger.sendCommand as (
  target: { tabId?: number },
  method: string,
  params?: Record<string, unknown>,
) => Promise<Record<string, unknown>>
;(stub.chrome.debugger as unknown as { sendCommand: unknown }).sendCommand = async (
  target: { tabId?: number },
  method: string,
  params?: Record<string, unknown>,
) => {
  if (holdCdpMethods.has(method)) return new Promise(() => {})
  return realSendCommand(target, method, params)
}

await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
const { createAgentRelay } = await import("../../src/background/agent-relay")
let badgeRefreshes = 0
const relay = createAgentRelay({
  changed: () => {},
  badgesChanged: () => {
    badgeRefreshes++
  },
})

async function until(check: () => boolean) {
  for (let i = 0; i < 300 && !check(); i++) await settle()
  expect(check()).toBe(true)
}

let nextCommand = 1
async function command(method: string, params: Record<string, unknown>) {
  const id = nextCommand++
  socket().deliver({ id, method, params })
  await until(() => socket().received.some((message) => message.id === id))
  return socket().received.find((message) => message.id === id)!
}

await until(() => relay.state().status === "connected")

test("activeCount tracks attached tabs and disconnectAll detaches all, fails in-flight CDP without reattach, and is idempotent", async () => {
  expect(relay.activeCount()).toBe(0)
  expect(await relay.disconnectAll()).toBe(0)

  const win = await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
  const userTab = win.tabs[0]!.id
  const created = await command("tabs.create", { url: "https://agent.example/", active: false })
  const agentTab = (created.result as { tabId: number }).tabId

  expect((await command("debugger.attach", { tabId: userTab })).error).toBeUndefined()
  expect(relay.activeCount()).toBe(1)
  expect(relay.isAttached(userTab)).toBe(true)

  expect((await command("debugger.attach", { tabId: agentTab })).error).toBeUndefined()
  expect(relay.activeCount()).toBe(2)
  expect(relay.isAttached(agentTab)).toBe(true)

  // Start an in-flight CDP command on the agent tab so disconnectAll must cancel it without re-attaching.
  holdCdpMethods = new Set(["Runtime.evaluate"])
  const cdpId = nextCommand++
  socket().deliver({
    id: cdpId,
    method: "debugger.sendCommand",
    params: { tabId: agentTab, method: "Runtime.evaluate", params: { expression: "1+1" } },
  })
  await settle()

  const attachesBefore = attachCalls
  const refreshesBefore = badgeRefreshes
  socket().received.length = 0
  detached.length = 0

  const count = await relay.disconnectAll()
  expect(count).toBe(2)
  expect(relay.activeCount()).toBe(0)
  expect(relay.isAttached(userTab)).toBe(false)
  expect(relay.isAttached(agentTab)).toBe(false)
  expect(badgeRefreshes).toBeGreaterThan(refreshesBefore)

  // In-flight CDP command failed cleanly and did NOT trigger a re-attach.
  await until(() => socket().received.some((message) => message.id === cdpId))
  const cdpReply = socket().received.find((message) => message.id === cdpId)!
  expect(cdpReply.error).toBeDefined()
  await new Promise((resolve) => setTimeout(resolve, 70))
  expect(attachCalls).toBe(attachesBefore)

  // Both tabs detached, reported canceled_by_user, and stayed open.
  expect([...detached].sort((a, b) => a - b)).toEqual([userTab, agentTab].sort((a, b) => a - b))
  expect(
    socket()
      .received.filter((m) => m.method === "debugger.detached" && m.params?.reason === "canceled_by_user")
      .map((m) => Number(m.params?.tabId))
      .sort((a, b) => a - b),
  ).toEqual([userTab, agentTab].sort((a, b) => a - b))
  expect(stub.state.tabs.has(userTab)).toBe(true)
  expect(stub.state.tabs.has(agentTab)).toBe(true)

  holdCdpMethods.clear()

  // Idempotent when called again with 0 active tabs.
  expect(await relay.disconnectAll()).toBe(0)
})

test("disconnectAll does not reattach during interrupted Page.navigate or an already-running recovery", async () => {
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const realTabsGet = stub.chrome.tabs.get.bind(stub.chrome.tabs)
  const realAttachFn = (stub.chrome.debugger as unknown as { attach: (target: { tabId?: number }, version: string) => Promise<void> }).attach
  const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent

  // Case 1: Page.navigate interrupted by disconnectAll with delayed tabs.get (repro from review #1).
  const win1 = await stub.chrome.windows.create({ url: "https://nav.example/", focused: true })
  const navTab = win1.tabs[0]!.id
  expect((await command("debugger.attach", { tabId: navTab })).error).toBeUndefined()
  expect(relay.activeCount()).toBe(1)

  stub.chrome.tabs.get = async (id: number) => {
    await new Promise((resolve) => setTimeout(resolve, 10))
    return realTabsGet(id)
  }
  holdCdpMethods = new Set(["Page.navigate"])
  try {
    const navId = nextCommand++
    socket().deliver({
      id: navId,
      method: "debugger.sendCommand",
      params: { tabId: navTab, method: "Page.navigate", params: { url: "https://nav.example/next" } },
    })
    await settle()

    const attachesBefore = attachCalls
    const count = await relay.disconnectAll()
    expect(count).toBe(1)
    await until(() => socket().received.some((message) => message.id === navId))
    await new Promise((resolve) => setTimeout(resolve, 80))

    expect(attachCalls).toBe(attachesBefore)
    expect(relay.activeCount()).toBe(0)
    expect(relay.isAttached(navTab)).toBe(false)
    expect(DebuggerHub.attachedTabs()).toEqual([])
  } finally {
    holdCdpMethods.clear()
    stub.chrome.tabs.get = realTabsGet
  }

  // Case 2: Already-running target_closed recovery interrupted by disconnectAll mid-flight.
  const win2 = await stub.chrome.windows.create({ url: "https://recover.example/", focused: true })
  const recTab = win2.tabs[0]!.id
  expect((await command("debugger.attach", { tabId: recTab })).error).toBeUndefined()
  expect(relay.activeCount()).toBe(1)

  let releaseGet!: () => void
  const getHeld = new Promise<void>((resolve) => {
    releaseGet = resolve
  })
  let holdingGet = true
  stub.chrome.tabs.get = async (id: number) => {
    if (holdingGet && id === recTab) {
      holdingGet = false
      await getHeld
    }
    return realTabsGet(id)
  }
  try {
    const attachesBefore = attachCalls
    event("debugger.onDetach").emit({ tabId: recTab }, "target_closed")
    await settle()

    // Disconnect while recover() is suspended in tabs.get.
    const count = await relay.disconnectAll()
    expect(count).toBe(1)
    releaseGet()
    await new Promise((resolve) => setTimeout(resolve, 80))

    expect(attachCalls).toBe(attachesBefore)
    expect(relay.activeCount()).toBe(0)
    expect(relay.isAttached(recTab)).toBe(false)
    expect(DebuggerHub.attachedTabs()).toEqual([])
  } finally {
    stub.chrome.tabs.get = realTabsGet
    ;(stub.chrome.debugger as unknown as { attach: unknown }).attach = realAttachFn
  }
})

test("disconnectAll cancels offline queued toolbar clicks so they clear their badge and never emit toolbar.clicked on reconnect", async () => {
  class OfflineSocket {
    static readonly CONNECTING = 0
    static readonly OPEN = 1
    static readonly CLOSING = 2
    static readonly CLOSED = 3
    readyState = OfflineSocket.CLOSED
    onopen: ((event: unknown) => void) | null = null
    onmessage: ((event: { data: string }) => void) | null = null
    onclose: ((event: unknown) => void) | null = null
    constructor(readonly url: string) {
      queueMicrotask(() => this.onclose?.({ code: 1006, reason: "", wasClean: false }))
    }
    send() {}
    close() {
      this.readyState = OfflineSocket.CLOSED
      this.onclose?.({ code: 1000, reason: "", wasClean: true })
    }
  }

  const win = await stub.chrome.windows.create({ url: "https://queue.example/", focused: true })
  const tabId = win.tabs[0]!.id
  expect((await command("debugger.attach", { tabId })).error).toBeUndefined()
  expect(relay.activeCount()).toBe(1)

  const FakeWebSocket = globalThis.WebSocket
  try {
    // Drop the relay and queue an offline take-back click on the attached tab.
    socket().drop()
    globalThis.WebSocket = OfflineSocket as unknown as typeof WebSocket
    await until(() => relay.state().status !== "connected")

    await relay.attachTab(tabId)
    await settle()
    expect(relay.badge(tabId)?.text).toBe("…")

    // Disconnecting must clear the queued click, badge, and persisted storage entry.
    expect(await relay.disconnectAll()).toBe(1)
    expect(relay.activeCount()).toBe(0)
    expect(relay.badge(tabId)).toBeUndefined()
    const stored = (await stub.chrome.storage.session.get("agentRelayPendingClicks")).agentRelayPendingClicks
    expect(stored).toBeUndefined()

    // Reconnect: no stale toolbar.clicked may be emitted (which would re-lend the disconnected tab).
    socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    for (let i = 0; i < 100 && relay.state().status !== "connected"; i++) {
      relay.reconnect()
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
    await until(() => relay.state().status === "connected")
    await settle()
    expect(socket().received.some((m) => m.method === "toolbar.clicked")).toBe(false)
  } finally {
    if (globalThis.WebSocket === (OfflineSocket as unknown as typeof WebSocket)) {
      globalThis.WebSocket = FakeWebSocket
    }
  }
})

test("disconnectAll serializes page-status.clear with delayed handoff injection and blocks stale pageStatus.set", async () => {
  const realExecuteScript = (stub.chrome as unknown as { scripting?: { executeScript: unknown } }).scripting?.executeScript
  const realTabsSendMessage = (stub.chrome.tabs as unknown as { sendMessage?: unknown }).sendMessage

  const win = await stub.chrome.windows.create({ url: "https://handoff.example/", focused: true })
  const tabId = win.tabs[0]!.id
  expect((await command("debugger.attach", { tabId })).error).toBeUndefined()

  const delivered: Array<{ tabId: number; action: string }> = []
  let injected = false
  let releaseInject!: () => void
  const injectGate = new Promise<void>((resolve) => {
    releaseInject = resolve
  })

  ;(stub.chrome as unknown as { scripting: unknown }).scripting = {
    executeScript: async () => {
      await injectGate
      injected = true
      return []
    },
  }
  ;(stub.chrome.tabs as unknown as { sendMessage: unknown }).sendMessage = async (
    targetTabId: number,
    message: { action?: string },
  ) => {
    if (!injected) throw new Error("Could not establish connection. Receiving end does not exist.")
    delivered.push({ tabId: targetTabId, action: String(message.action) })
    return undefined
  }

  try {
    // Trigger a handoff pageStatus.set whose content-script injection is delayed.
    const statusId = nextCommand++
    socket().deliver({
      id: statusId,
      method: "pageStatus.set",
      params: {
        tabId,
        status: { state: "waiting", owner: "session", sessionId: "s1", message: "Sign in", handoffId: "h-delay" },
      },
    })
    await settle()

    // Drop the relay while injection is still in flight, then disconnect all tabs.
    socket().drop()
    const disconnecting = relay.disconnectAll()
    await settle()

    // Let content-script injection finish after disconnectAll started.
    releaseInject()
    expect(await disconnecting).toBe(1)
    await settle()

    expect(relay.activeCount()).toBe(0)
    // No stale page-status.set may land after disconnect; final message is page-status.clear.
    expect(delivered.filter((m) => m.tabId === tabId).map((m) => m.action)).toEqual(["page-status.clear"])

    // Reconnect and verify a stale pageStatus.set for the canceled tab is ignored until re-attached.
    socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    for (let i = 0; i < 100 && relay.state().status !== "connected"; i++) {
      relay.reconnect()
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
    await until(() => relay.state().status === "connected")
    delivered.length = 0

    expect(
      (
        await command("pageStatus.set", {
          tabId,
          status: { state: "waiting", owner: "session", sessionId: "s1", message: "Stale", handoffId: "h-stale" },
        })
      ).error,
    ).toBeUndefined()
    await settle()
    expect(delivered).toEqual([])

    // Re-attaching explicitly clears the cancel mark so pageStatus.set works again.
    expect((await command("debugger.attach", { tabId })).error).toBeUndefined()
    expect(
      (
        await command("pageStatus.set", {
          tabId,
          status: { state: "waiting", owner: "session", sessionId: "s1", message: "Fresh", handoffId: "h-fresh" },
        })
      ).error,
    ).toBeUndefined()
    expect(delivered.map((m) => m.action)).toEqual(["page-status.set"])

    expect(await relay.disconnectAll()).toBe(1)
  } finally {
    ;(stub.chrome as unknown as { scripting: unknown }).scripting = { executeScript: realExecuteScript }
    ;(stub.chrome.tabs as unknown as { sendMessage: unknown }).sendMessage = realTabsSendMessage
  }
})

test("disconnectAll clears detached handoffs and protected tabs without evicting or reattaching", async () => {
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const win = await stub.chrome.windows.create({ url: "https://passkey.example/", focused: true })
  const blocked = win.tabs[0]!.id
  const waiting = (await stub.chrome.tabs.create({ windowId: win.id, url: "https://login.example/" })).id
  const statusOnly = (await stub.chrome.tabs.create({ windowId: win.id, url: "https://status.example/" })).id
  for (const tabId of [blocked, waiting]) {
    expect((await command("debugger.attach", { tabId })).result).toEqual({})
  }
  const status = { state: "waiting", owner: "session", sessionId: "s1", message: "Sign in", handoffId: "h1" }
  for (const tabId of [waiting, statusOnly]) {
    expect((await command("pageStatus.set", { tabId, status })).error).toBeUndefined()
  }

  const api = stub.chrome.debugger
  const tabs = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: { action: string }) => Promise<void> }
  const { attach, detach } = api
  const { sendMessage } = tabs
  const messages: { tabId: number; action: string }[] = []
  let attempts = 0
  api.attach = async () => {
    attempts++
    throw new Error("Cannot access a chrome-extension:// URL of different extension")
  }
  api.detach = async () => {
    throw new Error("Debugger is not attached to the tab")
  }
  tabs.sendMessage = async (tabId, { action }) => {
    messages.push({ tabId, action })
  }
  try {
    for (const tabId of [blocked, waiting]) api.onDetach.emit({ tabId }, "target_closed")
    const reported = (tabId: number, flag: string) => socket().received.some(
      (m) => m.method === "debugger.detached" && m.params?.tabId === tabId && m.params?.[flag] === true,
    )
    await until(() => reported(blocked, "protectedUi") && reported(waiting, "waiting"))
    expect(DebuggerHub.attachedTabs()).toEqual([])
    expect(relay.activeCount()).toBe(2)
    expect(await relay.disconnectAll()).toBe(3)
    expect(relay.activeCount()).toBe(0)
    expect(await relay.disconnectAll()).toBe(0)
    for (const tabId of [blocked, waiting, statusOnly]) {
      expect(stub.state.tabs.has(tabId)).toBe(true)
      expect(socket().received.some((m) =>
        m.method === "debugger.detached" && m.params?.tabId === tabId && m.params?.reason === "canceled_by_user",
      )).toBe(true)
      await command("action.setBadge", { tabId, text: "WAIT" })
      expect(relay.badge(tabId)).toBeUndefined()
    }
    expect(String((await command("tabs.focus", { tabId: waiting })).error)).toContain("waiting on a handoff")
    expect(messages.sort((a, b) => a.tabId - b.tabId)).toEqual(
      [blocked, waiting, statusOnly].map((tabId) => ({ tabId, action: "page-status.clear" })),
    )
    expect(attempts).toBe(1)
  } finally {
    api.attach = attach
    api.detach = detach
    tabs.sendMessage = sendMessage
  }
})

test("disconnectAll releases the other tabs on failure and counts only the remaining tab on retry", async () => {
  const win = await stub.chrome.windows.create({ url: "https://retry.example/" })
  const failed = win.tabs[0]!.id
  const released = (await stub.chrome.tabs.create({ windowId: win.id, url: "https://release.example/" })).id
  for (const tabId of [failed, released]) expect((await command("debugger.attach", { tabId })).error).toBeUndefined()

  const { detach } = stub.chrome.debugger
  stub.chrome.debugger.detach = async (target?: { tabId?: number }) => {
    if (target?.tabId === failed) throw new Error("Detach refused")
    return realDetach(target ?? {})
  }
  try {
    await expect(relay.disconnectAll()).rejects.toThrow("Detach refused")
    expect(relay.isAttached(failed)).toBe(true)
    expect(relay.isAttached(released)).toBe(false)
    expect(socket().received.some((m) => m.method === "debugger.detached" && m.params?.tabId === released)).toBe(true)
  } finally {
    stub.chrome.debugger.detach = detach
  }
  expect(await relay.disconnectAll()).toBe(1)
  expect(relay.activeCount()).toBe(0)
})
