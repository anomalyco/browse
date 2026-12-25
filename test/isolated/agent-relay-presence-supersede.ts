import { expect, test } from "bun:test"
import { installChrome, settle } from "../chrome-stub"

// Regression for the startup extension-connect race (stress/perf/stack.ts:135-138):
// 1. If a pairing code + address are written while the initial startup `connect()` is mid-await
//    (e.g. reading storage or `relay-pairing.json`), the pairing change must supersede it instead
//    of being swallowed by `starting ??=` and leaving the worker stranded on a stale presenceOnly attempt.
// 2. If a `presenceOnly` WebSocket is already CONNECTING, storing a pairing code or calling reconnect()
//    closes the stale socket and immediately opens a single paired WebSocket.
// Run by ../isolated.test.ts in its own process.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"

const TARGET_PORT = 20123
const CODE = "ABCD1234"

class FakeWebSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static readonly made: FakeWebSocket[] = []
  static autoOpen = false
  readyState = FakeWebSocket.CONNECTING
  readonly sent: string[] = []
  closedWith: { code: number; reason: string } | undefined
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null
  constructor(readonly url: string) {
    FakeWebSocket.made.push(this)
    if (FakeWebSocket.autoOpen) {
      queueMicrotask(() => {
        if (this.readyState !== FakeWebSocket.CONNECTING) return
        this.readyState = FakeWebSocket.OPEN
        this.onopen?.({})
      })
    }
  }
  send(data: string) {
    this.sent.push(data)
  }
  close(code = 1000, reason = "") {
    if (this.readyState === FakeWebSocket.CLOSED) return
    this.closedWith = { code, reason }
    this.readyState = FakeWebSocket.CLOSED
    queueMicrotask(() => this.onclose?.({ code, reason, wasClean: true }))
  }
}

let releaseFirstFetch: ((response?: Response) => void) | undefined
let pauseNextFetch = true
let releasePausedFetch: ((response: Response) => void) | undefined
globalThis.fetch = (async () => {
  if (pauseNextFetch) {
    pauseNextFetch = false
    const response = await new Promise<Response>((resolve) => {
      const done = (res?: Response) => resolve(res ?? new Response("not found", { status: 404 }))
      releaseFirstFetch ??= done
      releasePausedFetch = resolve
    })
    return response
  }
  return new Response("not found", { status: 404 })
}) as unknown as typeof fetch
;(globalThis as { WebSocket: unknown }).WebSocket = FakeWebSocket

const parsed = (socket: FakeWebSocket) => socket.sent.map((raw) => JSON.parse(raw) as Record<string, any>)
async function until(check: () => boolean) {
  for (let i = 0; i < 400 && !check(); i++) await settle()
  expect(check()).toBe(true)
}

const { createAgentRelay } = await import("../../src/background/agent-relay")
const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })

test("pairing write during in-flight startup supersedes stale presenceOnly attempt", async () => {
  // Wait for startup's connect("startup") to enter pairingHint() and pause on fetch.
  await until(() => releaseFirstFetch !== undefined)
  expect(FakeWebSocket.made.length).toBe(0)

  FakeWebSocket.autoOpen = true
  // Write pairing settings while startup is still awaiting fetch (mirrors stress/perf/stack.ts:135).
  await stub.chrome.storage.local.set({
    agentRelayAddress: `127.0.0.1:${TARGET_PORT}`,
    agentRelayPairingCode: CODE,
    browserName: "perf",
  })

  // The superseding attempt connects to the new port and sends protocol (paired) + hello (code) without waiting on fetch #1.
  await until(() => FakeWebSocket.made.some((s) => s.url === `ws://127.0.0.1:${TARGET_PORT}/extension` && s.sent.length >= 2))
  // Now release the stale startup fetch: it must bail out without opening a 19988 presenceOnly socket or clobbering status.
  releaseFirstFetch!()
  for (let i = 0; i < 20; i++) await settle()

  expect(FakeWebSocket.made.map((s) => s.url)).toEqual([`ws://127.0.0.1:${TARGET_PORT}/extension`])
  const msgs = parsed(FakeWebSocket.made[0]!)
  expect(msgs[0]).toMatchObject({ method: "protocol" })
  expect(msgs[0]!.params.unpaired).toBeUndefined()
  expect(msgs[1]).toMatchObject({ method: "hello", params: { pairing: { mode: "code" } } })
})

test("reconnect/pairing closes a CONNECTING presenceOnly socket and leaves one live socket", async () => {
  // Clear pairing so the worker opens a CONNECTING presenceOnly socket.
  FakeWebSocket.autoOpen = false
  await stub.chrome.storage.local.remove(["agentRelayPairingCode", "agentRelayAddress"])
  await until(() => {
    const last = FakeWebSocket.made.at(-1)
    return last !== undefined && last.url === "ws://127.0.0.1:19988/extension" && last.readyState === FakeWebSocket.CONNECTING
  })
  const presence = FakeWebSocket.made.at(-1)!
  expect(relay.state().status).toBe("unpaired")

  // Storing a new pairing code while presenceOnly is still CONNECTING closes it and dials the paired target immediately.
  FakeWebSocket.autoOpen = true
  await stub.chrome.storage.local.set({
    agentRelayAddress: `127.0.0.1:${TARGET_PORT}`,
    agentRelayPairingCode: "WXYZ5678",
  })
  await until(() => FakeWebSocket.made.length > FakeWebSocket.made.indexOf(presence) + 1)
  const paired = FakeWebSocket.made.at(-1)!
  await until(() => paired.sent.length >= 2)

  expect(presence.readyState).toBe(FakeWebSocket.CLOSED)
  expect(presence.sent).toEqual([])
  expect(paired.url).toBe(`ws://127.0.0.1:${TARGET_PORT}/extension`)
  expect(parsed(paired)[1]).toMatchObject({ method: "hello", params: { pairing: { mode: "code" } } })
  const live = FakeWebSocket.made.filter((s) => s.readyState <= FakeWebSocket.OPEN)
  expect(live).toEqual([paired])
})

test("reconnect() closes a CONNECTING presenceOnly socket via Superseded fallback", async () => {
  FakeWebSocket.autoOpen = false
  await stub.chrome.storage.local.remove(["agentRelayPairingCode", "agentRelayAddress"])
  await until(() => {
    const last = FakeWebSocket.made.at(-1)
    return last !== undefined && last.url === "ws://127.0.0.1:19988/extension" && last.readyState === FakeWebSocket.CONNECTING
  })
  const presence = FakeWebSocket.made.at(-1)!
  const before = FakeWebSocket.made.length

  relay.reconnect()
  await until(() => FakeWebSocket.made.length > before)
  const replacement = FakeWebSocket.made.at(-1)!

  expect(presence.readyState).toBe(FakeWebSocket.CLOSED)
  expect(presence.closedWith).toEqual({ code: 1000, reason: "Superseded" })
  const live = FakeWebSocket.made.filter((s) => s.readyState <= FakeWebSocket.OPEN)
  expect(live).toEqual([replacement])
})

test("stale successful pairing hint fetch does not write discovered port or clobber pairing state", async () => {
  FakeWebSocket.autoOpen = false
  await stub.chrome.storage.local.remove([
    "agentRelayPairingCode",
    "agentRelayAddress",
    "agentRelayDiscoveredPort",
    "agentRelayDiscoveredKind",
  ])
  for (let i = 0; i < 10; i++) await settle()

  releasePausedFetch = undefined
  pauseNextFetch = true
  relay.reconnect()
  await until(() => releasePausedFetch !== undefined)
  const finishStale = releasePausedFetch!

  FakeWebSocket.autoOpen = true
  await stub.chrome.storage.local.set({
    agentRelayAddress: `127.0.0.1:${TARGET_PORT}`,
    agentRelayPairingCode: "9999BBBB",
  })
  await until(() => {
    const last = FakeWebSocket.made.at(-1)
    return last !== undefined && last.url === `ws://127.0.0.1:${TARGET_PORT}/extension` && last.sent.length >= 2
  })

  // Resolve the superseded startup/reconnect hint fetch with a valid port hint: it must not mutate storage or state.
  finishStale(new Response(JSON.stringify({ code: "9999AAAA", port: 19991 }), { status: 200 }))
  for (let i = 0; i < 20; i++) await settle()

  const stored = await stub.chrome.storage.local.get(["agentRelayDiscoveredPort", "agentRelayDiscoveredKind"])
  expect(stored.agentRelayDiscoveredPort).toBeUndefined()
  expect(stored.agentRelayDiscoveredKind).toBeUndefined()
  expect(relay.state().pairing).toBe("code")
  expect(relay.state().unpacked).toBeUndefined()
})
