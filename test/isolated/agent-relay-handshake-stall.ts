import { expect, test } from "bun:test"
import {
  ecdhExchange,
  pairingSessionKey,
  sessionProof,
  wrapToken,
} from "../../cli/src/relay/browser-pairing.ts"
import type {} from "../../cli/src/version.ts"
import { pairingProof, randomNonce } from "../../src/background/pairing"
import { installChrome, settle } from "../chrome-stub"

// Handshake resilience against slow, hung, or failing storage:
// - adoptToken timeout closes with 1000 (not 1011 or 4006) without sending auth.response or trusting the socket.
// - delayed spendPairingCode does not delete a newly entered pairing code.
// - hello metadata is gathered before opening the WebSocket so onopen sends protocol + hello synchronously.
// - a hung relay-pairing.json fetch settles and does not poison later reconnects.
// - stalled post-auth token/proven-port writes do not block auth.response or ready, log their timeouts, and stay
//   strictly serialized so a delayed older write cannot overwrite a newer credential.
// Note: createAgentRelay registers process-lifetime chrome.storage.onChanged listeners and retry timers, so the
// standalone createRelayHandshake test runs first (before any relay exists to react to agentRelayPairingCode writes),
// and offline take-back restore tests live in agent-relay-restore-stall.ts in their own process.
// Run by ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"

const PORT = 19990
const OTHER_PORT = 19991
const TOKEN = "stall-token-0123456789abcdefghijklmnopqrstu"
const NEW_TOKEN = "newer-token-0123456789abcdefghijklmnopqrstu"

type Msg = { id?: number; method?: string; params?: Record<string, unknown>; result?: unknown; error?: string; err?: { code?: string } }

let activeToken = TOKEN
let profileReadFinished = false
let delayProfileMs = 0
let hangPairingFetch = false
let holdChallenge = false
let pingRightAfterAuth = false
let storageGetsWhileOpen = 0
let inOnOpen = false

let holdTokenSet: (() => void) | "arm" | undefined
let holdProvenSet: (() => void) | "arm" | undefined
let holdSpentSet: (() => void) | "arm" | undefined

class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  static readonly all: FakeSocket[] = []
  readonly received: Msg[] = []
  readonly closedWith: { code?: number; reason?: string }[] = []
  readonly createdAfterProfileRead: boolean
  sentInOnOpen: string[] = []
  readyState = FakeSocket.CONNECTING
  onopen: ((event: unknown) => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: ((event: unknown) => void) | null = null

  constructor(readonly url: string) {
    this.createdAfterProfileRead = profileReadFinished
    FakeSocket.all.push(this)
    setTimeout(() => {
      if (this.readyState !== FakeSocket.CONNECTING) return
      this.readyState = FakeSocket.OPEN
      inOnOpen = true
      try {
        this.onopen?.({})
      } finally {
        inOnOpen = false
      }
      this.sentInOnOpen = this.received.map((m) => String(m.method))
    }, 0)
  }

  send(data: string) {
    const msg = JSON.parse(data) as Msg
    this.received.push(msg)
    if (msg.method === "hello" && !holdChallenge) {
      const pairing = msg.params?.pairing as { nonce: string; mode?: string }
      if (pairing.mode === "token") void this.challenge(String(pairing.nonce), activeToken)
    }
    if (msg.method === "auth.response" && pingRightAfterAuth) {
      queueMicrotask(() => this.deliver({ id: 77, method: "ping" }))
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
    // Match browser WebSocket.close(): only 1000 or 3000..4999 are valid.
    if (code !== undefined && (!Number.isInteger(code) || (code !== 1000 && (code < 3000 || code > 4999)))) {
      throw new DOMException(`Invalid WebSocket close code: ${code}`, "InvalidAccessError")
    }
    this.closedWith.push({ code, reason })
    this.drop(code ?? 1000, reason ?? "")
  }
}

globalThis.fetch = (async (input: string | URL) => {
  const url = String(input)
  if (url.endsWith("/relay-pairing.json") && hangPairingFetch) {
    return await new Promise<Response>(() => {})
  }
  return new Response("not found", { status: 404 })
}) as unknown as typeof fetch
;(globalThis as { WebSocket: unknown }).WebSocket = FakeSocket

const realGet = stub.chrome.storage.local.get.bind(stub.chrome.storage.local)
const realSet = stub.chrome.storage.local.set.bind(stub.chrome.storage.local)

stub.chrome.storage.local.get = (async (keys?: unknown) => {
  if (inOnOpen) storageGetsWhileOpen++
  const list = Array.isArray(keys) ? keys : typeof keys === "string" ? [keys] : []
  if (delayProfileMs > 0 && list.includes("agentRelayProfile")) {
    await Bun.sleep(delayProfileMs)
    profileReadFinished = true
  }
  return realGet(keys as string | string[])
}) as typeof stub.chrome.storage.local.get

stub.chrome.storage.local.set = (async (items: Record<string, unknown>) => {
  if (holdTokenSet === "arm" && "agentRelayTokens" in items) {
    await new Promise<void>((resolve) => {
      holdTokenSet = resolve
    })
  }
  if (holdProvenSet === "arm" && "agentRelayProvenPort" in items) {
    await new Promise<void>((resolve) => {
      holdProvenSet = resolve
    })
  }
  if (holdSpentSet === "arm" && "agentRelaySpentCodes" in items) {
    await new Promise<void>((resolve) => {
      holdSpentSet = resolve
    })
  }
  return realSet(items)
}) as typeof stub.chrome.storage.local.set

const release = (holder: (() => void) | "arm" | undefined) => {
  if (typeof holder === "function") holder()
}

async function until(check: () => boolean | Promise<boolean>, timeoutMs = 6_000) {
  const deadline = Date.now() + timeoutMs
  while (!(await check())) {
    if (Date.now() >= deadline) throw new Error(`timed out after ${timeoutMs}ms`)
    await settle()
    await Bun.sleep(10)
  }
}

test("adoptToken timeout refuses to authenticate (closes 1000) and delayed spendCode keeps a newer code", async () => {
  const { createRelayHandshake } = await import("../../src/background/agent-relay/handshake")
  const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
  const { emptyRelayInfo } = await import("../../src/background/agent-relay/context")

  const log = createAgentRelayLog()
  const logs: { event: string; data?: Record<string, unknown> }[] = []
  const origAdd = log.add.bind(log)
  log.add = (event, data) => {
    logs.push({ event, data })
    origAdd(event, data)
  }
  const codePort = 19992
  const legacyCode = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
  const newerCode = "ABCDEFGH"
  const issuedToken = Buffer.from(crypto.getRandomValues(new Uint8Array(32))).toString("base64url")

  const ctx = {
    host: "127.0.0.1",
    port: codePort,
    automatic: false,
    status: "connecting" as const,
    generation: 1,
    socket: undefined as WebSocket | undefined,
    trusted: new WeakSet<WebSocket>(),
    relayCapabilities: new WeakMap<WebSocket, ReadonlySet<string>>(),
    relayTabs: new Set<number>(),
    revokedTabs: new Set<number>(),
    revocationGen: new Map<number, number>(),
    attachingTabs: new Map<number, number>(),
    pageStatuses: new Map(),
    badges: new Map(),
    pairing: { source: "code" as const, unpacked: false, codeRejected: false, skew: undefined },
    info: emptyRelayInfo(),
    cdp: { count: 0, errors: 0 },
    discovered: undefined,
    log,
    notify: () => {},
    badgesChanged: () => {},
    resetAndConnect: () => {},
    forget: () => {},
    open: () => undefined,
    send: () => false,
  }
  let authed = false
  const hs = createRelayHandshake(ctx as never, { onAuthenticated: () => { authed = true } })

  // 1. adoptToken timeout: hold agentRelayTokens set during legacy code exchange.
  await realSet({ agentRelayPairingCode: legacyCode, agentRelayCodePort: codePort })
  const using = await hs.credential()
  expect(using?.kind).toBe("code")
  const prepared = await hs.prepareHello(using!)
  const ws = new FakeSocket(`ws://127.0.0.1:${codePort}/extension`)
  ws.readyState = FakeSocket.OPEN
  ctx.socket = ws as unknown as WebSocket
  hs.hello(ws as unknown as WebSocket, prepared!)
  const hello = ws.received.find((m) => m.method === "hello")!
  const pairing = hello.params!.pairing as { nonce: string; ecdh: string }
  const relayNonce = randomNonce()
  const exchange = ecdhExchange(pairing.ecdh)!
  const session = pairingSessionKey(legacyCode, exchange.secret, {
    port: codePort,
    extensionNonce: pairing.nonce,
    relayNonce,
    extensionKey: pairing.ecdh,
    relayKey: exchange.publicKey,
  })

  holdTokenSet = "arm"
  await hs.verify(
    ws as unknown as WebSocket,
    JSON.stringify({
      method: "auth.challenge",
      params: { nonce: relayNonce, ecdh: exchange.publicKey, proof: sessionProof(session, "relay"), wrapped: wrapToken(session, issuedToken) },
    }),
  )
  expect(authed).toBe(false)
  expect(ctx.trusted.has(ws as unknown as WebSocket)).toBe(false)
  expect(ws.received.some((m) => m.method === "auth.response")).toBe(false)
  expect(ws.closedWith).toEqual([{ code: 1000, reason: "Could not store pairing token" }])
  hs.onCloseRefusal(ws as unknown as WebSocket, ws.closedWith[0]!.code!)
  expect(ctx.pairing.codeRejected).toBe(false)
  expect(logs.some((l) => l.event === "pairing.storage.error" && l.data?.error === "adoptToken timed out")).toBe(true)

  // 2. While spendCode's agentRelaySpentCodes write is delayed, a new code is entered; releasing must keep newerCode.
  holdSpentSet = "arm"
  const releaseAdoptToken = holdTokenSet
  holdTokenSet = undefined
  release(releaseAdoptToken)
  await until(() => typeof holdSpentSet === "function", 2_000)

  await realSet({ agentRelayPairingCode: newerCode, agentRelayCodePort: codePort })
  hs.onPairingStorageChanged({ agentRelayPairingCode: { oldValue: legacyCode, newValue: newerCode } }, "local")

  const releaseSpent = holdSpentSet
  holdSpentSet = undefined
  release(releaseSpent)
  for (let i = 0; i < 20; i++) await settle()
  await Bun.sleep(30)

  const after = await realGet(["agentRelayPairingCode", "agentRelaySpentCodes", "agentRelayTokens"])
  expect(after.agentRelayPairingCode).toBe(newerCode)
  expect(after.agentRelaySpentCodes as string[]).toContain(legacyCode)
  expect((after.agentRelayTokens as Record<string, string>)[`127.0.0.1:${codePort}`]).toBe(issuedToken)
  await stub.chrome.storage.local.remove([
    "agentRelayPairingCode",
    "agentRelayCodePort",
    "agentRelaySpentCodes",
    "agentRelayProfile",
    "agentRelayTokens",
  ])
}, 15_000)

test("prepares hello before opening WS, logs stalled post-auth writes, and keeps token writes serialized", async () => {
  // Store token under OTHER_PORT so rememberToken MUST perform a storage.set when connecting to PORT (19990).
  await realSet({
    agentRelayDiscoveredPort: PORT,
    agentRelayDiscoveredKind: "hint",
    agentRelayTokens: { [`127.0.0.1:${OTHER_PORT}`]: TOKEN },
  })
  activeToken = TOKEN
  profileReadFinished = false
  delayProfileMs = 60
  storageGetsWhileOpen = 0
  holdTokenSet = "arm"
  holdProvenSet = "arm"
  pingRightAfterAuth = true
  const base = FakeSocket.all.length

  const { createAgentRelay } = await import("../../src/background/agent-relay")
  const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })

  // 1. Socket opens only after slow profile read; protocol + hello go out synchronously in onopen.
  await until(() => FakeSocket.all.length >= base + 1)
  const first = FakeSocket.all[base]!
  expect(first.createdAfterProfileRead).toBe(true)
  await until(() => first.sentInOnOpen.length > 0)
  expect(first.sentInOnOpen).toEqual(["protocol", "hello"])
  expect(storageGetsWhileOpen).toBe(0)

  // 2. auth.response is sent immediately despite stalled agentRelayTokens & agentRelayProvenPort writes,
  //    and an immediate relay ping is answered instead of refused with 4006.
  await until(() => first.received.some((m) => m.method === "auth.response"), 1_000)
  await until(() => first.received.some((m) => m.id === 77), 1_000)
  expect(first.closedWith).toEqual([])

  // 3. ready and connected complete once the bounded storage wait (3 s) expires, and both timeouts are logged.
  await until(() => relay.state().status === "connected", 5_000)
  expect(first.received.some((m) => m.method === "ready")).toBe(true)
  const diag = await relay.diagnostics()
  expect(diag).toContain("token persist timed out")
  expect(diag).toContain("proven port persist timed out")

  // 4. After a 1008 handshake timeout and a hung pairing-file fetch, reconnect with NEW_TOKEN while the old TOKEN
  //    write is still in flight; releasing the old write must NOT overwrite NEW_TOKEN.
  delayProfileMs = 0
  pingRightAfterAuth = false
  holdChallenge = true
  first.drop(1008, "Handshake timed out")

  await until(() => FakeSocket.all.length >= base + 2, 4_000)
  const second = FakeSocket.all[base + 1]!
  await until(() => second.sentInOnOpen.includes("hello"), 1_000)
  activeToken = NEW_TOKEN
  await realSet({ agentRelayTokens: { [`127.0.0.1:${OTHER_PORT}`]: NEW_TOKEN } })
  holdChallenge = false
  hangPairingFetch = true
  second.drop(1008, "Handshake timed out")

  // Third attempt hits hung relay-pairing.json (bounded at 2 s each for pairingHint + credential), then sends auth.
  await until(() => FakeSocket.all.length >= base + 3, 8_000)
  hangPairingFetch = false
  const third = FakeSocket.all[base + 2]!
  await until(() => third.received.some((m) => m.method === "auth.response"), 2_000)

  // Release the delayed TOKEN and proven-port writes now that NEW_TOKEN's rememberToken is queued behind it.
  const releaseToken = holdTokenSet
  const releaseProven = holdProvenSet
  holdTokenSet = undefined
  holdProvenSet = undefined
  release(releaseToken)
  release(releaseProven)

  await until(() => relay.state().status === "connected", 4_000)
  await until(async () => {
    const stored = await realGet(["agentRelayTokens", "agentRelayProvenPort"])
    return (
      (stored.agentRelayTokens as Record<string, string> | undefined)?.[`127.0.0.1:${PORT}`] === NEW_TOKEN &&
      stored.agentRelayProvenPort === PORT
    )
  }, 2_000)
}, 25_000)
