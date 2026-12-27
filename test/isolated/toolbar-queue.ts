import { beforeEach, describe, expect, test } from "bun:test"
import { extensionCapabilityToolbarIntent, extensionProtocolVersion } from "../../src/agent-relay/protocol"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket, type RelayWireMessage } from "../relay-stub"

// Toolbar clicks that wait for the relay: the queue in chrome.storage.session, the "…" badge that says so, and what
// happens when an agent's browse starts the relay, the user clicks again, or the worker stops and another one restores
// the queue. Run by ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19910
/** The keys agent-relay.ts keeps the queue and durable revocations under. */
const KEY = "agentRelayPendingClicks"
const REVOKED_KEY = "agentRelayRevokedTabs"
const WAITING = {
  text: "…",
  title: "browse is waiting for the relay, which starts when an agent next uses browse. Click again to cancel.",
}
const NEW_RELAY = { port: PORT, token: TOKEN, capabilities: [extensionCapabilityToolbarIntent] } as const

/** Nothing listens on the port: every attempt is refused, as it is while no relay runs. */
class NoRelaySocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  readyState = NoRelaySocket.CLOSED
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null
  constructor(readonly url: string) {
    // A microtask, so the close lands after the connection code attached its handlers; nothing is left connecting.
    queueMicrotask(() => this.onclose?.({ code: 1006, reason: "", wasClean: false }))
  }
  send() {}
  close() {
    this.readyState = NoRelaySocket.CLOSED
    this.onclose?.({ code: 1000, reason: "", wasClean: true })
  }
}

/** A port that accepts the socket and never answers: the click waits, and the worker has nothing to do but stop. */
class HungSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  readyState = HungSocket.CONNECTING
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null
  constructor(readonly url: string) {}
  send() {}
  close() {
    this.readyState = HungSocket.CLOSED
    this.onclose?.({ code: 1000, reason: "", wasClean: true })
  }
}

const { createAgentRelay } = await import("../../src/background/agent-relay")

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 400 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}

/** The queue as chrome.storage.session has it. */
const queued = async () =>
  ((await stub.chrome.storage.session.get(KEY))[KEY] ?? []) as { tabId: number; lending: boolean }[]

const tab = async (url = "https://example.com/") => (await stub.chrome.windows.create({ url, focused: true })).tabs[0]!.id

let nextCommand = 1
async function command(
  link: () => { deliver(message: RelayWireMessage): void; received: RelayWireMessage[] },
  method: string,
  params: Record<string, unknown>,
) {
  const id = nextCommand++
  link().deliver({ id, method, params })
  await until(() => link().received.some((message) => message.id === id))
}

/** Reconnects until the relay answers: a call made while an attempt is still in flight is a no-op. */
async function connect(relay: ReturnType<typeof createAgentRelay>) {
  for (let i = 0; i < 100 && relay.state().status !== "connected"; i++) {
    relay.reconnect()
    await new Promise((resolve) => setTimeout(resolve, 10))
  }
  await until(() => relay.state().status === "connected")
}

beforeEach(async () => {
  stub.state.windows.clear()
  stub.state.tabs.clear()
  stub.state.groups.clear()
  stub.state.focusedWindowId = undefined
  stub.state.lastFocusedWindowId = undefined
  stub.state.notifications.clear()
  stub.state.permissionLevel = "granted"
  globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
  await stub.chrome.storage.session.remove([KEY, REVOKED_KEY])
  await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
})

describe("toolbar clicks that wait for the relay", () => {
  test("a click is queued, shows the badge, survives in storage, and goes once the relay answers", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab()
    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toEqual(WAITING)
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId, lending: true }])

    await settle() // the attempt the click started is refused before the relay appears
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(() => socket().received.some((message) => message.method === "toolbar.clicked" && message.params?.tabId === tabId))
    expect(socket().received.filter((message) => message.method === "toolbar.clicked" && message.params?.tabId === tabId)).toHaveLength(1)
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("a click queued by the worker before is restored, and a tab that closed meanwhile is dropped", async () => {
    // A relay that hangs: the first worker queues the click and stays alive with nothing to do, like a worker that
    // never gets an answer and is stopped before one comes.
    globalThis.WebSocket = HungSocket as unknown as typeof WebSocket
    const first = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    const kept = await tab("https://kept.example/")
    const closed = await tab("https://closed.example/")
    await first.attachTab(kept)
    await first.attachTab(closed)
    await until(async () => (await queued()).length === 2)

    // The tab closes while no worker runs: session storage still lists it, and the next worker has to drop it.
    stub.state.tabs.delete(closed)

    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    const second = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => second.badge(kept) !== undefined)
    expect(second.badge(kept)).toEqual(WAITING)
    expect(second.badge(closed)).toBeUndefined()
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId: kept, lending: true }])

    await settle()
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(second)
    await until(() => socket().received.some((message) => message.method === "toolbar.clicked" && message.params?.tabId === kept))
    expect(socket().received.some((message) => message.method === "toolbar.clicked" && message.params?.tabId === closed)).toBe(false)
    expect(second.badge(kept)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("a second click while the relay is away cancels the queued one and clears storage", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab()
    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toEqual(WAITING)
    await until(async () => (await queued()).length === 1)

    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)

    await settle()
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await settle()
    expect(socket().received.some((message) => message.method === "toolbar.clicked")).toBe(false)
  })

  test("an offline take-back detaches immediately, omits debugger.attached, and sends lending: false to a new relay", async () => {
    const { DebuggerHub } = await import("../../src/background/debugger-hub")
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab()
    await command(socket, "debugger.attach", { tabId })
    await command(socket, "action.setAttached", { tabId, attached: true })
    expect(relay.badge(tabId)?.text).toBe("ON")

    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay.attachTab(tabId)
    await settle()
    expect(relay.badge(tabId)).toBeUndefined()
    expect(DebuggerHub.attachedTabs()).not.toContain(tabId)
    expect(relay.state().tabs.some((entry) => entry.tabId === tabId)).toBe(false)
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId, lending: false }])

    const again = installFakeRelaySocket(NEW_RELAY)
    await connect(relay)
    await until(() => again().received.some((message) => message.method === "toolbar.clicked" && message.params?.tabId === tabId))
    expect(again().received.some((message) => message.method === "debugger.attached" && message.params?.tabId === tabId)).toBe(false)
    const clicks = again().received.filter((message) => message.method === "toolbar.clicked" && message.params?.tabId === tabId)
    expect(clicks).toEqual([{ method: "toolbar.clicked", params: { tabId, lending: false } }])
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("an offline take-back does not send a bare toggle to an old v3 relay and refuses stale reconnect attach", async () => {
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab()
    await command(socket, "debugger.attach", { tabId })

    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    const again = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(async () => (await queued()).length === 0)
    await settle()
    expect(again().received.some((m) => m.method === "debugger.attached" && m.params?.tabId === tabId)).toBe(false)
    expect(again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId)).toBe(false)

    // A still-running old relay may try to re-attach an unannounced Away tab; refuse it definitively.
    const id = nextCommand++
    again().deliver({ id, method: "debugger.attach", params: { tabId } })
    await until(() => again().received.some((m) => m.id === id))
    const reply = again().received.find((m) => m.id === id) as RelayWireMessage & { err?: { code?: string } }
    expect(typeof reply.error).toBe("string")
    expect(reply.err?.code).toBe("unattachable")
    expect(relay.state().tabs.some((entry) => entry.tabId === tabId)).toBe(false)
  })

  test("an offline take-back of an agent-opened tab keeps it open, ungrouped, and untracked", async () => {
    const { TabCleanup } = await import("../../src/background/tab-cleanup")
    await stub.chrome.storage.local.set({ agentTabsGrouping: "shared" })
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://agent.example/")
    await command(socket, "debugger.attach", { tabId, agent: true })
    await command(socket, "tabs.group", { tabId, sessionId: "work" })
    expect(await TabCleanup.isTracked(tabId)).toBe(true)

    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay.attachTab(tabId)
    await settle()
    expect(stub.state.tabs.has(tabId)).toBe(true)
    expect(stub.state.tabs.get(tabId)?.groupId).toBe(-1)
    expect(await TabCleanup.isTracked(tabId)).toBe(false)

    const again = installFakeRelaySocket(NEW_RELAY)
    await connect(relay)
    await until(() => again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    await command(again, "tabs.ungroup", { tabId })
    expect(stub.state.tabs.has(tabId)).toBe(true)
  })

  test("clicking twice while offline takes the tab back and then queues a re-lend with lending: true", async () => {
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://relend.example/")
    await command(socket, "debugger.attach", { tabId })

    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId, lending: false }])

    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toEqual(WAITING)
    await until(async () => (await queued())[0]?.lending === true)
    expect(await queued()).toEqual([{ tabId, lending: true }])

    const again = installFakeRelaySocket(NEW_RELAY)
    await connect(relay)
    await until(() => again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    expect(again().received.filter((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId)).toEqual([
      { method: "toolbar.clicked", params: { tabId, lending: true } },
    ])
    // Once the re-lend is sent, the relay's debugger.attach succeeds.
    const id = nextCommand++
    again().deliver({ id, method: "debugger.attach", params: { tabId } })
    await until(() => again().received.some((m) => m.id === id))
    expect(again().received.find((m) => m.id === id)?.error).toBeUndefined()
  })

  test("an offline take-back survives a service worker restart without re-announcing the tab", async () => {
    const tabId = await tab("https://restart.example/")
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId, url: "https://restart.example/" }] })
    await stub.chrome.storage.session.set({ [KEY]: [{ tabId, lending: false }] })

    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await settle()
    const socket = installFakeRelaySocket(NEW_RELAY)
    await connect(relay)
    await until(() => socket().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    expect(socket().received.some((m) => m.method === "debugger.attached" && m.params?.tabId === tabId)).toBe(false)
    expect(socket().received.filter((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId)).toEqual([
      { method: "toolbar.clicked", params: { tabId, lending: false } },
    ])
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("a relay on another protocol version drops the queue, since every click goes to the setup page then", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab()
    await relay.attachTab(tabId)
    expect(relay.badge(tabId)).toEqual(WAITING)
    await until(async () => (await queued()).length === 1)

    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    // The relay answers with a protocol range this extension is newer than (src/agent-relay/protocol): update-cli.
    const Fake = globalThis.WebSocket as unknown as { prototype: { deliver(message: RelayWireMessage): void } }
    const deliver = Fake.prototype.deliver as (this: unknown, message: RelayWireMessage) => void
    Fake.prototype.deliver = function (this: unknown, message: RelayWireMessage) {
      if (message.method === "auth.challenge" && message.params)
        message.params = { ...message.params, protocol: { version: extensionProtocolVersion - 1 } }
      deliver.call(this, message)
    }
    relay.reconnect()
    // A reconnect while the refused attempt is still in flight is a no-op, so keep asking until it lands.
    for (let i = 0; i < 100 && relay.state().status !== "incompatible"; i++) {
      relay.reconnect()
      await new Promise((resolve) => setTimeout(resolve, 10))
    }
    await until(() => relay.state().status === "incompatible")
    expect(relay.state().skew).toBe("update-cli")
    await until(async () => (await queued()).length === 0)
    expect(relay.badge(tabId)).toBeUndefined()
    await settle()
    expect(socket().received.some((message) => message.method === "toolbar.clicked")).toBe(false)
  })

  test("a click that lands while the queue is being flushed takes the queued one back", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab()
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    // The click lands in the instant between the relay proving itself and the queue going out. The extension has no
    // event for that, so make the click from the socket, while it answers the handshake.
    const Fake = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const send = Fake.prototype.send as (this: unknown, data: string) => void
    let clicked = false
    Fake.prototype.send = function (this: unknown, data: string) {
      send.call(this, data)
      if (clicked || (JSON.parse(data) as RelayWireMessage).method !== "auth.response") return
      clicked = true
      void relay.attachTab(tabId)
    }
    await connect(relay)
    expect(clicked).toBe(true)
    await until(async () => (await queued()).length === 0)
    expect(relay.badge(tabId)).toBeUndefined()
    await settle()
    expect(socket().received.some((message) => message.method === "toolbar.clicked")).toBe(false)
  })

  test("a queued tab that closes takes its storage entry with it", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab()
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    await stub.chrome.tabs.remove(tabId)
    await until(async () => (await queued()).length === 0)
    expect(relay.badge(tabId)).toBeUndefined()
  })

  test("a tab that closes while the queue is restoring isn't queued", async () => {
    const tabId = await tab()
    // A worker that stopped left the click behind; the next one asks Chrome about the tab to see if it is still there.
    await stub.chrome.storage.session.set({ [KEY]: [{ tabId, lending: true }] })
    const get = stub.chrome.tabs.get.bind(stub.chrome.tabs)
    let closed = false
    stub.chrome.tabs.get = async (id: number) => {
      const tab = await get(id)
      if (id === tabId && !closed) {
        closed = true
        // The close lands while the answer is on its way back to the restore.
        ;(stub.chrome.tabs as unknown as { onRemoved: StubEvent }).onRemoved.emit(id, {
          windowId: tab.windowId,
          isWindowClosing: false,
        })
      }
      return tab
    }
    try {
      const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
      await until(async () => (await queued()).length === 0)
      expect(relay.badge(tabId)).toBeUndefined()
    } finally {
      stub.chrome.tabs.get = get
    }
  })

  test("a click that wakes the worker before it finds the browser unpaired isn't queued", async () => {
    // No token, no code: the connection check that starts with the worker makes it unpaired.
    await stub.chrome.storage.local.remove(["agentRelayTokens", "agentRelayPairingCode"])
    const tabId = await tab()
    // Chrome is slow to answer about the page, so the click is still in flight when the status flips.
    const get = stub.chrome.tabs.get.bind(stub.chrome.tabs)
    stub.chrome.tabs.get = async (id: number) => {
      await new Promise((resolve) => setTimeout(resolve, 50))
      return get(id)
    }
    try {
      const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
      expect(relay.state().status).toBe("offline")
      await relay.attachTab(tabId)
      await until(() => relay.state().status === "unpaired")
      expect(relay.badge(tabId)).toBeUndefined()
      await settle()
      expect(await queued()).toEqual([])
    } finally {
      stub.chrome.tabs.get = get
    }
  })

  test("an unsent click is retained in memory and session storage when the socket closes mid-flush", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const first = await tab("https://first.example/")
    const second = await tab("https://second.example/")
    await relay.attachTab(first)
    await relay.attachTab(second)
    await until(async () => (await queued()).length === 2)

    await settle()
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const Base = globalThis.WebSocket as unknown as {
      new (url: string): WebSocket & { drop(code?: number): void }
      prototype: { send(data: string): void }
    }
    const origSend = Base.prototype.send
    let dropped = false
    Base.prototype.send = function (this: WebSocket & { drop(code?: number): void }, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      origSend.call(this, data)
      if (!dropped && msg.method === "toolbar.clicked" && msg.params?.tabId === first) {
        dropped = true
        this.drop(1006)
      }
    }
    relay.reconnect()
    await until(() => dropped)
    await settle()
    expect(socket().received.filter((m) => m.method === "toolbar.clicked").map((m) => m.params?.tabId)).toEqual([first])
    expect(relay.badge(first)).toBeUndefined()
    expect(relay.badge(second)).toEqual(WAITING)
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId: second, lending: true }])

    // Next connection delivers only the retained second click.
    const again = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(() => again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === second))
    expect(relay.badge(second)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("flush durably deletes a queued click from session storage before sending it (no replay on crash)", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab("https://once.example/")
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    await settle()
    installFakeRelaySocket({ port: PORT, token: TOKEN })
    const Base = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const origSend = Base.prototype.send
    let storedAtSend: Promise<{ tabId: number; lending: boolean }[]> | undefined
    Base.prototype.send = function (this: WebSocket, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      if (msg.method === "toolbar.clicked" && msg.params?.tabId === tabId) {
        storedAtSend = queued()
      }
      origSend.call(this, data)
    }
    await connect(relay)
    await until(() => storedAtSend !== undefined)
    expect(await storedAtSend!).toEqual([])
  })

  test("flush restores a click to memory and session storage if send throws synchronously", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab("https://throw.example/")
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    await settle()
    installFakeRelaySocket({ port: PORT, token: TOKEN })
    const Base = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const origSend = Base.prototype.send
    let threw = false
    Base.prototype.send = function (this: WebSocket & { drop(code?: number): void }, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      if (!threw && msg.method === "toolbar.clicked" && msg.params?.tabId === tabId) {
        threw = true
        this.drop(1006)
        throw new Error("send failed")
      }
      origSend.call(this, data)
    }
    relay.reconnect()
    await until(() => threw)
    await until(async () => (await queued()).length === 1)
    expect(relay.badge(tabId)).toEqual(WAITING)

    const again = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(() => again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("a click cancelled while its pre-send durable deletion is in flight is not sent", async () => {
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "offline")
    const tabId = await tab("https://cancel-inflight.example/")
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)

    const realRemove = stub.chrome.storage.session.remove
    let releaseRemove!: () => void
    let removing = false
    stub.chrome.storage.session.remove = async (keys) => {
      if (keys === KEY && !removing) {
        removing = true
        await new Promise<void>((resolve) => {
          releaseRemove = resolve
        })
      }
      return realRemove(keys)
    }
    try {
      await settle()
      const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
      await connect(relay)
      await until(() => removing)
      // User clicks again while the dequeue write is in flight.
      await relay.attachTab(tabId)
      releaseRemove()
      for (let i = 0; i < 10; i++) await settle()
      expect(socket().received.some((m) => m.method === "toolbar.clicked")).toBe(false)
      expect(relay.badge(tabId)).toBeUndefined()
      expect(await queued()).toEqual([])
    } finally {
      stub.chrome.storage.session.remove = realRemove
    }
  })

  test("connected attachTab queues the click instead of dropping it when send returns false", async () => {
    const { ToolbarNotice } = await import("../../src/background/toolbar-notice")
    installFakeRelaySocket({ port: PORT, token: TOKEN })
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://drop-on-send.example/")

    const Base = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const origSend = Base.prototype.send
    let failed = false
    Base.prototype.send = function (this: WebSocket & { drop(code?: number): void }, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      if (!failed && msg.method === "toolbar.clicked" && msg.params?.tabId === tabId) {
        failed = true
        globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
        this.drop(1006)
        throw new Error("socket died")
      }
      origSend.call(this, data)
    }
    await relay.attachTab(tabId)
    expect(failed).toBe(true)
    // No dangling ToolbarNotice expectation left behind.
    expect(ToolbarNotice.take(tabId)).toBe(false)
    expect(relay.badge(tabId)).toEqual(WAITING)
    await until(async () => (await queued()).length === 1)
    expect(await queued()).toEqual([{ tabId, lending: true }])
    await settle()

    const again = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(() => again().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("connected attachTab replaces a socket that stays OPEN after send throws so the click is not stranded", async () => {
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const first = socket()
    const tabId = await tab("https://open-throw.example/")

    const Base = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const origSend = Base.prototype.send
    let failed = false
    Base.prototype.send = function (this: WebSocket, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      if (!failed && this === (first as unknown as WebSocket) && msg.method === "toolbar.clicked" && msg.params?.tabId === tabId) {
        failed = true
        // Deliberately keep readyState === OPEN without calling drop().
        throw new Error("send failed on open socket")
      }
      origSend.call(this, data)
    }
    await relay.attachTab(tabId)
    expect(failed).toBe(true)
    // A replacement socket must be opened and receive the queued click automatically.
    await until(() => socket() !== first && socket().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
    expect(relay.badge(tabId)).toBeUndefined()
    await until(async () => (await queued()).length === 0)
  })

  test("a click whose open socket authenticates during the availability check is sent instead of stranded", async () => {
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const Base = globalThis.WebSocket as unknown as { prototype: { send(data: string): void } }
    const origSend = Base.prototype.send
    let releaseHello!: () => void
    let helloHeld = false
    Base.prototype.send = function (this: WebSocket, data: string) {
      const msg = JSON.parse(data) as RelayWireMessage
      if (!helloHeld && msg.method === "hello") {
        helloHeld = true
        void new Promise<void>((resolve) => {
          releaseHello = resolve
        }).then(() => origSend.call(this, data))
        return
      }
      origSend.call(this, data)
    }
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    // Wait until the socket is OPEN but still unauthenticated.
    await until(() => helloHeld)
    expect(socket().readyState).toBe(WebSocket.OPEN)
    expect(relay.state().status).not.toBe("connected")

    const tabId = await tab("https://auth-during-check.example/")
    const realGet = stub.chrome.tabs.get.bind(stub.chrome.tabs)
    let releaseGet!: () => void
    let checking = false
    stub.chrome.tabs.get = async (id: number) => {
      if (id === tabId && !checking) {
        checking = true
        await new Promise<void>((resolve) => {
          releaseGet = resolve
        })
      }
      return realGet(id)
    }
    try {
      const click = relay.attachTab(tabId)
      await until(() => checking)
      // Finish authenticating the SAME open socket while availability is being checked.
      releaseHello()
      await until(() => relay.state().status === "connected")
      releaseGet()
      await click
      await until(() => socket().received.some((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId))
      expect(relay.badge(tabId)).toBeUndefined()
      await settle()
      expect(await queued()).toEqual([])
    } finally {
      stub.chrome.tabs.get = realGet
    }
  })

  test("a cold-worker click awaits DebuggerHub.restore() so an attached tab is taken back, not re-lent", async () => {
    const { DebuggerHub } = await import("../../src/background/debugger-hub")
    const url = "https://cold-worker.example/"
    const tabId = await tab(url)
    await stub.chrome.storage.local.set({ agentRelayAttached: [{ tabId, url }] })

    const realGet = stub.chrome.storage.local.get
    let releaseRestore!: () => void
    let restoring = false
    stub.chrome.storage.local.get = async (keys) => {
      if (keys === "agentRelayAttached" && !restoring) {
        restoring = true
        await new Promise<void>((resolve) => {
          releaseRestore = resolve
        })
      }
      return realGet(keys)
    }
    try {
      const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
      const click = relay.attachTab(tabId)
      await until(() => restoring)
      // pending.restored is already done, but DebuggerHub.restore() is still paused: click must not queue a lend.
      await settle()
      expect(await queued()).toEqual([])

      releaseRestore()
      await click
      await until(async () => (await queued()).length === 1)
      expect(await queued()).toEqual([{ tabId, lending: false }])
      expect(relay.badge(tabId)).toBeUndefined()
      expect(DebuggerHub.attachedTabs()).not.toContain(tabId)
    } finally {
      stub.chrome.storage.local.get = realGet
    }
  })

  test("revocation stays durable across dequeue and worker restart until explicit re-lend or tab removal", async () => {
    const revoked = async () => ((await stub.chrome.storage.session.get(REVOKED_KEY))[REVOKED_KEY] ?? []) as number[]
    const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://durable-revoke.example/")
    await command(socket, "debugger.attach", { tabId })

    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay.attachTab(tabId)
    await until(async () => (await queued()).length === 1)
    expect(await revoked()).toEqual([tabId])

    // Old v3 relay dequeues the release without sending a bare toggle; revocation must remain persisted.
    const oldRelay = installFakeRelaySocket({ port: PORT, token: TOKEN })
    await connect(relay)
    await until(async () => (await queued()).length === 0)
    expect(await revoked()).toEqual([tabId])

    // Simulate worker termination and restart before the old relay stops trying its Away reconnect.
    oldRelay().drop()
    const afterRestart = installFakeRelaySocket({ port: PORT, token: TOKEN })
    const relay2 = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await connect(relay2)
    const refusedId = nextCommand++
    afterRestart().deliver({ id: refusedId, method: "debugger.attach", params: { tabId } })
    await until(() => afterRestart().received.some((m) => m.id === refusedId))
    const refused = afterRestart().received.find((m) => m.id === refusedId) as RelayWireMessage & { err?: { code?: string } }
    expect(refused.err?.code).toBe("unattachable")
    expect(relay2.state().tabs.some((entry) => entry.tabId === tabId)).toBe(false)

    // Explicit re-lend clears the durable revocation and lets debugger.attach succeed.
    await relay2.attachTab(tabId)
    await until(async () => (await revoked()).length === 0)
    const allowedId = nextCommand++
    afterRestart().deliver({ id: allowedId, method: "debugger.attach", params: { tabId } })
    await until(() => afterRestart().received.some((m) => m.id === allowedId))
    expect(afterRestart().received.find((m) => m.id === allowedId)?.error).toBeUndefined()

    // Closing a revoked tab also clears its persisted revocation.
    afterRestart().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await relay2.attachTab(tabId)
    await until(async () => (await revoked()).includes(tabId))
    await stub.chrome.tabs.remove(tabId)
    await until(async () => (await revoked()).length === 0)
  })

  test("in-flight debugger.attach and attachAgain are fenced against revocation and stale generations", async () => {
    const { DebuggerHub } = await import("../../src/background/debugger-hub")
    const { TabCleanup } = await import("../../src/background/tab-cleanup")
    const { createRelayDebugger } = await import("../../src/background/agent-relay/debugger")
    const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")

    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://inflight-attach.example/")

    const dbg = stub.chrome.debugger as unknown as { attach: (target: { tabId?: number }, version: string) => Promise<void> }
    const realAttach = dbg.attach
    let releaseAttach!: () => void
    let attaching = false
    dbg.attach = async (target, version) => {
      if (target.tabId === tabId && !attaching) {
        attaching = true
        await new Promise<void>((resolve) => {
          releaseAttach = resolve
        })
      }
      return realAttach(target, version)
    }
    try {
      socket().deliver({ id: nextCommand++, method: "debugger.attach", params: { tabId, agent: true } })
      await until(() => attaching)
      socket().drop()
      globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
      const revoking = relay.attachTab(tabId)
      await settle()
      releaseAttach()
      await revoking
      await settle()
      expect(relay.state().tabs.some((entry) => entry.tabId === tabId)).toBe(false)
      expect(DebuggerHub.attachedTabs()).not.toContain(tabId)
      expect(await TabCleanup.isTracked(tabId)).toBe(false)

      // attachAgain (via reattach) refuses already-revoked tabs and rejects stale generations after revoke + re-lend.
      const relayTabs = new Set<number>()
      const revokedTabs = new Set<number>([tabId])
      const revocationGen = new Map<number, number>([[tabId, 1]])
      const debuggerOps = createRelayDebugger({
        log: createAgentRelayLog(),
        relayTabs,
        revokedTabs,
        revocationGen,
        pageStatuses: new Map(),
        notify: () => {},
        forget: (id) => void relayTabs.delete(id),
        send: () => true,
      })
      expect(await debuggerOps.reattach(tabId)).toBe(false)
      expect(relayTabs.has(tabId)).toBe(false)

      revokedTabs.delete(tabId)
      attaching = false
      const reattaching = debuggerOps.reattach(tabId)
      await until(() => attaching)
      // Simulate take-back followed by re-lend while attachAgain is awaiting DebuggerHub.attach.
      revocationGen.set(tabId, 2)
      releaseAttach()
      expect(await reattaching).toBe(false)
      expect(relayTabs.has(tabId)).toBe(false)
      await DebuggerHub.detach(tabId)
    } finally {
      dbg.attach = realAttach
    }
  })

  test("startup replays cleanup for a restored release whose debugger detach was already persisted", async () => {
    const { DebuggerHub } = await import("../../src/background/debugger-hub")
    const { TabCleanup } = await import("../../src/background/tab-cleanup")
    await stub.chrome.storage.local.set({ agentTabsGrouping: "shared" })
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://partial-revoke.example/")
    await command(socket, "debugger.attach", { tabId, agent: true })
    await command(socket, "tabs.group", { tabId, sessionId: "work" })
    expect(await TabCleanup.isTracked(tabId)).toBe(true)
    expect(stub.state.tabs.get(tabId)?.groupId).not.toBe(-1)

    // Simulate worker stopping after DebuggerHub.detach persisted, before TabCleanup.forget / ungroup ran.
    socket().drop()
    globalThis.WebSocket = NoRelaySocket as unknown as typeof WebSocket
    await DebuggerHub.detach(tabId)
    await stub.chrome.storage.local.set({ agentRelayAttached: [] })
    await stub.chrome.storage.session.set({ [KEY]: [{ tabId, lending: false }] })
    expect(DebuggerHub.attachedTabs()).not.toContain(tabId)

    createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(async () => !(await TabCleanup.isTracked(tabId)) && stub.state.tabs.get(tabId)?.groupId === -1)
    expect(stub.state.tabs.has(tabId)).toBe(true)
  })

  test("online attachTab sends explicit release/re-lend intent and keeps handoff clicks bare", async () => {
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://online-intent.example/")
    const clicks = () => socket().received.filter((m) => m.method === "toolbar.clicked" && m.params?.tabId === tabId)

    // Mid-attach online click sends explicit lending: false.
    const dbg = stub.chrome.debugger as unknown as { attach: (target: { tabId?: number }, version: string) => Promise<void> }
    const realAttach = dbg.attach
    let releaseAttach!: () => void
    let attaching = false
    dbg.attach = async (target, version) => {
      if (target.tabId === tabId && !attaching) {
        attaching = true
        await new Promise<void>((resolve) => {
          releaseAttach = resolve
        })
      }
      return realAttach(target, version)
    }
    try {
      const attachId = nextCommand++
      socket().deliver({ id: attachId, method: "debugger.attach", params: { tabId } })
      await until(() => attaching)
      await relay.attachTab(tabId)
      expect(clicks().at(-1)).toEqual({ method: "toolbar.clicked", params: { tabId, lending: false } })
      releaseAttach()
      await until(() => socket().received.some((m) => m.id === attachId))
    } finally {
      dbg.attach = realAttach
    }

    // Handoff (waiting) click stays bare so the relay continues the handoff instead of taking the tab back.
    await command(socket, "pageStatus.set", { tabId, status: { state: "waiting", owner: "user", handoffId: "h1", message: "sign in" } })
    await relay.attachTab(tabId)
    expect(clicks().at(-1)).toEqual({ method: "toolbar.clicked", params: { tabId } })

    // Non-handoff attached click sends explicit lending: false.
    await command(socket, "pageStatus.clear", { tabId })
    await relay.attachTab(tabId)
    expect(clicks().at(-1)).toEqual({ method: "toolbar.clicked", params: { tabId, lending: false } })

    // After takenBack detach, re-lending sends explicit lending: true and clears revocation.
    await command(socket, "debugger.detach", { tabId, takenBack: true })
    await relay.attachTab(tabId)
    expect(clicks().at(-1)).toEqual({ method: "toolbar.clicked", params: { tabId, lending: true } })
  })

  test("debugger.detach with takenBack marks the tab revoked so delayed recovery cannot reattach", async () => {
    const { DebuggerHub } = await import("../../src/background/debugger-hub")
    const socket = installFakeRelaySocket(NEW_RELAY)
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(() => relay.state().status === "connected")
    const tabId = await tab("https://delayed-recover.example/")
    await command(socket, "debugger.attach", { tabId })

    const dbg = stub.chrome.debugger as unknown as {
      sendCommand: (target: { tabId?: number }, method: string, params?: unknown) => Promise<unknown>
      attach: (target: { tabId?: number }, version: string) => Promise<void>
    }
    const realSend = dbg.sendCommand
    const realAttach = dbg.attach
    let failed = false
    let reattachAttempts = 0
    dbg.sendCommand = async (target, method, params) => {
      if (target.tabId === tabId && !failed) {
        failed = true
        throw new Error("Detached while handling command.")
      }
      return realSend(target, method, params)
    }
    dbg.attach = async (target, version) => {
      if (target.tabId === tabId) reattachAttempts++
      return realAttach(target, version)
    }
    try {
      const cmdId = nextCommand++
      socket().deliver({ id: cmdId, method: "debugger.sendCommand", params: { tabId, method: "Page.enable", params: {} } })
      await until(() => failed)
      // Take the tab back during sendCommand's 45ms recovery delay.
      await command(socket, "debugger.detach", { tabId, takenBack: true })
      await until(() => socket().received.some((m) => m.id === cmdId))
      const reply = socket().received.find((m) => m.id === cmdId) as RelayWireMessage & { err?: { code?: string } }
      expect(reply.err?.code).toBe("unattachable")
      expect(reattachAttempts).toBe(0)
      expect(DebuggerHub.attachedTabs()).not.toContain(tabId)
      expect(relay.state().tabs.some((entry) => entry.tabId === tabId)).toBe(false)

      // A stale debugger.attach is also refused until the user explicitly re-lends.
      const refusedId = nextCommand++
      socket().deliver({ id: refusedId, method: "debugger.attach", params: { tabId } })
      await until(() => socket().received.some((m) => m.id === refusedId))
      const refused = socket().received.find((m) => m.id === refusedId) as RelayWireMessage & { err?: { code?: string } }
      expect(refused.err?.code).toBe("unattachable")
      expect(reattachAttempts).toBe(0)
    } finally {
      dbg.sendCommand = realSend
      dbg.attach = realAttach
    }
  })
})
