// Shared credential, handshake verification, serialized storage, close classification, and reconnect state machine
// used by both Chrome (`src/background/agent-relay/handshake.ts`) and Firefox (`firefox-ext/src/relay-client.ts`).

import {
  ecdhKeyPair,
  normalizePairingCode,
  pairingCodeMaterial,
  pairingProof,
  pairingSessionKey,
  randomNonce,
  sameSecret,
  sessionProof,
  unwrapToken,
  type PairingCode,
} from "./pairing"
import {
  CLOSE_CODES,
  closeCodeIncompatible,
  closeCodePairingFailed,
  closeCodeReplaced,
  closeCodeUserDisconnect,
  CONNECT_TIMEOUT,
  decodeJsonMessage,
  decodeRelayReady,
  decodeRpcRequest,
  extensionProtocolVersion,
  isJsonObject,
  isTerminalCloseCode,
  isValidNonce,
  retryDelay,
  type JsonObject,
} from "./wire"

export type PairingCredential =
  | { readonly kind: "token"; readonly token: string }
  | { readonly kind: "code"; readonly code: PairingCode; readonly source: "entered" | "bundled" }

export type PendingHandshake = {
  readonly nonce: string
  readonly port: number
  readonly address: string
  readonly credential: PairingCredential
  protocol?: JsonObject
  readonly ecdh?: Awaited<ReturnType<typeof ecdhKeyPair>>
  session?: { readonly key: Uint8Array; readonly relayNonce: string }
}

export type HandshakeVerifyStep =
  | { readonly kind: "send_code_proof"; readonly proof: string; readonly session: { readonly key: Uint8Array; readonly relayNonce: string } }
  | { readonly kind: "authenticated"; readonly token: string; readonly relayNonce: string; readonly protocol?: JsonObject }
  | { readonly kind: "refuse"; readonly reason: string }

export type StorageAdapter = {
  get(keys: string | string[]): Promise<Record<string, unknown>>
  set(items: Record<string, unknown>): Promise<void>
  remove(keys: string | string[]): Promise<void>
}

export type StorageKeyMap = {
  readonly profile: string
  readonly address: string
  readonly tokens: string
  readonly pairing: string
  readonly codePort: string
  readonly spent: string
}

export type BundledPairingFile = {
  readonly code?: PairingCode
  readonly port?: number
}

/** Serializes async storage read-modify-write operations so concurrent handshakes and unpair never clobber each other. */
export function createStorageQueue() {
  let tail: Promise<void> | null = null
  return function enqueue<T>(work: () => Promise<T>): Promise<T> {
    const run = tail
      ? tail.then(work, work)
      : new Promise<T>((resolve, reject) => {
          try {
            work().then(resolve, reject)
          } catch (err) {
            reject(err)
          }
        })
    const next = run.then(
      () => undefined,
      () => undefined,
    )
    tail = next
    void next.finally(() => {
      if (tail === next) tail = null
    })
    return run
  }
}

/** Selects the next credential to present to a relay at `address`/`port`, honoring spent codes and refused tokens. */
export function selectPairingCredential(input: {
  readonly stored: Record<string, unknown>
  readonly keys: Pick<StorageKeyMap, "pairing" | "codePort" | "tokens" | "spent">
  readonly address: string
  readonly port: number
  readonly allowLegacy: boolean
  readonly tokenRefusedFor?: string
  readonly tokenOverride?: string
  readonly codePortMatches: (storedCodePort: unknown) => boolean
  readonly bundled?: BundledPairingFile
  readonly bundledPortMatches: (bundledPort: number | undefined) => boolean
}): PairingCredential | undefined {
  const { stored, keys, address, allowLegacy, tokenRefusedFor, tokenOverride, codePortMatches, bundled, bundledPortMatches } = input
  const spent = new Set(Array.isArray(stored[keys.spent]) ? (stored[keys.spent] as unknown[]) : [])
  const rawTokens = stored[keys.tokens]
  const tokens: Record<string, unknown> = isJsonObject(rawTokens) ? rawTokens : {}
  const own = typeof tokens[address] === "string" ? tokens[address] : undefined
  const token = tokenOverride ?? own
  const entered = normalizePairingCode(stored[keys.pairing], { allowLegacy })
  const usable = (code: PairingCode | undefined, portOk: boolean) =>
    portOk && code !== undefined && !spent.has(code.code) && !(code.legacy && token !== undefined)

  if (usable(entered, codePortMatches(stored[keys.codePort]))) {
    return { kind: "code", code: entered!, source: "entered" }
  }
  if (token !== undefined && tokenRefusedFor !== address) {
    return { kind: "token", token }
  }
  if (usable(bundled?.code, bundledPortMatches(bundled?.port))) {
    return { kind: "code", code: bundled!.code!, source: "bundled" }
  }
  if (token !== undefined) {
    return { kind: "token", token }
  }
  return undefined
}

/** Records a token under `address` with delete-then-set recency ordering. */
export async function rememberPairingToken(
  storage: StorageAdapter,
  tokensKey: string,
  address: string,
  token: string,
): Promise<void> {
  const stored = await storage.get(tokensKey)
  const rawTokens = stored[tokensKey]
  const tokens: Record<string, unknown> = isJsonObject(rawTokens) ? rawTokens : {}
  const keys = Object.keys(tokens)
  if (tokens[address] === token && keys[keys.length - 1] === address) return
  const reordered = Object.fromEntries(Object.entries(tokens).filter(([key]) => key !== address))
  reordered[address] = token
  await storage.set({ [tokensKey]: reordered })
}

/** Marks a code spent and clears it from the pairing key if it matches. Calls `beforeClear` right before removal. */
export async function spendPairingCode(
  storage: StorageAdapter,
  keys: Pick<StorageKeyMap, "pairing" | "codePort" | "spent">,
  code: string,
  allowLegacy: boolean,
  beforeClear?: () => void,
): Promise<void> {
  const stored = await storage.get([keys.pairing, keys.spent])
  const spent = Array.isArray(stored[keys.spent])
    ? (stored[keys.spent] as unknown[]).filter((value): value is string => typeof value === "string")
    : []
  await storage.set({ [keys.spent]: [...spent.filter((value) => value !== code), code].slice(-20) })
  if (normalizePairingCode(stored[keys.pairing], { allowLegacy })?.code === code) {
    beforeClear?.()
    await storage.remove([keys.pairing, keys.codePort])
  }
}

/** Verifies one inbound pre-auth handshake message (`auth.challenge` or `auth.token`) bound to `route`. */
export async function verifyHandshakeStep(
  pending: PendingHandshake,
  message: JsonObject | undefined,
  route: string,
  allowLegacy: boolean,
): Promise<HandshakeVerifyStep> {
  const params = isJsonObject(message?.params) ? message.params : undefined
  const using = pending.credential

  if (pending.session) {
    if (message?.method !== "auth.token" || !sameSecret(await sessionProof(pending.session.key, "relay"), params?.proof)) {
      return { kind: "refuse", reason: "wrong code proof" }
    }
    const token = await unwrapToken(pending.session.key, params?.wrapped)
    if (token === undefined) return { kind: "refuse", reason: "no token" }
    return { kind: "authenticated", token, relayNonce: pending.session.relayNonce, protocol: pending.protocol }
  }

  const relayNonce = isValidNonce(params?.nonce) ? params.nonce : undefined
  if (message?.method !== "auth.challenge" || relayNonce === undefined) {
    return { kind: "refuse", reason: `unexpected ${String(message?.method ?? message?.id ?? "message")}` }
  }
  const protocol = isJsonObject(params?.protocol) ? params.protocol : pending.protocol

  if (using.kind === "token") {
    const expected = await pairingProof(using.token, "relay", pending.port, relayNonce, pending.nonce, route)
    if (!sameSecret(expected, params?.proof)) return { kind: "refuse", reason: "wrong proof" }
    return { kind: "authenticated", token: using.token, relayNonce, protocol }
  }

  const secret = await pending.ecdh?.secret(params?.ecdh)
  if (!secret || !pending.ecdh) return { kind: "refuse", reason: "no key exchange" }
  const transcript = {
    port: pending.port,
    extensionNonce: pending.nonce,
    relayNonce,
    extensionKey: pending.ecdh.publicKey,
    relayKey: String(params?.ecdh),
  }
  const key = await pairingSessionKey(await pairingCodeMaterial(using.code), secret, transcript, route)

  if (!using.code.legacy) {
    const proof = await sessionProof(key, "extension")
    return { kind: "send_code_proof", proof, session: { key, relayNonce } }
  }
  if (!allowLegacy) return { kind: "refuse", reason: "legacy pairing not allowed" }
  if (!sameSecret(await sessionProof(key, "relay"), params?.proof)) return { kind: "refuse", reason: "wrong proof" }
  const token = await unwrapToken(key, params?.wrapped)
  if (token === undefined) return { kind: "refuse", reason: "no token" }
  return { kind: "authenticated", token, relayNonce, protocol }
}

export type RelayConnectionStatus =
  | "offline"
  | "unpaired"
  | "connecting"
  | "connected"
  | "refused"
  | "disconnected"
  | "replaced"
  | "incompatible"

export type CloseDisposition = {
  readonly status: RelayConnectionStatus
  readonly error: string | null
  readonly shouldReconnect: boolean
  readonly spendCode: boolean
  readonly markTokenRefused: boolean
}

/** Classifies a WebSocket close event into UI status and reconnect policy. Terminal codes NEVER auto-reconnect. */
export function classifyCloseOutcome(input: {
  readonly code: number
  readonly reason: string | null
  readonly wasTrusted: boolean
  readonly credential?: PairingCredential
}): CloseDisposition {
  const { code, reason, wasTrusted, credential } = input
  if (code === closeCodePairingFailed) {
    if (credential?.kind === "code" && !wasTrusted) {
      return {
        status: "refused",
        error: reason || "Pairing code rejected: run `browse pair` for a new code",
        shouldReconnect: false,
        spendCode: true,
        markTokenRefused: false,
      }
    }
    return {
      status: "refused",
      error: reason || "Not paired: run `browse pair` and enter a pairing code",
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: true,
    }
  }
  if (code === closeCodeReplaced) {
    return {
      status: "replaced",
      error: reason || CLOSE_CODES[closeCodeReplaced]!,
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: false,
    }
  }
  if (code === closeCodeIncompatible) {
    return {
      status: "incompatible",
      error: reason || CLOSE_CODES[closeCodeIncompatible]!,
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: false,
    }
  }
  if (code === closeCodeUserDisconnect) {
    return {
      status: "disconnected",
      error: reason || "Disconnected from relay (click Reconnect to connect again)",
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: false,
    }
  }
  if (isTerminalCloseCode(code)) {
    return {
      status: "refused",
      error: reason || CLOSE_CODES[code] || `Connection closed (${code})`,
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: false,
    }
  }
  if (!credential) {
    return {
      status: "unpaired",
      error: null,
      shouldReconnect: false,
      spendCode: false,
      markTokenRefused: false,
    }
  }
  return {
    status: "offline",
    error: reason,
    shouldReconnect: true,
    spendCode: false,
    markTokenRefused: false,
  }
}

export type LocalTarget = { readonly host: string; readonly port: number; readonly address: string }

export type RelayConnectionState = {
  status: RelayConnectionStatus
  address: string
  port: number
  pairing: "none" | "code" | "token"
  browserId: string | null
  browserName: string | null
  lastError: string | null
}

export type RpcHandler = (method: string, params: Record<string, unknown>, isCurrent: () => boolean) => Promise<unknown>

export type RelayConnectionDeps = {
  readonly storage: StorageAdapter
  readonly keys: StorageKeyMap
  readonly route: string
  readonly defaultPort: number
  readonly allowLegacy: boolean
  readonly capabilities: readonly string[]
  readonly parseAddress: (raw: unknown) => LocalTarget | null
  readonly readPairingFile: () => Promise<BundledPairingFile | undefined>
  readonly manifestVersion: () => string
  readonly browserInfo: () => Promise<{ readonly name: string; readonly version: string }>
  readonly createSocket?: (url: string) => WebSocket
  readonly onConnectionReset?: () => void
  readonly onStatusChange?: (state: RelayConnectionState) => void
  readonly handshakeTimeoutMs?: number
  readonly retryDelayFn?: (attempt: number, opened: boolean) => number
}

export function createRelayConnection(deps: RelayConnectionDeps) {
  const enqueueStorage = createStorageQueue()
  const handshakeTimeoutMs = deps.handshakeTimeoutMs ?? CONNECT_TIMEOUT
  const delayFor = deps.retryDelayFn ?? ((attempt: number, opened: boolean) => retryDelay(attempt, opened))
  const makeSocket = deps.createSocket ?? ((url: string) => new WebSocket(url))

  let socket: WebSocket | null = null
  let trustedSocket: WebSocket | null = null
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let reconnectAttempt = 0
  let generation = 0
  let rpcHandler: RpcHandler | null = null
  let suppressNextStorageChange = 0
  let tokenRefusedFor: string | undefined
  let pairingFileCache: BundledPairingFile | undefined | null = null

  const state: RelayConnectionState = {
    status: "offline",
    address: `127.0.0.1:${deps.defaultPort}`,
    port: deps.defaultPort,
    pairing: "none",
    browserId: null,
    browserName: null,
    lastError: null,
  }

  const waiters = new Set<{ after: number; resolve: (snapshot: RelayConnectionState) => void }>()

  function snapshot(): RelayConnectionState {
    return { ...state }
  }

  function settleWaiters(attempt: number) {
    for (const waiter of waiters) {
      if (attempt > waiter.after) {
        waiters.delete(waiter)
        waiter.resolve(snapshot())
      }
    }
  }

  function clearReconnectTimer() {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
  }

  function setStatus(next: RelayConnectionStatus, error: string | null = null) {
    state.status = next
    state.lastError = error
    if (next !== "connected") {
      state.browserId = null
      state.browserName = null
    }
    deps.onStatusChange?.(snapshot())
  }

  async function readBundled(): Promise<BundledPairingFile | undefined> {
    if (pairingFileCache !== null) return pairingFileCache
    const loaded = await deps.readPairingFile().catch(() => undefined)
    if (loaded !== undefined) pairingFileCache = loaded
    return loaded
  }

  async function ensureProfile(): Promise<{ id: string; name?: string }> {
    return enqueueStorage(async () => {
      const stored = await deps.storage.get(deps.keys.profile)
      const existing = stored[deps.keys.profile]
      if (isJsonObject(existing) && typeof existing.id === "string" && existing.id.length > 0) {
        return { id: existing.id, name: typeof existing.name === "string" ? existing.name : undefined }
      }
      const profile = { id: crypto.randomUUID(), name: "browse" }
      await deps.storage.set({ [deps.keys.profile]: profile })
      return profile
    })
  }

  async function resolveTarget(): Promise<LocalTarget> {
    const stored = await deps.storage.get(deps.keys.address)
    const rawAddr = stored[deps.keys.address]
    const saved = typeof rawAddr === "string" && rawAddr.trim() ? deps.parseAddress(rawAddr) : null
    if (saved) return saved
    const bundled = await readBundled()
    if (bundled?.port) {
      return { host: "127.0.0.1", port: bundled.port, address: `127.0.0.1:${bundled.port}` }
    }
    return { host: "127.0.0.1", port: deps.defaultPort, address: `127.0.0.1:${deps.defaultPort}` }
  }

  function sendJson(ws: WebSocket | null, payload: Record<string, unknown>) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      try {
        ws.send(JSON.stringify(payload))
      } catch {}
    }
  }

  function emit(event: string, params: Record<string, unknown>) {
    if (trustedSocket && trustedSocket.readyState === WebSocket.OPEN) {
      sendJson(trustedSocket, { type: "event", event, params })
    }
  }

  function scheduleReconnect(opened: boolean) {
    if (reconnectTimer !== null) return
    const delay = delayFor(reconnectAttempt++, opened)
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null
      void connect()
    }, delay)
  }

  async function connect(): Promise<void> {
    clearReconnectTimer()
    const attempt = ++generation
    const prev = socket
    socket = null
    trustedSocket = null
    deps.onConnectionReset?.()
    if (prev) {
      try {
        prev.close(1000, "Reconnecting")
      } catch {}
    }

    const target = await resolveTarget()
    if (attempt !== generation) return
    state.address = target.address
    state.port = target.port

    const [stored, bundled] = await Promise.all([
      deps.storage.get([deps.keys.pairing, deps.keys.codePort, deps.keys.tokens, deps.keys.spent]),
      readBundled(),
    ])
    if (attempt !== generation) return

    const cred = selectPairingCredential({
      stored,
      keys: deps.keys,
      address: target.address,
      port: target.port,
      allowLegacy: deps.allowLegacy,
      tokenRefusedFor,
      codePortMatches: (storedCodePort) =>
        typeof storedCodePort === "number" ? storedCodePort === target.port : true,
      bundled,
      bundledPortMatches: (bundledPort) => bundledPort === undefined || bundledPort === target.port,
    })
    state.pairing = cred?.kind ?? "none"
    setStatus(cred ? "connecting" : "unpaired", state.lastError)

    let ws: WebSocket
    try {
      ws = makeSocket(`ws://${target.address}${deps.route}`)
    } catch (err) {
      setStatus("offline", String(err))
      settleWaiters(attempt)
      if (cred) scheduleReconnect(false)
      return
    }
    socket = ws

    let opened = false
    let handshake: PendingHandshake | null = null
    let timer: ReturnType<typeof setTimeout> | null = null
    const isCurrent = () => socket === ws && attempt === generation

    const clearTimer = () => {
      if (timer !== null) {
        clearTimeout(timer)
        timer = null
      }
    }

    const failHandshake = (reason: string) => {
      handshake = null
      clearTimer()
      if (!isCurrent()) return
      setStatus("refused", reason)
      if (ws.readyState === WebSocket.OPEN) {
        try {
          ws.close(closeCodePairingFailed, reason)
        } catch {}
      }
    }

    ws.onopen = async () => {
      if (!isCurrent()) return
      opened = true
      if (!cred) {
        sendJson(ws, { method: "protocol", params: { protocolVersion: extensionProtocolVersion, unpaired: true } })
        setStatus("unpaired", null)
        settleWaiters(attempt)
        return
      }

      const [profile, ecdh, info] = await Promise.all([
        ensureProfile(),
        cred.kind === "code" ? ecdhKeyPair() : Promise.resolve(undefined),
        deps.browserInfo().catch(() => ({ name: "Firefox", version: "" })),
      ])
      if (!isCurrent() || ws.readyState !== WebSocket.OPEN) return

      const nonce = randomNonce()
      handshake = { nonce, port: target.port, address: target.address, credential: cred, ecdh }
      timer = setTimeout(() => {
        if (isCurrent() && trustedSocket !== ws) {
          failHandshake("Relay did not complete pairing in time")
        }
      }, handshakeTimeoutMs)

      sendJson(ws, {
        method: "hello",
        params: {
          version: deps.manifestVersion(),
          protocolVersion: extensionProtocolVersion,
          capabilities: [...deps.capabilities],
          profileId: profile.id,
          profileName: profile.name || "browse",
          browser: info.name,
          browserVersion: info.version,
          pairing: {
            nonce,
            mode: cred.kind,
            ...(ecdh ? { ecdh: ecdh.publicKey } : {}),
          },
        },
      })
    }

    ws.onmessage = async (event: MessageEvent) => {
      if (!isCurrent()) return
      const msg = decodeJsonMessage(event.data)
      if (!msg) return

      if (trustedSocket !== ws) {
        if (!handshake) return failHandshake("Unexpected pre-auth message")
        const step = await verifyHandshakeStep(handshake, msg, deps.route, deps.allowLegacy)
        if (!isCurrent() || ws.readyState !== WebSocket.OPEN) return

        if (step.kind === "refuse") return failHandshake(step.reason)
        if (step.kind === "send_code_proof") {
          handshake.session = step.session
          sendJson(ws, { method: "auth.code", params: { proof: step.proof } })
          return
        }

        const active = handshake
        handshake = null
        clearTimer()

        // Re-check generation inside the serialized storage queue so a concurrent unpair/reconnect can NEVER
        // have a late handshake write stale credentials back into storage.
        const saved = await enqueueStorage(async () => {
          if (!isCurrent() || ws.readyState !== WebSocket.OPEN) return false
          await rememberPairingToken(deps.storage, deps.keys.tokens, active.address, step.token)
          if (active.credential.kind === "code") {
            await spendPairingCode(deps.storage, deps.keys, active.credential.code.code, deps.allowLegacy, () => {
              suppressNextStorageChange++
            })
          }
          return true
        })
        if (!saved || !isCurrent() || ws.readyState !== WebSocket.OPEN) return

        const responseProof = await pairingProof(step.token, "extension", active.port, active.nonce, step.relayNonce, deps.route)
        if (!isCurrent() || ws.readyState !== WebSocket.OPEN) return
        sendJson(ws, { method: "auth.response", params: { proof: responseProof } })
        trustedSocket = ws
        tokenRefusedFor = undefined
        state.pairing = "token"
        return
      }

      const ready = decodeRelayReady(msg)
      if (ready) {
        reconnectAttempt = 0
        state.browserId = ready.browserId
        state.browserName = ready.browserName
        setStatus("connected", null)
        settleWaiters(attempt)
        return
      }

      const rpc = decodeRpcRequest(msg)
      if (!rpc || !rpcHandler) return
      const isTrustedCurrent = () => socket === ws && trustedSocket === ws && attempt === generation
      try {
        const result = await rpcHandler(rpc.method, rpc.params, isTrustedCurrent)
        if (isTrustedCurrent()) sendJson(ws, { id: rpc.id, result })
      } catch (err) {
        if (!isTrustedCurrent()) return
        const isObj = err !== null && typeof err === "object"
        const record = isObj ? (err as Record<string, unknown>) : undefined
        const code = record && typeof record.code === "string" && record.code ? record.code : "protocol"
        const message = record && typeof record.message === "string" ? record.message : String(err)
        sendJson(ws, {
          id: rpc.id,
          error: {
            code,
            message,
            name: record && typeof record.name === "string" ? record.name : null,
            stack: record && typeof record.stack === "string" ? record.stack : null,
            isSyntax: Boolean(record && record.isSyntax),
          },
        })
      }
    }

    ws.onclose = async (ev: CloseEvent) => {
      clearTimer()
      const wasTrusted = trustedSocket === ws
      if (trustedSocket === ws) trustedSocket = null
      if (socket !== ws) return
      socket = null
      deps.onConnectionReset?.()

      const code = typeof ev?.code === "number" ? ev.code : 1006
      const reason = typeof ev?.reason === "string" && ev.reason ? ev.reason : null
      const disposition = classifyCloseOutcome({ code, reason, wasTrusted, credential: cred })

      if (disposition.spendCode && cred?.kind === "code") {
        await enqueueStorage(async () => {
          await spendPairingCode(deps.storage, deps.keys, cred.code.code, deps.allowLegacy, () => {
            suppressNextStorageChange++
          })
        }).catch(() => undefined)
      }
      if (disposition.markTokenRefused) {
        tokenRefusedFor = target.address
      }
      if (attempt !== generation) return
      setStatus(disposition.status, disposition.error)
      settleWaiters(attempt)
      if (disposition.shouldReconnect) scheduleReconnect(opened)
    }

    ws.onerror = () => {
      try {
        ws.close()
      } catch {}
    }
  }

  function resetAndConnect() {
    reconnectAttempt = 0
    pairingFileCache = null
    void connect()
  }

  async function connectTo(addressInput: unknown, codeInput: unknown): Promise<{ ok: boolean; error?: string; state?: RelayConnectionState }> {
    const parsed = deps.parseAddress(addressInput)
    if (!parsed) return { ok: false, error: "Relay address must be local (e.g. 127.0.0.1:19988)" }
    const trimmedCode = typeof codeInput === "string" ? codeInput.trim() : ""
    const code = trimmedCode ? normalizePairingCode(trimmedCode, { allowLegacy: deps.allowLegacy }) : undefined
    if (trimmedCode && !code) return { ok: false, error: "Pairing code must be 8 characters (e.g. ABCD-EFGH)" }

    const after = generation
    const outcome = new Promise<RelayConnectionState>((resolve) => {
      const waiter = { after, resolve }
      waiters.add(waiter)
      setTimeout(() => {
        if (waiters.delete(waiter)) resolve(snapshot())
      }, handshakeTimeoutMs + 1_500)
    })

    // Single reconnect owner: write storage once and let handleStorageChanged trigger reconnect when values changed;
    // only call resetAndConnect directly when storage values did not change (mirrors Chrome handshake.ts).
    const changed = await enqueueStorage(async () => {
      const before = await deps.storage.get([deps.keys.address, deps.keys.pairing, deps.keys.codePort, deps.keys.spent])
      if (code) {
        const spent = Array.isArray(before[deps.keys.spent]) ? (before[deps.keys.spent] as unknown[]) : []
        if (spent.includes(code.code)) {
          await deps.storage.set({ [deps.keys.spent]: spent.filter((v) => v !== code.code) })
        }
      }
      const nextChanged =
        before[deps.keys.address] !== parsed.address ||
        (code !== undefined && (before[deps.keys.pairing] !== code.code || before[deps.keys.codePort] !== parsed.port))
      const update: Record<string, unknown> = { [deps.keys.address]: parsed.address }
      if (code) {
        update[deps.keys.pairing] = code.code
        update[deps.keys.codePort] = parsed.port
      }
      tokenRefusedFor = undefined
      if (nextChanged) {
        await deps.storage.set(update)
      }
      return nextChanged
    })

    if (!changed) {
      resetAndConnect()
    }
    const settled = await outcome
    return { ok: settled.status === "connected", state: settled }
  }

  async function unpair(): Promise<{ ok: true }> {
    // 1. Invalidate any in-flight handshake BEFORE modifying storage so no late handshake can re-write credentials.
    const attempt = ++generation
    clearReconnectTimer()
    const prev = socket
    socket = null
    trustedSocket = null
    deps.onConnectionReset?.()
    if (prev) {
      try {
        prev.close(1000, "Unpaired")
      } catch {}
    }

    // 2. Serialize removal of token and pending code.
    await enqueueStorage(async () => {
      const target = await resolveTarget()
      const stored = await deps.storage.get([deps.keys.tokens, deps.keys.pairing, deps.keys.codePort])
      const rawTokens = stored[deps.keys.tokens]
      const tokens: Record<string, unknown> = isJsonObject(rawTokens) ? { ...rawTokens } : {}
      delete tokens[target.address]
      await deps.storage.set({ [deps.keys.tokens]: tokens })
      if (stored[deps.keys.pairing] !== undefined || stored[deps.keys.codePort] !== undefined) {
        suppressNextStorageChange++
        await deps.storage.remove([deps.keys.pairing, deps.keys.codePort])
      }
    })

    if (attempt !== generation) return { ok: true }
    tokenRefusedFor = undefined
    state.pairing = "none"
    setStatus("unpaired", null)
    settleWaiters(attempt)
    return { ok: true }
  }

  function handleStorageChanged(changes: Record<string, { newValue?: unknown }>, area: string) {
    if (area !== "local") return
    const pairingChanged = deps.keys.pairing in changes
    const addressChanged = deps.keys.address in changes
    if (!pairingChanged && !addressChanged) return
    if (!addressChanged && pairingChanged && changes[deps.keys.pairing]?.newValue === undefined && suppressNextStorageChange > 0) {
      suppressNextStorageChange--
      return
    }
    resetAndConnect()
  }

  function start(onRpc: RpcHandler) {
    rpcHandler = onRpc
    void connect()
  }

  return {
    start,
    emit,
    getStatus: snapshot,
    connectTo,
    reconnect: resetAndConnect,
    unpair,
    handleStorageChanged,
    getGeneration: () => generation,
    isConnected: () => trustedSocket !== null && trustedSocket.readyState === WebSocket.OPEN,
  }
}