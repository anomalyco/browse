import { expect, test } from "bun:test"
import type { JsonObject } from "../../src/agent-relay/protocol"
import { installChrome, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// The relay attaches a debugger as soon as tabs.create answers; Vivaldi then never answers commands on a tab that was
// still loading, so an about:blank tab's answer waits for it to leave "loading". A tab created at a real URL (an older
// relay) must answer at once, before the page loads and bypasses the relay's allowlist. And Page.navigate to
// about:blank with a fragment crashes Chrome and Vivaldi, so the extension sends plain about:blank instead. A Chrome
// call that never settles (Dia) must not hold the answer past the relay's command timeout (30 s by default). Run by
// ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
/** This browser's token for the relay, as a code exchange left it. */
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19908
const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })

await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
const { createAgentRelay } = await import("../../src/background/agent-relay")
const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })

async function until(check: () => boolean) {
  for (let i = 0; i < 1_500 && !check(); i++) await Bun.sleep(10)
  expect(check()).toBe(true)
}
let nextCommand = 1
function command(method: string, params: Record<string, unknown>) {
  const id = nextCommand++
  socket().deliver({ id, method, params })
  return id
}
const replyFor = (id: number) => socket().received.find((message) => message.id === id)
async function answerFor(id: number) {
  await until(() => replyFor(id) !== undefined)
  const reply = replyFor(id)!
  expect(reply.error).toBeUndefined()
  return reply.result as Record<string, unknown>
}

await until(() => relay.state().status === "connected")
const user = await stub.chrome.windows.create({ url: "https://user.example/", focused: true })

const realCreate = stub.chrome.tabs.create
const realGet = stub.chrome.tabs.get
let status: "loading" | "complete" | undefined
let getsFail = false
let getsHang = false
let gets = 0
const webNavigation = (stub.chrome as unknown as { webNavigation: { onCompleted: StubEvent } }).webNavigation
stub.chrome.tabs.create = async (options) => Object.assign(await realCreate(options), { status })
stub.chrome.tabs.get = async (id) => {
  gets++
  if (getsHang) return new Promise<never>(() => {})
  if (getsFail) throw new Error(`No tab with id: ${id}.`)
  return Object.assign(await realGet(id), { status })
}

test("tabs.create waits while an about:blank tab is loading and answers once it is complete", async () => {
  status = "loading"
  gets = 0
  const id = command("tabs.create", { url: "about:blank", active: false })
  await Bun.sleep(500)
  expect(replyFor(id)).toBeUndefined()
  expect(gets).toBeGreaterThan(1)
  status = "complete"
  const result = await answerFor(id)
  expect(typeof result.tabId).toBe("number")
})

test("tabs.create answers on a load event that fires while its read is in flight, without reading again", async () => {
  // The read answers "loading" from before the load finished; the listener is already in place, so the event that
  // arrives during the read still ends the wait (a poll alone would keep reading until the 250 ms backstop).
  const tabsApi = stub.chrome.tabs as unknown as { onUpdated: StubEvent }
  for (const fire of [
    (tabId: number) => tabsApi.onUpdated.emit(tabId, { status: "complete" }, { id: tabId, status: "complete" }),
    (tabId: number) => webNavigation.onCompleted.emit({ tabId, frameId: 0, url: "about:blank" }),
  ]) {
    status = "loading"
    gets = 0
    let created: number | undefined
    const createLoading = stub.chrome.tabs.create
    stub.chrome.tabs.create = async (options) => {
      const tab = await createLoading(options)
      created = tab.id
      return tab
    }
    const getLoading = stub.chrome.tabs.get
    stub.chrome.tabs.get = async (id) => {
      const tab = await getLoading(id)
      fire(id)
      return tab
    }
    try {
      const started = performance.now()
      const result = await answerFor(command("tabs.create", { url: "about:blank", active: false }))
      expect(result.tabId).toBe(created)
      expect(gets).toBe(1)
      expect(performance.now() - started).toBeLessThan(200)
    } finally {
      stub.chrome.tabs.create = createLoading
      stub.chrome.tabs.get = getLoading
    }
  }
})

test("tabs.create waits past a subframe's load and answers on the main frame's", async () => {
  status = "loading"
  gets = 0
  const id = command("tabs.create", { url: "about:blank", active: false })
  await until(() => gets > 0)
  const tabId = [...stub.state.tabs.keys()].at(-1)!
  webNavigation.onCompleted.emit({ tabId, frameId: 7, url: "about:blank" })
  webNavigation.onCompleted.emit({ tabId: tabId + 1, frameId: 0, url: "about:blank" })
  await Bun.sleep(100)
  expect(replyFor(id)).toBeUndefined()
  const started = performance.now()
  webNavigation.onCompleted.emit({ tabId, frameId: 0, url: "about:blank" })
  const result = await answerFor(id)
  expect(result.tabId).toBe(tabId)
  expect(performance.now() - started).toBeLessThan(200)
  expect(webNavigation.onCompleted.listeners).toHaveLength(0)
})

test("tabs.create with a real URL answers without waiting", async () => {
  status = "loading"
  gets = 0
  const started = Date.now()
  const result = await answerFor(command("tabs.create", { url: "https://example.com/", active: false }))
  expect(Date.now() - started).toBeLessThan(1_000)
  expect(gets).toBe(0)
  expect(typeof result.tabId).toBe("number")
})

test("tabs.create gives up after 10s with the tab still loading, logs it, and answers anyway", async () => {
  status = "loading"
  gets = 0
  const realNow = performance.now.bind(performance)
  let offset = 0
  performance.now = () => realNow() + offset
  try {
    const id = command("tabs.create", { url: "about:blank", active: false })
    await until(() => gets > 0)
    offset = 10_001
    const result = await answerFor(id)
    expect(typeof result.tabId).toBe("number")
    expect(await relay.diagnostics()).toContain("tabs.create.loadingTimeout")
  } finally {
    performance.now = realNow
  }
})

test("tabs.create stops waiting when the tab is gone", async () => {
  status = "loading"
  getsFail = true
  gets = 0
  const started = Date.now()
  const id = command("tabs.create", { url: "about:blank", active: false })
  const result = await answerFor(id)
  expect(Date.now() - started).toBeLessThan(1_000)
  expect(gets).toBeGreaterThan(0)
  expect(typeof result.tabId).toBe("number")
  getsFail = false
})

test("tabs.create answers within its budget when tabs.get never settles", async () => {
  status = "loading"
  getsHang = true
  gets = 0
  const realNow = performance.now.bind(performance)
  let offset = 0
  const started = realNow()
  performance.now = () => realNow() + offset
  try {
    const id = command("tabs.create", { url: "about:blank", active: false })
    await until(() => gets > 0)
    // The first get gets a short slice, then the loop's deadline check gives up.
    offset = 10_001
    const result = await answerFor(id)
    expect(typeof result.tabId).toBe("number")
    expect(realNow() - started).toBeLessThan(1_000)
    const diagnostics = await relay.diagnostics()
    expect(diagnostics).toContain("tabs.create.start")
    expect(diagnostics).toContain("tabs.create.loadingTimeout")
  } finally {
    getsHang = false
    performance.now = realNow
  }
})

test("tabs.create answers without waiting for tabs.update", async () => {
  status = "complete"
  gets = 0
  const realUpdate = stub.chrome.tabs.update
  let updates = 0
  stub.chrome.tabs.update = () => {
    updates++
    return new Promise<never>(() => {})
  }
  const started = Date.now()
  try {
    const result = await answerFor(command("tabs.create", { url: "about:blank", active: false }))
    expect(Date.now() - started).toBeLessThan(1_000)
    expect(updates).toBe(1)
    expect(typeof result.tabId).toBe("number")
  } finally {
    stub.chrome.tabs.update = realUpdate
  }
})

test("tabs.create answers within its budget when WAL writes never settle", async () => {
  // Once the tab opens, a WAL save that never lands is one session.bind/finish waits on. Moving the clock right up
  // to the deadline leaves ~100 ms (still inside the create fence), so this
  // doesn't wait 12 real seconds.
  const realNow = performance.now.bind(performance)
  let offset = 0
  const createWithStatus = stub.chrome.tabs.create
  const realSet = stub.chrome.storage.local.set
  const realRemove = stub.chrome.storage.local.remove
  const release: (() => void)[] = []
  const hang = () => new Promise<void>((resolve) => release.push(resolve))
  let walHangs = false
  performance.now = () => realNow() + offset
  stub.chrome.tabs.create = async (options) => {
    walHangs = true
    offset = 11_900
    return createWithStatus(options)
  }
  stub.chrome.storage.local.set = (items) => (walHangs && "tabCleanupCreating" in items ? hang() : realSet(items))
  stub.chrome.storage.local.remove = (keys) => (walHangs && (Array.isArray(keys) ? keys : [keys]).includes("tabCleanupCreating") ? hang() : realRemove(keys))
  const started = realNow()
  try {
    const result = await answerFor(command("tabs.create", { url: "https://example.com/", active: false }))
    expect(realNow() - started).toBeLessThan(1_000)
    expect(typeof result.tabId).toBe("number")
    const diagnostics = await relay.diagnostics()
    expect(diagnostics).toContain("tabs.create.start blank=false active=false")
    expect(diagnostics).not.toContain("https://example.com/")
  } finally {
    performance.now = realNow
    stub.chrome.tabs.create = createWithStatus
    stub.chrome.storage.local.set = realSet
    stub.chrome.storage.local.remove = realRemove
    for (const done of release) done()
  }
})

test("tabs.create replies with timeout within its budget when tracking writes and abort cleanup hang", async () => {
  // Hang all storage writes (including tabCleanup tracking persistence and WAL cleanup) plus tabs.remove once the tab
  // opens near the deadline: beforeSend must not grant an extra 1,500 ms past CREATE_BUDGET_MS, and the error reply
  // must not wait on abort cleanup.
  const realNow = performance.now.bind(performance)
  const createWithStatus = stub.chrome.tabs.create
  const realSet = stub.chrome.storage.local.set
  const realRemove = stub.chrome.storage.local.remove
  const realTabRemove = stub.chrome.tabs.remove
  for (const [label, jumpTo] of [["near-deadline", 11_950], ["exhausted", 12_001]] as const) {
    let offset = 0
    let savesHang = false
    let createdId: number | undefined
    const release: (() => void)[] = []
    const hang = () => new Promise<void>((resolve) => release.push(resolve))
    performance.now = () => realNow() + offset
    stub.chrome.tabs.create = async (options) => {
      const tab = await createWithStatus(options)
      createdId = tab.id
      savesHang = true
      offset = jumpTo
      return tab
    }
    stub.chrome.storage.local.set = (items) => (savesHang ? hang() : realSet(items))
    stub.chrome.storage.local.remove = (keys) => (savesHang ? hang() : realRemove(keys))
    stub.chrome.tabs.remove = (ids) => (savesHang ? hang() : realTabRemove(ids))
    const started = realNow()
    try {
      const id = command("tabs.create", { url: "https://example.com/", active: false })
      await until(() => replyFor(id) !== undefined)
      const elapsed = realNow() - started
      expect(elapsed, label).toBeLessThan(500)
      expect(replyFor(id), label).toMatchObject({ id, err: { code: "timeout", ms: 12_000 } })
    } finally {
      performance.now = realNow
      stub.chrome.tabs.create = createWithStatus
      stub.chrome.storage.local.set = realSet
      stub.chrome.storage.local.remove = realRemove
      stub.chrome.tabs.remove = realTabRemove
      for (const done of release) done()
      if (createdId !== undefined && stub.state.tabs.has(createdId)) await realTabRemove(createdId)
      await Bun.sleep(20)
    }
  }
})

test("Page.navigate to about:blank with a fragment is sent as about:blank; other urls are untouched", async () => {
  const sent: { method: string; params: unknown }[] = []
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown> }
  }).debugger
  const realSend = debuggerApi.sendCommand
  debuggerApi.sendCommand = async (_debuggee, method, params) => {
    sent.push({ method, params })
    return {}
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const debuggerOps = createRelayDebugger({
    log: createAgentRelayLog(),
    relayTabs: new Set<number>(),
    pageStatuses: new Map(),
    notify: () => {},
    forget: () => {},
    send: () => true,
  })
  const navigate = (params: JsonObject) => debuggerOps.sendCommand({ tabId: user.tabs[0]!.id, method: "Page.navigate", params })
  try {
    const cases: Array<[string, string]> = [
      ["about:blank#section", "about:blank"],
      ["about:blank#", "about:blank"],
      ["ABOUT:blank#x", "about:blank"],
      [" about:blank#x", "about:blank"],
      ["about:BLANK#x", "about:blank"],
      ["https://a/#x", "https://a/#x"],
      ["about:blank", "about:blank"],
      ["about:blank?x#y", "about:blank?x#y"],
    ]
    for (const [input, expected] of cases) {
      const params: JsonObject = { url: input }
      expect(await navigate(params)).toEqual({})
      expect(sent.at(-1)).toEqual({ method: "Page.navigate", params: { url: expected } })
      expect(params).toEqual({ url: input })
    }

    // When a foreign frame blocks CDP, the chrome.tabs.update fallback gets the same rewritten URL.
    const updates: unknown[] = []
    const realUpdate = stub.chrome.tabs.update
    stub.chrome.tabs.update = async (id, change) => {
      updates.push(change)
      return realUpdate(id, change)
    }
    debuggerApi.sendCommand = async () => {
      throw new Error("Cannot access a chrome-extension:// URL of different extension")
    }
    try {
      await navigate({ url: "about:blank#fallback" })
      expect(updates.at(-1)).toEqual({ url: "about:blank" })
    } finally {
      stub.chrome.tabs.update = realUpdate
    }
  } finally {
    debuggerApi.sendCommand = realSend
  }
})

test("Page.navigate that detaches the debugger reports where the tab is, or the detach when the tab is gone", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown> }
  }).debugger
  const realSend = debuggerApi.sendCommand
  let navigates = 0
  debuggerApi.sendCommand = async (_debuggee, method) => {
    if (method !== "Page.navigate") return {}
    navigates++
    throw new Error("Detached while handling command.")
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { NAVIGATE_DETACHED } = await import("../../src/background/agent-relay/wire")
  const debuggerOps = createRelayDebugger({
    log: createAgentRelayLog(),
    relayTabs: new Set<number>(),
    pageStatuses: new Map(),
    notify: () => {},
    forget: () => {},
    send: () => true,
  })
  const tab = await stub.chrome.tabs.create({ url: "https://blocked.example/page" })
  try {
    const kept = await debuggerOps.sendCommand({ tabId: tab.id!, method: "Page.navigate", params: { url: "https://blocked.example/page" } }).catch((error: Error) => error)
    expect((kept as Error).message).toBe(`${NAVIGATE_DETACHED}https://blocked.example/page`)
    expect(navigates).toBe(1)

    await stub.chrome.tabs.remove(tab.id!)
    const gone = await debuggerOps.sendCommand({ tabId: tab.id!, method: "Page.navigate", params: { url: "https://blocked.example/page" } }).catch((error: Error) => error)
    expect((gone as Error).message).toBe("Detached while handling command.")
  } finally {
    debuggerApi.sendCommand = realSend
  }
})

test("reattach leaves focus emulation to the relay", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown> }
  }).debugger
  const sent: string[] = []
  const realSend = debuggerApi.sendCommand
  debuggerApi.sendCommand = async (_debuggee, method) => {
    sent.push(method)
    return {}
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const relayTabs = new Set<number>()
  const debuggerOps = createRelayDebugger({
    log: createAgentRelayLog(),
    relayTabs,
    pageStatuses: new Map(),
    notify: () => {},
    forget: () => {},
    send: () => true,
  })
  const tab = await stub.chrome.tabs.create({ url: "https://example.com/focus" })
  try {
    expect(await debuggerOps.reattach(tab.id!)).toBe(true)
    // Force-enabling focus emulation here would make a background tab report the active tab's focus; the relay
    // sets it when it knows the user is looking.
    expect(sent).toEqual([])
    expect(relayTabs.has(tab.id!)).toBe(true)
  } finally {
    debuggerApi.sendCommand = realSend
    await DebuggerHub.detach(tab.id!)
  }
})

test("a foreign-frame failure on sendCommand rejects immediately without evicting (#586)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown> }
  }).debugger
  const realSend = debuggerApi.sendCommand
  let calls = 0
  debuggerApi.sendCommand = async () => {
    calls++
    throw new Error("Cannot access a chrome-extension:// URL of different extension")
  }
  const messages: unknown[] = []
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const realTabsSend = tabsApi.sendMessage
  tabsApi.sendMessage = async (_id: number, message: unknown) => {
    messages.push(message)
    return { removed: 2 }
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const log = createAgentRelayLog()
  const debuggerOps = createRelayDebugger({
    log,
    relayTabs: new Set<number>(),
    pageStatuses: new Map(),
    notify: () => {},
    forget: () => {},
    send: () => true,
  })
  const tab = await stub.chrome.tabs.create({ url: "https://example.com/foreign" })
  try {
    await expect(
      debuggerOps.sendCommand({ tabId: tab.id!, method: "Runtime.evaluate", params: { expression: "1" } }),
    ).rejects.toThrow("Cannot access a chrome-extension:// URL of different extension")
    expect(messages).toEqual([])
    expect(calls).toBe(1)
    const entries = await log.entries()
    expect(entries.filter((entry) => entry.event === "evict")).toEqual([])
  } finally {
    debuggerApi.sendCommand = realSend
    tabsApi.sendMessage = realTabsSend
    await DebuggerHub.detach(tab.id!)
  }
})

test("eviction injects the page script into a tab without it, and never waits on a wedged page", async () => {
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const scripting = (stub.chrome as unknown as { scripting: { executeScript: (injection: unknown) => Promise<unknown> } }).scripting
  const realTabsSend = tabsApi.sendMessage
  const realExecute = scripting.executeScript
  let injected = 0
  let hang = false
  tabsApi.sendMessage = async () => {
    if (hang) return new Promise<never>(() => {})
    if (!injected) throw new Error("Could not establish connection. Receiving end does not exist.")
    return { removed: 1 }
  }
  scripting.executeScript = async () => {
    injected++
    return []
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const log = createAgentRelayLog()
  const debuggerOps = createRelayDebugger({ log, relayTabs: new Set<number>(), pageStatuses: new Map(), notify: () => {}, forget: () => {}, send: () => true })
  const tab = await stub.chrome.tabs.create({ url: "https://example.com/uninjected" })
  try {
    await debuggerOps.evictForeignFrames(tab.id!)
    expect(injected).toBe(1)
    expect((await log.entries()).filter((entry) => entry.event === "evict").map((entry) => entry.removed)).toEqual([1])

    hang = true
    const started = performance.now()
    await debuggerOps.evictForeignFrames(tab.id!)
    expect(performance.now() - started).toBeLessThan(2_500)
  } finally {
    tabsApi.sendMessage = realTabsSend
    scripting.executeScript = realExecute
  }
})

test("eviction reaches every frame of the tab, so a popup inside a cross-site frame goes too (#686)", async () => {
  const tabsApi = stub.chrome.tabs as unknown as {
    sendMessage: (id: number, message: unknown, options?: { frameId?: number }) => Promise<unknown>
  }
  const nav = (stub.chrome as unknown as { webNavigation: { getAllFrames: (details: unknown) => Promise<unknown> } }).webNavigation
  const scripting = (stub.chrome as unknown as { scripting: { executeScript: (injection: unknown) => Promise<unknown> } }).scripting
  const realTabsSend = tabsApi.sendMessage
  const realFrames = nav.getAllFrames
  const realExecute = scripting.executeScript
  const injectedFrames: number[] = []
  const asked: number[] = []
  nav.getAllFrames = async () => [
    { frameId: 0, url: "http://localhost/" },
    { frameId: 7, url: "http://127.0.0.1/form" },
    { frameId: 9, url: "chrome-extension://other/menu.html" },
  ]
  tabsApi.sendMessage = async (_id, _message, options) => {
    const frameId = options?.frameId ?? -1
    // The cross-site frame doesn't have the script until eviction injects it there.
    if (frameId === 7 && !injectedFrames.includes(7)) throw new Error("Could not establish connection. Receiving end does not exist.")
    asked.push(frameId)
    return { removed: frameId === 7 ? 1 : 0 }
  }
  scripting.executeScript = async (injection) => {
    injectedFrames.push(...((injection as { target: { frameIds?: number[] } }).target.frameIds ?? []))
    return []
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const log = createAgentRelayLog()
  const debuggerOps = createRelayDebugger({ log, relayTabs: new Set<number>(), pageStatuses: new Map(), notify: () => {}, forget: () => {}, send: () => true })
  const tab = await stub.chrome.tabs.create({ url: "http://localhost/" })
  try {
    expect(await debuggerOps.evictForeignFrames(tab.id!)).toBe(1)
    expect(injectedFrames).toEqual([7])
    // Another extension's own frame is never messaged; the page around it removes it.
    expect(asked.sort()).toEqual([0, 7])
  } finally {
    tabsApi.sendMessage = realTabsSend
    nav.getAllFrames = realFrames
    scripting.executeScript = realExecute
  }
})

test("a command the debugger detaches under reattaches transiently without evicting, preserves foreign UI on ATTACH_REFUSED, and only replays read-only commands (#586)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: {
      attach: (debuggee: unknown, version: string) => Promise<void>
      sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown>
    }
  }).debugger
  const realAttach = debuggerApi.attach
  const realSend = debuggerApi.sendCommand
  let calls = 0
  let attaches = 0
  /** What the page did: a submit Chrome ran before the detach lost its answer. */
  let submitted = 0
  let refuseMessage: string | undefined
  debuggerApi.attach = async (debuggee, version) => {
    attaches++
    if (refuseMessage) throw new Error(refuseMessage)
    return realAttach(debuggee, version)
  }
  debuggerApi.sendCommand = async (_debuggee, method) => {
    if (method === "Target.getTargetInfo") return {}
    if (method === "Runtime.callFunctionOn") submitted++
    if (++calls === 1 || refuseMessage) throw new Error("Detached while handling command.")
    return { result: { value: "filled" } }
  }
  const messages: unknown[] = []
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const realTabsSend = tabsApi.sendMessage
  tabsApi.sendMessage = async (_id: number, message: unknown) => {
    messages.push(message)
    return { removed: 1 }
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const { wireErrorOf } = await import("../../src/shared/wire")
  const tab = await stub.chrome.tabs.create({ url: "https://shop.example/checkout" })
  const tabId = tab.id!
  const relayTabs = new Set<number>([tabId])
  const forgotten: number[] = []
  const sent: JsonObject[] = []
  const debuggerOps = createRelayDebugger({
    log: createAgentRelayLog(),
    relayTabs,
    pageStatuses: new Map(),
    notify: () => {},
    forget: (id) => {
      relayTabs.delete(id)
      forgotten.push(id)
    },
    send: (msg) => {
      sent.push(msg)
      return true
    },
  })
  const fill = () => debuggerOps.sendCommand({ tabId, method: "Runtime.callFunctionOn", params: { functionDeclaration: "f" } })
  try {
    // Transient detach where attach succeeds immediately: no eviction, and non-replayable command reports cut-off.
    const before = attaches
    const recoveredErr = await fill().catch((err: unknown) => err)
    expect(recoveredErr).toBeInstanceOf(Error)
    expect((recoveredErr as Error).message).toContain("Runtime.callFunctionOn was cut off when another extension's UI took the debugger")
    expect(wireErrorOf(recoveredErr)).toEqual({ code: "detached", interrupted: true, reattached: true })
    expect(submitted).toBe(1)
    expect(calls).toBe(1)
    expect(messages).toEqual([])
    expect(attaches).toBe(before + 1)

    // Transient detach on a replayable read-only command replays once without evicting.
    calls = 0
    await DebuggerHub.detach(tabId)
    expect(await debuggerOps.sendCommand({ tabId, method: "Page.getFrameTree", params: {} })).toEqual({ result: { value: "filled" } })
    expect(calls).toBe(2)
    expect(messages).toEqual([])

    // onDetach recover() on ATTACH_REFUSED (passkey / password manager) NEVER evicts and NEVER forgets the tab.
    await DebuggerHub.detach(tabId)
    refuseMessage = "Cannot access a chrome-extension:// URL of different extension"
    await debuggerOps.recover(tabId, "target_closed")
    expect(messages).toEqual([])
    expect(forgotten).toEqual([])
    expect(relayTabs.has(tabId)).toBe(true)
    expect(sent.at(-1)).toEqual({
      method: "debugger.detached",
      params: { tabId, reason: "target_closed", blocked: true, protectedUi: true },
    })

    // Non-extension ATTACH_REFUSED ("Cannot attach to this target") sets blocked: true without protectedUi.
    refuseMessage = "Cannot attach to this target."
    await debuggerOps.recover(tabId, "target_closed")
    expect(messages).toEqual([])
    expect(forgotten).toEqual([])
    expect(relayTabs.has(tabId)).toBe(true)
    expect(sent.at(-1)).toEqual({
      method: "debugger.detached",
      params: { tabId, reason: "target_closed", blocked: true },
    })

    // A child session's detach is the relay's to handle: no recovery.
    calls = 0
    refuseMessage = undefined
    await expect(debuggerOps.sendCommand({ tabId, sessionId: "child", method: "Runtime.evaluate", params: {} })).rejects.toThrow("Detached while handling command.")
    expect(calls).toBe(1)

    // sendCommand hitting DETACHED_COMMAND when Chrome refuses attach keeps the mid-flight detach text alongside
    // the refusal so the relay does not mistake an interrupted command for one refused before execution.
    await DebuggerHub.detach(tabId)
    refuseMessage = "Cannot access a chrome-extension:// URL of different extension"
    calls = 0
    const interruptedErr = await fill().catch((err: unknown) => err)
    expect((interruptedErr as Error).message).toContain("Detached while handling command.")
    expect((interruptedErr as Error).message).toContain("Cannot access a chrome-extension:// URL of different extension")
    expect(wireErrorOf(interruptedErr)).toEqual({ code: "protected_ui", interrupted: true })
    expect(messages).toEqual([])

    // Refused reattach with unattachable after a mid-flight detach also preserves interrupted: true.
    refuseMessage = "Cannot attach to this target."
    calls = 0
    const unattachableErr = await fill().catch((err: unknown) => err)
    expect(wireErrorOf(unattachableErr)).toEqual({ code: "unattachable", interrupted: true })
    refuseMessage = "Cannot access a chrome-extension:// URL of different extension"

    // Page.navigate starting on an unblocked tab and detaching because a foreign extension UI opened includes the
    // chrome-extension refusal so the relay preserves the live tab with protected-UI guidance instead of closing it.
    refuseMessage = undefined
    expect(await debuggerOps.reattach(tabId)).toBe(true)
    await DebuggerHub.detach(tabId)
    refuseMessage = "Cannot access a chrome-extension:// URL of different extension"
    const navBlocked = await debuggerOps
      .sendCommand({ tabId, method: "Page.navigate", params: { url: "https://shop.example/checkout" } })
      .catch((err: Error) => err.message)
    expect(navBlocked).toContain("Navigation detached the debugger; the tab is at https://shop.example/checkout\n")
    expect(navBlocked).toContain("Cannot access a chrome-extension:// URL of different extension")

    // Prefixed rejections and child-frame Page.navigate (frameId without sessionId) must never call chrome.tabs.update.
    const tabsUpdate = stub.chrome.tabs as unknown as { update: (id: number, props: unknown) => Promise<unknown> }
    const realUpdate = tabsUpdate.update
    let updates = 0
    tabsUpdate.update = async () => {
      updates++
      return {}
    }
    try {
      debuggerApi.sendCommand = async () => {
        throw new Error("Prefix: Debugger is not attached to the tab with id: 1.")
      }
      await expect(
        debuggerOps.sendCommand({ tabId, method: "Page.navigate", params: { url: "https://shop.example/other" } }),
      ).rejects.toThrow("Prefix: Debugger is not attached")
      debuggerApi.sendCommand = async () => {
        throw new Error("Debugger is not attached to the tab with id: 1.")
      }
      await expect(
        debuggerOps.sendCommand({ tabId, method: "Page.navigate", params: { url: "https://shop.example/frame", frameId: "child" } }),
      ).rejects.toThrow("Debugger is not attached")
      expect(updates).toBe(0)
    } finally {
      tabsUpdate.update = realUpdate
    }
  } finally {
    debuggerApi.attach = realAttach
    debuggerApi.sendCommand = realSend
    tabsApi.sendMessage = realTabsSend
    await DebuggerHub.detach(tabId)
  }
})

test("debugger.attach evicts foreign frames only when params.evict === true and tab is not waiting (#586)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { attach: (debuggee: unknown, version: string) => Promise<void> }
  }).debugger
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const realAttach = debuggerApi.attach
  const realTabsSend = tabsApi.sendMessage
  const order: string[] = []
  let removed = 1
  debuggerApi.attach = async (debuggee, version) => {
    order.push("attach")
    return realAttach(debuggee, version)
  }
  tabsApi.sendMessage = async (_id: number, message: unknown) => {
    if ((message as { action?: string })?.action === "evict-extension-frames") {
      order.push("evict")
      return { removed }
    }
    return undefined
  }
  const tab = await stub.chrome.tabs.create({ url: "https://example.com/evict-explicit" })
  const tabId = tab.id!
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  try {
    // Plain debugger.attach never evicts.
    expect(await answerFor(command("debugger.attach", { tabId }))).toEqual({})
    expect(order).toEqual(["attach"])

    // Explicit debugger.attach { evict: true } evicts BEFORE attaching, and says how many frames it removed (#649).
    order.length = 0
    await DebuggerHub.detach(tabId)
    expect(await answerFor(command("debugger.attach", { tabId, evict: true }))).toEqual({ evicted: 1 })
    expect(order).toEqual(["evict", "attach"])

    // A popup that already closed itself leaves nothing to remove: the attach still succeeds, with evicted: 0.
    order.length = 0
    removed = 0
    await DebuggerHub.detach(tabId)
    expect(await answerFor(command("debugger.attach", { tabId, evict: true }))).toEqual({ evicted: 0 })
    expect(order).toEqual(["evict", "attach"])
    removed = 1

    // Even with evict: true, a tab in "waiting" (active handoff) is never evicted.
    order.length = 0
    await answerFor(
      command("pageStatus.set", {
        tabId,
        status: { state: "waiting", owner: "session", message: "Complete passkey", handoffId: "h-evict" },
      }),
    )
    await DebuggerHub.detach(tabId)
    expect(await answerFor(command("debugger.attach", { tabId, evict: true }))).toEqual({ evicted: 0 })
    expect(order).toEqual(["attach"])
    await answerFor(command("pageStatus.clear", { tabId }))
  } finally {
    debuggerApi.attach = realAttach
    tabsApi.sendMessage = realTabsSend
    await DebuggerHub.detach(tabId)
  }
})

test("a detach fails the commands Chrome dropped at once, and a detach the user asked for isn't undone", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: { sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown> }
  }).debugger
  const realSend = debuggerApi.sendCommand
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const realTabsSend = tabsApi.sendMessage
  const messages: unknown[] = []
  tabsApi.sendMessage = async (_id: number, message: unknown) => {
    messages.push(message)
    return { removed: 0 }
  }
  // Chrome never calls back: the command's answer is lost with the detach.
  debuggerApi.sendCommand = () => new Promise<never>(() => {})
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const debuggerOps = createRelayDebugger({ log: createAgentRelayLog(), relayTabs: new Set<number>(), pageStatuses: new Map(), notify: () => {}, forget: () => {}, send: () => true })
  const tab = await stub.chrome.tabs.create({ url: "https://shop.example/cancel" })
  try {
    const child = debuggerOps.sendCommand({ tabId: tab.id!, sessionId: "child", method: "Runtime.evaluate", params: {} }).catch((error: Error) => error)
    const top = debuggerOps.sendCommand({ tabId: tab.id!, method: "Runtime.evaluate", params: {} }).catch((error: Error) => error)
    const started = performance.now()
    debuggerOps.onDetached(tab.id!, "child", "target_closed")
    expect(((await child) as Error).message).toBe("Detached while handling command.")
    debuggerOps.onDetached(tab.id!, undefined, "canceled_by_user")
    expect(((await top) as Error).message).toBe("Detached while handling command.")
    expect(performance.now() - started).toBeLessThan(1_000)
    expect(messages).toEqual([])
  } finally {
    debuggerApi.sendCommand = realSend
    tabsApi.sendMessage = realTabsSend
  }
})

test("recover and sendCommand leave password-manager UI alone while the tab is waiting on a handoff (#485)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: {
      attach: (debuggee: unknown, version: string) => Promise<void>
      sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown>
    }
  }).debugger
  const realAttach = debuggerApi.attach
  const realSend = debuggerApi.sendCommand
  let attaches = 0
  debuggerApi.attach = async (debuggee, version) => {
    attaches++
    return realAttach(debuggee, version)
  }
  debuggerApi.sendCommand = async () => {
    throw new Error("Cannot access a chrome-extension:// URL of different extension")
  }
  const messages: unknown[] = []
  const tabsApi = stub.chrome.tabs as unknown as { sendMessage: (id: number, message: unknown) => Promise<unknown> }
  const realTabsSend = tabsApi.sendMessage
  tabsApi.sendMessage = async (_id: number, message: unknown) => {
    messages.push(message)
    return { removed: 1 }
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const log = createAgentRelayLog()
  const tab = await stub.chrome.tabs.create({ url: "https://login.example/passkey" })
  const tabId = tab.id!
  const relayTabs = new Set<number>([tabId])
  const pageStatuses = new Map([[tabId, { state: "waiting" as const, owner: "session" as const, message: "Sign in with passkey", handoffId: "h1" }]])
  const forgotten: number[] = []
  const sent: JsonObject[] = []
  const debuggerOps = createRelayDebugger({
    log,
    relayTabs,
    pageStatuses,
    notify: () => {},
    forget: (id) => { forgotten.push(id) },
    send: (msg) => { sent.push(msg); return true },
  })
  try {
    // Chrome detaches with target_closed when 1Password opens its passkey prompt: must not evict, reattach, or forget.
    await debuggerOps.recover(tabId, "target_closed")
    expect(messages).toEqual([])
    expect(attaches).toBe(0)
    expect(forgotten).toEqual([])
    expect(relayTabs.has(tabId)).toBe(true)
    expect(pageStatuses.get(tabId)?.state).toBe("waiting")
    expect(sent).toEqual([{ method: "debugger.detached", params: { tabId, reason: "target_closed", waiting: true } }])

    // Any stray CDP command hitting FOREIGN_FRAME during waiting must also not evict the prompt.
    await expect(debuggerOps.sendCommand({ tabId, method: "Runtime.evaluate", params: { expression: "1" } })).rejects.toThrow("chrome-extension://")
    expect(messages).toEqual([])
    expect(attaches).toBe(0)

    // If the user actually closed the tab while waiting, recover still forgets it cleanly.
    await stub.chrome.tabs.remove(tabId)
    await debuggerOps.recover(tabId, "target_closed")
    expect(forgotten).toEqual([tabId])
    expect(sent.at(-1)).toEqual({ method: "debugger.detached", params: { tabId, reason: "target_closed" } })
  } finally {
    debuggerApi.attach = realAttach
    debuggerApi.sendCommand = realSend
    tabsApi.sendMessage = realTabsSend
  }
})

test("tabs.focus activates tab and focuses window only while waiting on a handoff", async () => {
  const { createRelayCommands } = await import("../../src/background/agent-relay/commands")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const tab = await stub.chrome.tabs.create({ url: "https://login.example/passkey", active: false })
  const tabId = tab.id!
  const pageStatuses = new Map<number, { state: "attached" | "running" | "waiting"; owner: "session" | "user"; message?: string; handoffId?: string }>()
  const replies: Record<string, unknown>[] = []
  const socket = {
    readyState: WebSocket.OPEN,
    send: (data: string) => {
      replies.push(JSON.parse(data) as Record<string, unknown>)
    },
  } as unknown as WebSocket
  const ctx = {
    socket,
    log: createAgentRelayLog(),
    relayTabs: new Set<number>([tabId]),
    attachingTabs: new Map<number, number>(),
    badges: new Map(),
    pageStatuses,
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

  // Not waiting -> refused without touching focus.
  const activationsBefore = stub.state.activations.length
  await commands.handle(socket, JSON.stringify({ id: 1, method: "tabs.focus", params: { tabId } }))
  expect(String(replies[0]?.error ?? "")).toContain("waiting on a handoff")
  expect(stub.state.activations.length).toBe(activationsBefore)

  // Waiting -> activates tab and focuses its window.
  pageStatuses.set(tabId, { state: "waiting", owner: "session", message: "Approve passkey", handoffId: "h1" })
  await commands.handle(socket, JSON.stringify({ id: 2, method: "tabs.focus", params: { tabId } }))
  expect(replies[1]).toEqual({ id: 2, result: {} })
  expect((await stub.chrome.tabs.get(tabId)).active).toBe(true)
  expect(stub.state.activations.slice(activationsBefore)).toEqual([{ tabId }, { windowId: tab.windowId }])
})

test("top-level Page.navigate on an already-blocked tab goes straight to chrome.tabs.update (#670)", async () => {
  const debuggerApi = (stub.chrome as unknown as {
    debugger: {
      attach: (debuggee: unknown, version: string) => Promise<void>
      sendCommand: (debuggee: unknown, method: string, params?: unknown) => Promise<unknown>
    }
  }).debugger
  const realAttach = debuggerApi.attach
  const realSend = debuggerApi.sendCommand
  const realUpdate = stub.chrome.tabs.update
  let sendCalls = 0
  const updates: Array<{ id: number; url?: string }> = []
  debuggerApi.attach = async () => {
    throw new Error("Cannot access a chrome-extension:// URL of different extension")
  }
  debuggerApi.sendCommand = async () => {
    sendCalls++
    throw new Error("Cannot access a chrome-extension:// URL of different extension")
  }
  stub.chrome.tabs.update = async (id, change) => {
    updates.push({ id, url: change.url })
    return realUpdate(id, change)
  }
  const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { DebuggerHub } = await import("../../src/background/debugger-hub")
  const tab = await stub.chrome.tabs.create({ url: "https://blocked.example/login" })
  const tabId = tab.id!
  const pageStatuses = new Map<number, { state: "attached" | "running" | "waiting"; owner: "session" | "user"; message?: string; handoffId?: string }>()
  const debuggerOps = createRelayDebugger({ log: createAgentRelayLog(), relayTabs: new Set<number>([tabId]), pageStatuses, notify: () => {}, forget: () => {}, send: () => true })
  try {
    await debuggerOps.recover(tabId, "target_closed")

    // While waiting on a handoff, never bypass to chrome.tabs.update.
    pageStatuses.set(tabId, { state: "waiting", owner: "session", message: "Sign in", handoffId: "h1" })
    await expect(
      debuggerOps.sendCommand({ tabId, method: "Page.navigate", params: { url: "https://safe.example/1" } }),
    ).rejects.toThrow("chrome-extension://")
    expect(updates).toEqual([])
    expect(sendCalls).toBe(1)

    // Child-frame (frameId or sessionId) navigations never bypass to chrome.tabs.update.
    pageStatuses.delete(tabId)
    await expect(
      debuggerOps.sendCommand({ tabId, method: "Page.navigate", params: { url: "https://safe.example/f", frameId: "child" } }),
    ).rejects.toThrow("chrome-extension://")
    await expect(
      debuggerOps.sendCommand({ tabId, sessionId: "s1", method: "Page.navigate", params: { url: "https://safe.example/s" } }),
    ).rejects.toThrow("chrome-extension://")
    expect(updates).toEqual([])
    expect(sendCalls).toBe(3)

    // Top-level Page.navigate goes straight to chrome.tabs.update without calling chrome.debugger.sendCommand.
    const res = await debuggerOps.sendCommand({ tabId, method: "Page.navigate", params: { url: "https://safe.example/ok" } })
    expect(res).toEqual({ frameId: String(tabId) })
    expect(sendCalls).toBe(3)
    expect(updates).toEqual([{ id: tabId, url: "https://safe.example/ok" }])
    expect(DebuggerHub.attachedTabs()).not.toContain(tabId)
  } finally {
    debuggerApi.attach = realAttach
    debuggerApi.sendCommand = realSend
    stub.chrome.tabs.update = realUpdate
  }
})
