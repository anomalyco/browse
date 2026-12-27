import { expect, test } from "bun:test"
import { pairingProof, randomNonce } from "../../src/background/pairing"
import { installChrome, settle } from "../chrome-stub"

// Startup-restore resilience against failing or hung session storage:
// - offline take-back restore fails closed on rejected/hung session reads and non-missing tab lookup errors,
//   retries cleanly on reconnect once session storage recovers, and never blocks toolbar clicks or beforeAttach
//   indefinitely.
// Kept in its own isolated file so no earlier createAgentRelay instance's backoff timer or storage listener can dial
// the test's relay port with stale in-memory revocations.
// Run by ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"

const TOKEN = "restore-token-0123456789abcdefghijklmnopqr"

type Msg = { id?: number; method?: string; params?: Record<string, unknown>; result?: unknown; error?: string; err?: { code?: string } }

let sessionGetMode: "normal" | "reject" | "hang" = "normal"
let failTabGetIds = new Set<number>()

class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static readonly all: FakeSocket[] = []
  readonly received: Msg[] = []
  readyState = FakeSocket.CONNECTING
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null

  constructor(readonly url: string) {
    FakeSocket.all.push(this)
    setTimeout(() => {
      if (this.readyState !== FakeSocket.CONNECTING) return
      this.readyState = FakeSocket.OPEN
      this.onopen?.({})
    }, 0)
  }

  send(data: string) {
    const msg = JSON.parse(data) as Msg
    this.received.push(msg)
    if (msg.method === "hello") {
      const pairing = msg.params?.pairing as { nonce: string; mode?: string }
      if (pairing.mode === "token") void this.challenge(String(pairing.nonce), TOKEN)
    }
  }

  private async challenge(extensionNonce: string, token: string) {
    const nonce = randomNonce()
    const port = Number(new URL(this.url).port)
    const proof = await pairingProof(token, "relay", port, nonce, extensionNonce)
    if (this.readyState === FakeSocket.OPEN) {
      this.deliver({ method: "auth.challenge", params: { nonce, proof, capabilities: ["toolbar-intent"] } })
    }
  }

  deliver(msg: Msg) {
    this.onmessage?.({ data: JSON.stringify(msg) })
  }

  drop(code: number, reason = "") {
    if (this.readyState === FakeSocket.CLOSED) return
    this.readyState = FakeSocket.CLOSED
    this.onclose?.({ code, reason, wasClean: code === 1000 })
  }

  close(code?: number, reason?: string) {
    this.drop(code ?? 1000, reason ?? "")
  }
}

globalThis.fetch = (async () => new Response("not found", { status: 404 })) as unknown as typeof fetch
;(globalThis as { WebSocket: unknown }).WebSocket = FakeSocket

const realSet = stub.chrome.storage.local.set.bind(stub.chrome.storage.local)
const realSessionGet = stub.chrome.storage.session.get.bind(stub.chrome.storage.session)
const realTabsGet = stub.chrome.tabs.get.bind(stub.chrome.tabs)

stub.chrome.storage.session.get = (async (keys?: unknown) => {
  const list = Array.isArray(keys) ? keys : typeof keys === "string" ? [keys] : []
  if (list.includes("agentRelayPendingClicks") || list.includes("agentRelayRevokedTabs")) {
    if (sessionGetMode === "reject") throw new Error("session storage unavailable")
    if (sessionGetMode === "hang") return await new Promise<Record<string, unknown>>(() => {})
  }
  return realSessionGet(keys as string | string[])
}) as typeof stub.chrome.storage.session.get

stub.chrome.tabs.get = (async (id: number) => {
  if (failTabGetIds.has(id)) throw new Error("Tabs cannot be queried right now")
  return realTabsGet(id)
}) as typeof stub.chrome.tabs.get

async function until(check: () => boolean | Promise<boolean>, timeoutMs = 6_000) {
  const deadline = Date.now() + timeoutMs
  while (!(await check())) {
    if (Date.now() >= deadline) throw new Error(`timed out after ${timeoutMs}ms`)
    await settle()
    await Bun.sleep(10)
  }
}

test("offline take-back restore fails closed on rejected/hung session reads and non-missing tab lookup errors", async () => {
  const { createPendingClicks } = await import("../../src/background/agent-relay/pending-clicks")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { createAgentRelay } = await import("../../src/background/agent-relay")

  const win = await stub.chrome.windows.create({ url: "https://example.com/", focused: true })
  const liveTab = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/live", active: false })
  const releaseTab = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/rel", active: false })
  const missingTabId = 999_991

  // 1. Non-missing tabs.get errors retain revocations and queued offline take-backs; missing_tab drops them.
  await stub.chrome.storage.session.set({
    agentRelayRevokedTabs: [liveTab.id, missingTabId],
    agentRelayPendingClicks: [
      { tabId: releaseTab.id, lending: false },
      { tabId: missingTabId, lending: false },
    ],
  })
  failTabGetIds = new Set([liveTab.id, releaseTab.id])
  const revokedTabs = new Set<number>()
  const pending = createPendingClicks({
    revokedTabs,
    revocationGen: new Map(),
    attachingTabs: new Map(),
    relayCapabilities: new WeakMap(),
    status: "offline",
    log: createAgentRelayLog(),
    badgesChanged: () => {},
    open: () => undefined,
    send: () => false,
  } as never)
  await pending.restore()
  failTabGetIds.clear()
  expect(revokedTabs.has(liveTab.id)).toBe(true)
  expect(revokedTabs.has(releaseTab.id)).toBe(true)
  expect(revokedTabs.has(missingTabId)).toBe(false)
  expect(pending.get(releaseTab.id)).toBe(false)
  expect(pending.get(missingTabId)).toBeUndefined()

  // 2. Rejected session.get: omits inventory, refuses debugger.attach, preserves stored revocations, and attachTab returns.
  await settle()
  const rejectPort = 19993
  const hangPort = 19994
  await stub.chrome.storage.session.remove("agentRelayPendingClicks")
  await stub.chrome.storage.session.set({ agentRelayRevokedTabs: [liveTab.id] })
  await realSet({
    agentRelayPort: rejectPort,
    agentRelayTokens: {
      [`127.0.0.1:${rejectPort}`]: TOKEN,
      [`127.0.0.1:${hangPort}`]: TOKEN,
    },
    agentRelayAttached: [{ tabId: liveTab.id, url: "https://example.com/live" }],
  })
  sessionGetMode = "reject"
  const beforeReject = FakeSocket.all.length
  const relayReject = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
  await until(() => relayReject.state().status === "connected", 5_000)
  const wsReject = FakeSocket.all
    .slice(beforeReject)
    .findLast((s) => s.url.includes(`:${rejectPort}/`) && s.received.some((m) => m.method === "ready"))!
  expect(wsReject.received.some((m) => m.method === "debugger.attached")).toBe(false)

  wsReject.deliver({ id: 88, method: "debugger.attach", params: { tabId: liveTab.id } })
  await until(() => wsReject.received.some((m) => m.id === 88), 2_000)
  const attachReply = wsReject.received.find((m) => m.id === 88)!
  expect(attachReply.error).toContain("offline take-back state unavailable")

  // Toolbar click does not hang and does not overwrite unread revocations in session storage.
  await relayReject.attachTab(liveTab.id)
  const stillStored = await realSessionGet("agentRelayRevokedTabs")
  expect(stillStored.agentRelayRevokedTabs).toEqual([liveTab.id])

  // 2b. A subsequent reconnect retries restoring pending state once session.get recovers, preserving unread revocations.
  const freshTab = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/fresh", active: false })
  sessionGetMode = "normal"
  const beforeReconnect = FakeSocket.all.length
  wsReject.drop(1006, "reset")
  await until(
    () =>
      relayReject.state().status === "connected" &&
      FakeSocket.all
        .slice(beforeReconnect)
        .some((s) => s.url.includes(`:${rejectPort}/`) && s.received.some((m) => m.method === "ready")),
    5_000,
  )
  const wsRecovered = FakeSocket.all
    .slice(beforeReconnect)
    .findLast((s) => s.url.includes(`:${rejectPort}/`) && s.received.some((m) => m.method === "ready"))!
  wsRecovered.deliver({ id: 90, method: "debugger.attach", params: { tabId: liveTab.id } })
  wsRecovered.deliver({ id: 91, method: "debugger.attach", params: { tabId: freshTab.id } })
  await until(() => wsRecovered.received.some((m) => m.id === 90) && wsRecovered.received.some((m) => m.id === 91), 2_000)
  expect(wsRecovered.received.find((m) => m.id === 90)?.err?.code).toBe("unattachable")
  expect(wsRecovered.received.find((m) => m.id === 91)?.error).toBeUndefined()
  expect((await realSessionGet("agentRelayRevokedTabs")).agentRelayRevokedTabs).toContain(liveTab.id)

  // 3. Hung session.get: bounded restore does not block attachTab or beforeAttach indefinitely.
  // relayReject stays connected on rejectPort and does not react to agentRelayPort changes.
  await realSet({ agentRelayPort: hangPort })
  sessionGetMode = "hang"
  const beforeHang = FakeSocket.all.length
  const relayHang = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
  await relayHang.attachTab(releaseTab.id)
  await until(() => relayHang.state().status === "connected", 6_000)
  const wsHang = FakeSocket.all
    .slice(beforeHang)
    .findLast((s) => s.url.includes(`:${hangPort}/`) && s.received.some((m) => m.method === "ready"))!
  expect(wsHang.received.some((m) => m.method === "debugger.attached")).toBe(false)
  wsHang.deliver({ id: 89, method: "debugger.attach", params: { tabId: releaseTab.id } })
  await until(() => wsHang.received.some((m) => m.id === 89), 4_000)
  expect(wsHang.received.find((m) => m.id === 89)?.error).toBeDefined()
  sessionGetMode = "normal"
}, 20_000)
