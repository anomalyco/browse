import {
  defaultRelayPort,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityTabPages,
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  extensionProtocolVersion,
  isJsonObject,
  relayPortHint,
  relayPorts,
} from "../../agent-relay/protocol"
import {
  BROWSER_NAME_KEY,
  LABS_PROFILE_NAMES_KEY,
  labToggle,
  RELAY_ADDRESS_KEY,
  relayAddress,
  type AgentRelayStatus,
  type PairingSource,
} from "../../shared/protocol"
import {
  createStorageQueue,
  rememberPairingToken,
  selectPairingCredential,
  spendPairingCode,
  verifyHandshakeStep,
} from "../../shared/connection"
import {
  ecdhKeyPair,
  normalizePairingCode,
  pairingProof,
  randomNonce,
  type PairingCode,
} from "../../shared/pairing"
import { closeCodePairingFailed, decodeJsonMessage, extensionRoute } from "../../shared/wire"
import { DebuggerHub } from "../debugger-hub"
import { TabCleanup } from "../tab-cleanup"
import { relaySnapshot, type RelayContext } from "./context"
import { codePort, relayTarget } from "./discovery"
import { discoveredRelay, shownRelayPort } from "./discovered"
import {
  browserBrand,
  browserName,
  CODE_PORT_KEY,
  CONNECT_TIMEOUT,
  DISCOVERED_KIND_KEY,
  DISCOVERED_PORT_KEY,
  PAIRING_FILE,
  PAIRING_KEY,
  PORT_KEY,
  PROFILE_KEY,
  PROVEN_PORT_KEY,
  SPENT_KEY,
  STORAGE_TIMEOUT_MS,
  text,
  TIMED_OUT,
  TOKENS_KEY,
  withTimeout,
  type Credential,
  type Handshake,
} from "./wire"

declare const __OPENCODE_BROWSER_BUILD__: string

/** A tab's ownership lookup must not hold `ready` on a hung storage read. */
const OWNER_TIMEOUT_MS = 2_000
/** A hung read of the optional unpacked pairing file must not block or poison later reconnects. */
const PAIRING_FILE_TIMEOUT_MS = 2_000

type PairingFile = { readonly code?: PairingCode; readonly port?: number }

/** Everything `hello` needs, gathered before opening the WebSocket so slow storage never burns the relay's deadline. */
export type PreparedHello = {
  readonly profile: { readonly id: string; readonly name?: string }
  readonly credential: Credential
  readonly name: string | undefined
  readonly profileNames: "on" | "off"
  readonly ecdh: Awaited<ReturnType<typeof ecdhKeyPair>> | undefined
}

/**
 * The token a loopback relay on another port may still accept: the most recently stored loopback token for a port
 * browse can listen on (each is a token a relay proved). Storing one moves its key to the end (rememberToken).
 */
function loopbackToken(tokens: Record<string, unknown>): string | undefined {
  let found: string | undefined
  for (const [key, value] of Object.entries(tokens)) {
    if (!key.startsWith("127.0.0.1:") || typeof value !== "string") continue
    if (!relayPorts.includes(Number(key.slice("127.0.0.1:".length)))) continue
    found = value
  }
  return found
}

export function createRelayHandshake(
  ctx: RelayContext,
  ops: {
    readonly beforeAnnounce?: () => Promise<void>
    readonly isPendingRelease?: (tabId: number) => boolean
    readonly onAuthenticated: (current: WebSocket) => void
  },
) {
  /** What each socket pairs with, for its close to say what was refused. */
  const credentials = new WeakMap<WebSocket, Credential>()
  /** The handshake in flight on a socket: this extension's nonce, and the code exchange's state once it started. */
  const handshakes = new WeakMap<WebSocket, Handshake>()
  /** The challenge deadline timer per socket, cleared once paired, refused, or closed. */
  const challengeTimers = new WeakMap<WebSocket, ReturnType<typeof setTimeout>>()
  const clearChallengeTimer = (current: WebSocket) => {
    const timer = challengeTimers.get(current)
    if (timer === undefined) return
    clearTimeout(timer)
    challengeTimers.delete(current)
  }
  /** The relay (`host:port`) that refused this browser's token since the worker started: a code goes first there. */
  let tokenRefused: string | undefined
  /** This worker is removing a used code from storage: that change mustn't restart the connection. */
  let clearingCode = false
  /** The pairing file read in flight, or its result once found. */
  let pairingFileRead: Promise<PairingFile | undefined> | undefined
  /** The file code whose port was applied, so the same code never overrides a later scan. */
  let pairingHintFileCode: string | undefined
  const chromeStorage = {
    get: (keys: string | string[]) => chrome.storage.local.get(keys) as Promise<Record<string, unknown>>,
    set: (items: Record<string, unknown>) => chrome.storage.local.set(items),
    remove: (keys: string | string[]) => chrome.storage.local.remove(keys),
  }
  const storageQueue = createStorageQueue()
  const provenQueue = createStorageQueue()
  const tokenWriteGen = new Map<string, number>()
  let pairingCodeGen = 0
  let provenWriteGen = 0
  let pendingSpend: Promise<void> | undefined
  // Keep mutations strictly serialized (chrome.storage.local has no cancellation, so releasing the queue mid-write
  // would let a delayed write overwrite newer credentials). Bound reads only, cancelling the step before any write;
  // callers bound their own wait on the returned promise with withTimeout.
  const enqueueStorage = <T>(work: (storage: typeof chromeStorage) => Promise<T>): Promise<T> =>
    storageQueue(async () => {
      let cancelled = false
      const fenced: typeof chromeStorage = {
        get: async (keys) => {
          if (cancelled) throw new Error("storage cancelled")
          const result = await withTimeout(chromeStorage.get(keys), STORAGE_TIMEOUT_MS)
          if (result === TIMED_OUT) {
            cancelled = true
            throw new Error("storage read timed out")
          }
          if (cancelled) throw new Error("storage cancelled")
          return result
        },
        set: async (items) => {
          if (cancelled) throw new Error("storage cancelled")
          await chromeStorage.set(items)
        },
        remove: async (keys) => {
          if (cancelled) throw new Error("storage cancelled")
          await chromeStorage.remove(keys)
        },
      }
      return await work(fenced)
    })
  const chromeKeys = { pairing: PAIRING_KEY, codePort: CODE_PORT_KEY, tokens: TOKENS_KEY, spent: SPENT_KEY }

  /**
   * Waiters for how the next connection attempt ends (`connectTo` on the status page), each with the generation it
   * waits past, so the close of the connection it replaced doesn't answer for the new one.
   */
  const outcomes = new Set<{ after: number; resolve: (status: AgentRelayStatus) => void }>()
  /** `outcome`: what the attempt led to when it differs from the status it leaves (a presence that reached no relay). */
  const settle = (attempt: number, outcome?: AgentRelayStatus) => {
    const currentStatus = outcome ?? ctx.status
    for (const waiter of outcomes)
      if (attempt > waiter.after) {
        outcomes.delete(waiter)
        waiter.resolve(currentStatus)
      }
  }

  /**
   * The one-time code and relay port install wrote into this unpacked build, if any (cli/src/browser-pairing.ts
   * writeExtensionPairing). Looked for again until found (install may write it while the worker runs), and again on
   * Reconnect or a pairing change.
   */
  const pairingFile = async () => {
    const reading = (pairingFileRead ??= (async (): Promise<PairingFile | undefined> => {
      const controller = new AbortController()
      const load = fetch(chrome.runtime.getURL(PAIRING_FILE), { signal: controller.signal })
        .then((response) => (response.ok ? (response.json() as Promise<unknown>) : undefined))
        .then((value): PairingFile | undefined => {
          if (!isJsonObject(value)) return undefined
          const code = normalizePairingCode(value.code)
          const port = relayPortHint(value.port)
          return code === undefined && port === undefined ? undefined : { ...(code ? { code } : {}), ...(port ? { port } : {}) }
        })
        .catch(() => undefined)
      const result = await withTimeout(load, PAIRING_FILE_TIMEOUT_MS)
      if (result === TIMED_OUT) {
        controller.abort()
        return undefined
      }
      return result
    })())
    const file = await reading
    if (file === undefined && pairingFileRead === reading) pairingFileRead = undefined
    return file
  }

  /**
   * An unspent code in the unpacked build's pairing file names the relay port install wrote it for, so its first
   * attempt goes there. It applies only while that code could be used (not already paired on the target port, no
   * pending typed/link code) and only once per code: a later scan of an already-paired browser is never overridden.
   * A file without a port says nothing, so it never replaces a discovered or proven port.
   */
  const pairingHint = async (isCurrent: () => boolean = () => true) => {
    const stored = await chrome.storage.local.get([
      RELAY_ADDRESS_KEY, PORT_KEY, DISCOVERED_PORT_KEY, DISCOVERED_KIND_KEY, PROVEN_PORT_KEY,
      SPENT_KEY, PAIRING_KEY, TOKENS_KEY,
    ])
    if (!isCurrent()) return
    const target = relayTarget(stored)
    if (!target.automatic) return
    const file = await pairingFile()
    if (!isCurrent() || file?.code === undefined) return
    const code = file.code.code
    if (pairingHintFileCode === code) return
    const spent = new Set(Array.isArray(stored[SPENT_KEY]) ? (stored[SPENT_KEY] as unknown[]) : [])
    if (spent.has(code)) return
    if (normalizePairingCode(stored[PAIRING_KEY]) !== undefined) return
    const tokens = isJsonObject(stored[TOKENS_KEY]) ? stored[TOKENS_KEY] : {}
    if (typeof tokens[`127.0.0.1:${target.port}`] === "string") return
    const port = file.port
    if (port === undefined) return
    ctx.log.add("pairing.port", { port })
    if (relayPortHint(stored[DISCOVERED_PORT_KEY]) === port && stored[DISCOVERED_KIND_KEY] === "hint") {
      pairingHintFileCode = code
      return
    }
    await chrome.storage.local.set({
      [DISCOVERED_PORT_KEY]: port,
      [DISCOVERED_KIND_KEY]: "hint",
    })
    if (isCurrent()) pairingHintFileCode = code
  }

  /**
   * What the next connection pairs with: a code the user entered (or install's link brought), else this browser's
   * token for the relay, else the code install wrote into this unpacked build (only for this computer's relay, and
   * only once), else the token again even though the relay refused it (it may have been a relay that isn't ours).
   * A code only goes to the port it was given for: one found by scanning is a different relay, and its refusal would
   * burn the code. The token's proof is bound to the port, so trying one that moved ports is safe.
   */
  const credential = async (isCurrent: () => boolean = () => true): Promise<Credential | undefined> => {
    const { host, port, automatic } = ctx
    const address = `${host}:${port}`
    const local = host === "127.0.0.1"
    const stored = await chrome.storage.local.get([PAIRING_KEY, TOKENS_KEY, SPENT_KEY, CODE_PORT_KEY])
    const tokens = isJsonObject(stored[TOKENS_KEY]) ? stored[TOKENS_KEY] : {}
    const own = typeof tokens[address] === "string" ? tokens[address] : undefined
    // A fallback only moves an automatic connection to a browse port; an explicit port's token is its own key only.
    const tokenOverride = local && automatic ? (loopbackToken(tokens) ?? own) : own
    const file = local ? await pairingFile() : undefined
    const next: Credential | undefined = selectPairingCredential({
      stored,
      keys: chromeKeys,
      address,
      port,
      allowLegacy: true,
      tokenRefusedFor: tokenRefused,
      tokenOverride,
      codePortMatches: (storedCodePort) => !automatic || port === codePort(storedCodePort),
      bundled: file,
      bundledPortMatches: (bundledPort) => !automatic || port === (bundledPort ?? defaultRelayPort),
    })
    const source: PairingSource = next?.kind ?? "none"
    if (isCurrent() && (source !== ctx.pairing.source || ctx.pairing.unpacked !== (file?.code !== undefined))) {
      ctx.pairing.source = source
      ctx.pairing.unpacked = file?.code !== undefined
      ctx.notify()
    }
    return next
  }

  /** A code that was tried is never tried again; one entered is removed (without restarting the connection). */
  const spendCode = (code: string) =>
    enqueueStorage(async (storage) => {
      const gen = pairingCodeGen
      await spendPairingCode(
        {
          ...storage,
          // Re-verify PAIRING_KEY right before removal so a delayed spent-list write cannot delete a newly entered code.
          remove: async (keys) => {
            if (pairingCodeGen !== gen) return
            const latest = await storage.get(PAIRING_KEY)
            if (pairingCodeGen !== gen || normalizePairingCode(latest[PAIRING_KEY])?.code !== code) return
            clearingCode = true
            try {
              await storage.remove(keys)
            } catch (error) {
              clearingCode = false
              throw error
            }
          },
        },
        chromeKeys,
        code,
        true,
      )
    })

  /** Gathers profile, display name, labs, and any ECDH key before the socket opens so `hello` sends without awaiting. */
  const prepareHello = async (using: Credential, isCurrent: () => boolean = () => true): Promise<PreparedHello | undefined> => {
    const [stored, name, ecdh] = await Promise.all([
      chrome.storage.local.get([PROFILE_KEY, LABS_PROFILE_NAMES_KEY]),
      browserName(),
      using.kind === "code" ? ecdhKeyPair() : Promise.resolve(undefined),
    ])
    if (!isCurrent()) return undefined
    const saved = stored[PROFILE_KEY] as { id: string; name?: string } | undefined
    const profile = saved ?? { id: crypto.randomUUID() }
    if (!saved) {
      await chrome.storage.local.set({ [PROFILE_KEY]: profile })
      if (!isCurrent()) return undefined
    }
    return { profile, credential: using, name, profileNames: labToggle(stored[LABS_PROFILE_NAMES_KEY]), ecdh }
  }

  /**
   * Opens the pairing handshake synchronously on an open socket: the hello carries a fresh nonce (and, to exchange a
   * code, an ECDH public key), and nothing the relay sends is obeyed until it proved it holds this browser's token or
   * knows the code (`verify`).
   */
  const hello = (current: WebSocket, prepared: PreparedHello) => {
    if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
    const { profile, credential: using, name, profileNames, ecdh } = prepared
    const nonce = randomNonce()
    // The proofs are bound to the port this socket dialled (see pairing.ts).
    handshakes.set(current, {
      nonce,
      port: Number(new URL(current.url).port),
      credential: using,
      ...(ecdh ? { ecdh } : {}),
    })
    credentials.set(current, using)
    // An older relay waits for commands it never gets; one that doesn't pair in time isn't ours.
    challengeTimers.set(
      current,
      setTimeout(() => {
        challengeTimers.delete(current)
        if (ctx.socket === current && current.readyState === WebSocket.OPEN && !ctx.trusted.has(current)) {
          ctx.log.add("pairing.rejected", { reason: "no challenge" })
          current.close(closeCodePairingFailed, "Relay did not pair")
        }
      }, CONNECT_TIMEOUT),
    )
    const mode = using.kind === "token" ? "token" : using.code.legacy ? "legacy" : "code"
    if (using.kind === "code") ctx.log.add("pairing.code", { source: using.source, legacy: using.code.legacy })
    current.send(
      JSON.stringify({
        method: "hello",
        params: {
          version: chrome.runtime.getManifest().version,
          build: __OPENCODE_BROWSER_BUILD__,
          protocolVersion: extensionProtocolVersion,
          // Optional additions an older relay ignores. `tab-release` keeps an agent tab open (and on idle cleanup)
          // when a relay releases it instead of closing it. `tab-windows` places a new tab by `newWindow`, `beside`
          // and `follow`, and says which window tabs are in (`tabs.windows`); `keep-open` lets a relay hold a tab
          // past idle cleanup; `tab-pages` says where tabs are (`tabs.pages`) while their debugger is detached;
          // `net-quiet` answers `net.quiet` for a young document.
          capabilities: [
            extensionCapabilityTabRelease,
            extensionCapabilityTabWindows,
            extensionCapabilityKeepOpen,
            extensionCapabilityTabPages,
            extensionCapabilityNetQuiet,
          ],
          profileId: profile.id,
          profileName: profile.name ?? "browse",
          // What agents call this browser: the name set on the status page, else the relay names it from these
          // and the computer ("Chrome on MacBook").
          browser: browserBrand(),
          ...(name ? { name } : {}),
          // Labs: with no name set, a relay on this computer names the browser after its profile ("Chrome – Work").
          ...(profileNames === "on" ? { labs: { profileNames } } : {}),
          pairing: { nonce, mode, ...(ecdh ? { ecdh: ecdh.publicKey } : {}) },
        },
      }),
    )
  }

  /** Keeps the token a code was exchanged for, and spends the code. */
  const adoptToken = async (token: string, code: PairingCode, address: string) => {
    await rememberToken(token, address)
    await spendCode(code.code)
    tokenRefused = undefined
    ctx.pairing.codeRejected = false
    ctx.log.add("pairing.token", { legacy: code.legacy })
  }

  /**
   * Stores this browser's token under the address it just connected to. The key moves to the end so the next
   * fallback prefers the token stored most recently. A relay found on a new port keeps the token it already proved;
   * the proof is bound to the port, so a wrong relay simply rejects it.
   */
  const rememberToken = (token: string, address = `${ctx.host}:${ctx.port}`) => {
    const gen = (tokenWriteGen.get(address) ?? 0) + 1
    tokenWriteGen.set(address, gen)
    return enqueueStorage(async (storage) => {
      const check = () => {
        if (tokenWriteGen.get(address) !== gen) throw new Error("token write superseded")
      }
      check()
      await rememberPairingToken(
        {
          ...storage,
          set: async (items) => {
            check()
            await storage.set(items)
          },
        },
        TOKENS_KEY,
        address,
        token,
      )
    })
  }

  const rememberProvenPort = (port: number) => {
    const gen = ++provenWriteGen
    return provenQueue(async () => {
      if (provenWriteGen !== gen) return
      await chrome.storage.local.set({ [PROVEN_PORT_KEY]: port })
    })
  }

  /**
   * Checks the relay's proof, answers with this extension's, and only then starts working for it. With a token that's
   * one round; a code takes two (auth.code, then auth.token brings the token masked); the old shared code one, with
   * the token in the challenge (cli/src/browser-pairing.ts).
   */
  const verify = async (current: WebSocket, data: string) => {
    const pending = handshakes.get(current)
    const message = decodeJsonMessage(data)
    const refuse = (reason: string) => {
      handshakes.delete(current)
      clearChallengeTimer(current)
      // An older relay, or a program posing as one on this port: it gets nothing.
      ctx.log.add("pairing.rejected", { reason })
      if (ctx.socket === current && current.readyState === WebSocket.OPEN)
        current.close(closeCodePairingFailed, "Relay failed pairing")
    }
    if (!pending) return refuse(`unexpected ${String(message?.method ?? message?.id ?? "message")}`)
    const using = pending.credential
    const step = await verifyHandshakeStep(
      { ...pending, address: `${ctx.host}:${pending.port}` },
      message,
      extensionRoute,
      true,
    )
    if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
    if (step.kind === "refuse") return refuse(step.reason)
    const challengeParams = message?.method === "auth.challenge" && isJsonObject(message.params) ? message.params : undefined
    if (Array.isArray(challengeParams?.capabilities))
      pending.capabilities = challengeParams.capabilities.filter((cap): cap is string => typeof cap === "string")
    if (step.kind === "send_code_proof") {
      if (isJsonObject(challengeParams?.protocol)) pending.protocol = challengeParams.protocol
      pending.session = step.session
      current.send(JSON.stringify({ method: "auth.code", params: { proof: step.proof } }))
      return
    }
    if (step.protocol) pending.protocol = step.protocol
    handshakes.delete(current)
    const logStorageError = (error: unknown) => ctx.log.add("pairing.storage.error", { error: text(error) })
    const address = `${ctx.host}:${pending.port}`
    // Persist a newly exchanged token before finishing auth, bounded so a stalled storage call cannot blow the relay's
    // 10 s pre-auth deadline or be misreported as a pairing failure. Never authenticate with an unpersisted token:
    // close with 1000 (browsers throw InvalidAccessError on 1011; avoid 4006 so the code is not marked rejected
    // and a later retry can pick up a delayed write).
    if (using.kind === "code") {
      const adopted = await withTimeout(
        adoptToken(step.token, using.code, address).then(
          () => true as const,
          (error: unknown) => {
            logStorageError(error)
            return false as const
          },
        ),
        STORAGE_TIMEOUT_MS,
      )
      if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
      if (adopted !== true) {
        if (adopted === TIMED_OUT) ctx.log.add("pairing.storage.error", { error: "adoptToken timed out" })
        clearChallengeTimer(current)
        current.close(1000, "Could not store pairing token")
        return
      }
    }
    const proof = await pairingProof(step.token, "extension", pending.port, pending.nonce, step.relayNonce)
    if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
    current.send(JSON.stringify({ method: "auth.response", params: { proof } }))
    // Mark trusted before any post-auth await: the relay may send messages as soon as auth.response arrives, and
    // handshakes.delete(current) already ran above.
    clearChallengeTimer(current)
    ctx.relayCapabilities.set(current, new Set(pending.capabilities ?? []))
    ctx.trusted.add(current)
    tokenRefused = undefined
    ctx.pairing.codeRejected = false
    // The protocols the relay speaks (newer relays say): outside them, the relay keeps this connection but sends no
    // work, so show which side to update instead of "connected".
    const range = pending.protocol
    ctx.pairing.skew =
      typeof range?.version === "number" && extensionProtocolVersion > range.version
        ? "update-cli"
        : typeof range?.min === "number" && extensionProtocolVersion < range.min
          ? "update-extension"
          : undefined
    ctx.log.add("pairing.ok", { source: using.kind })
    // Start bounded post-auth persistence alongside pending-release restore and per-tab ownership lookups so neither a
    // stalled storage call nor N attached tabs can stall `ready` indefinitely.
    const persistToken =
      using.kind === "token"
        ? withTimeout(rememberToken(step.token, address).catch(logStorageError), STORAGE_TIMEOUT_MS)
        : Promise.resolve(undefined)
    // Only this computer's automatic connection makes a port proven: a remote relay and the PORT_KEY dev pin are
    // dialled exactly as given, so they must not overwrite the port the form and scans treat as proven.
    const persistProven =
      ctx.automatic && ctx.host === "127.0.0.1"
        ? withTimeout(rememberProvenPort(pending.port).catch(logStorageError), STORAGE_TIMEOUT_MS)
        : Promise.resolve(undefined)
    // Wait for any queued offline take-backs restored from session storage so they are never re-announced. Bound the
    // wait and fail closed (omit inventory) if pending-release state cannot be read in time.
    const pendingOutcome = ops.beforeAnnounce
      ? await withTimeout(
          ops.beforeAnnounce().then(
            () => true as const,
            (error: unknown) => {
              logStorageError(error)
              return false as const
            },
          ),
          STORAGE_TIMEOUT_MS,
        )
      : true
    if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
    // Tabs an agent opened say so: a relay that can't match one to a session after a restart releases it rather
    // than closing it, and a released tab stays tracked so the user's idle-cleanup setting decides when it goes.
    // Only announce tabs whose debugger is actually attached: a tab temporarily detached during a waiting handoff
    // stays in relayTabs so Continue/toolbar still work, and announcing it as attached would fail Page.enable on
    // reconnect and close it.
    const canAnnounce = (tabId: number) => !ctx.revokedTabs.has(tabId) && !ops.isPendingRelease?.(tabId)
    const liveAttached = new Set(DebuggerHub.attachedTabs())
    const candidates =
      pendingOutcome === true ? Array.from(ctx.relayTabs).filter((tabId) => liveAttached.has(tabId) && canAnnounce(tabId)) : []
    if (pendingOutcome === TIMED_OUT) {
      const omitted = Array.from(ctx.relayTabs).filter((tabId) => liveAttached.has(tabId)).length
      ctx.log.add("pairing.storage.error", { error: "pending-release restore timed out", omittedTabs: omitted })
    }
    const [tokenSaved, provenSaved, ownership] = await Promise.all([
      persistToken,
      persistProven,
      Promise.all(
        candidates.map(async (tabId) =>
          // The cleanup tracking says who opened the tab: a tab it doesn't track (or couldn't tell us about) is not an
          // agent's, so the relay releases it rather than closing it.
          (await withTimeout(TabCleanup.isTracked(tabId).catch(() => false), OWNER_TIMEOUT_MS)) === true,
        ),
      ),
    ])
    if (tokenSaved === TIMED_OUT) ctx.log.add("pairing.storage.error", { error: "token persist timed out" })
    if (provenSaved === TIMED_OUT) ctx.log.add("pairing.storage.error", { error: "proven port persist timed out", port: pending.port })
    if (ctx.socket !== current || current.readyState !== WebSocket.OPEN) return
    let announced = 0
    for (let i = 0; i < candidates.length; i++) {
      const tabId = candidates[i]!
      if (!canAnnounce(tabId)) continue
      current.send(JSON.stringify({ method: "debugger.attached", params: { tabId, ...(ownership[i] ? { agent: true } : {}) } }))
      announced++
    }
    current.send(JSON.stringify({ method: "ready" }))
    ctx.log.add("hello", { tabs: announced, protocol: extensionProtocolVersion })
    ops.onAuthenticated(current)
  }

  const onCloseRefusal = (current: WebSocket, code: number) => {
    clearChallengeTimer(current)
    const used = credentials.get(current)
    if (used && !ctx.trusted.has(current) && code === closeCodePairingFailed) {
      const { host, port } = ctx
      if (used.kind === "token") tokenRefused = `${host}:${port}`
      else {
        ctx.pairing.codeRejected = true
        const spending = spendCode(used.code.code)
          .catch(() => undefined)
          .finally(() => {
            if (pendingSpend === spending) pendingSpend = undefined
          })
        pendingSpend = spending
      }
    }
  }

  const onPairingStorageChanged = (changes: Record<string, chrome.storage.StorageChange>, area: string) => {
    const renamed = BROWSER_NAME_KEY in changes || LABS_PROFILE_NAMES_KEY in changes
    if (area !== "local" || !(PAIRING_KEY in changes || RELAY_ADDRESS_KEY in changes || renamed)) return
    if (
      !(RELAY_ADDRESS_KEY in changes) &&
      !renamed &&
      clearingCode &&
      changes[PAIRING_KEY]?.newValue === undefined
    ) {
      clearingCode = false
      return
    }
    if (PAIRING_KEY in changes && changes[PAIRING_KEY]?.newValue !== undefined) {
      pairingCodeGen++
      ctx.pairing.codeRejected = false
    }
    ctx.log.add("pairing.changed")
    pairingFileRead = undefined
    ctx.resetAndConnect("pairing", "Pairing changed")
  }

  const connectTo = async (
    addressInput: string,
    codeInput: string,
  ): Promise<{ status: AgentRelayStatus | "invalid-address" | "invalid-code"; address?: string }> => {
    const address = relayAddress(addressInput)
    if (address === undefined) return { status: "invalid-address" }
    const code = codeInput.trim() === "" ? undefined : normalizePairingCode(codeInput)
    if (codeInput.trim() !== "" && code === undefined) return { status: "invalid-code" }
    const before = await chrome.storage.local.get([
      RELAY_ADDRESS_KEY, PAIRING_KEY, PORT_KEY, DISCOVERED_PORT_KEY, DISCOVERED_KIND_KEY, PROVEN_PORT_KEY,
    ])
    const current = { host: ctx.host, port: ctx.port }
    const automatic = ctx.automatic
    // The port the form shows is not a typed hint when it is submitted unchanged: a code-only form sends the shown
    // address, and treating it as a hint would pin whatever fallback the page happened to display.
    const shownPort = shownRelayPort(automatic, discoveredRelay(before), current.port)
    const typedPort = automatic && address.host === "127.0.0.1" && address.port !== undefined && relayPorts.includes(address.port)
      ? address.port
      : undefined
    const hinted = typedPort !== undefined && (typedPort !== shownPort || before[DISCOVERED_KIND_KEY] === "hint")
      ? typedPort
      : undefined
    const local = address.host === "127.0.0.1" &&
      (address.port === undefined || hinted !== undefined || (automatic && (address.port === current.port || address.port === shownPort)))
    const value = local ? "" : address.port ? `${address.host}:${address.port}` : address.host
    // A code typed without a port must not ride on a port only a scan found: 19988 is where an unpaired extension
    // starts. A relay found by a scan is never given a pairing code (agent-relay/discovery.ts).
    const scannedOnly = automatic && hinted === undefined && code !== undefined && before[DISCOVERED_KIND_KEY] !== "hint"
    const codePort = hinted ?? (scannedOnly
      ? defaultRelayPort
      : relayTarget({
          [RELAY_ADDRESS_KEY]: value,
          [PORT_KEY]: before[PORT_KEY],
          [DISCOVERED_PORT_KEY]: before[DISCOVERED_PORT_KEY],
        }).port)
    const clearDiscovered = scannedOnly && relayPortHint(before[DISCOVERED_PORT_KEY]) !== undefined
    const beforeKind = before[DISCOVERED_KIND_KEY] === "hint" ? "hint" : "scan"
    const changed =
      (before[RELAY_ADDRESS_KEY] ?? "") !== value ||
      (code !== undefined && before[PAIRING_KEY] !== code.code) ||
      (hinted !== undefined && (relayPortHint(before[DISCOVERED_PORT_KEY]) !== hinted || beforeKind !== "hint")) ||
      clearDiscovered
    const outcome = new Promise<AgentRelayStatus>((resolve) => {
      const waiter = { after: ctx.generation, resolve }
      outcomes.add(waiter)
      setTimeout(() => {
        if (outcomes.delete(waiter)) resolve(ctx.status)
      }, CONNECT_TIMEOUT + 2_000)
    })
    ctx.log.add("relay.configure", { address: value || "this computer", code: code !== undefined })
    if (code !== undefined) {
      // Typed again after it was refused: the user wants it tried.
      const spent = (await chrome.storage.local.get(SPENT_KEY))[SPENT_KEY]
      if (Array.isArray(spent))
        await chrome.storage.local.set({ [SPENT_KEY]: spent.filter((entry) => entry !== code.code) })
    }
    // Removed before the write, so the reconnect the write triggers already dials 19988 instead of the scanned port.
    if (clearDiscovered) await chrome.storage.local.remove([DISCOVERED_PORT_KEY, DISCOVERED_KIND_KEY])
    // One write, so storage.onChanged reconnects once.
    if (changed) {
      if (code !== undefined) pairingCodeGen++
      await chrome.storage.local.set({
        [RELAY_ADDRESS_KEY]: value,
        ...(hinted !== undefined
          ? { [DISCOVERED_PORT_KEY]: hinted, [DISCOVERED_KIND_KEY]: "hint" }
          : {}),
        ...(code !== undefined
          ? {
              [PAIRING_KEY]: code.code,
              // The port this save dials: a later scan must never carry the code to a different relay.
              [CODE_PORT_KEY]: codePort,
            }
          : {}),
      })
    } else {
      pairingFileRead = undefined
      tokenRefused = undefined
      ctx.resetAndConnect("user", "Checking the connection")
    }
    const status = await outcome
    if (pendingSpend) await withTimeout(pendingSpend, STORAGE_TIMEOUT_MS)
    return { status, address: relaySnapshot(ctx).relay.address }
  }

  /**
   * A one-time code from install's link (welcome.html#code=…, or `&port=` when the relay isn't on 19988). The port is
   * taken as the discovered port, and as the only port the code may ever be sent to.
   */
  const pairLink = async (input: string, hint?: number) => {
    const code = normalizePairingCode(input)
    if (code === undefined || code.legacy || ctx.status === "connected") return false
    const port = relayPortHint(hint)
    ctx.log.add("pairing.link")
    const stored = await chrome.storage.local.get([RELAY_ADDRESS_KEY, PAIRING_KEY])
    const saved = relayAddress(stored[RELAY_ADDRESS_KEY])
    // A link with no browse-range port is still for this computer. Keep a saved loopback address only when it pins a
    // port outside the relay range (OPENCODE_BROWSER_PORT=9222, say): that browser is deliberately pinned there. Every
    // other address (remote, or an in-range loopback) is cleared so the link dials its port or 19988.
    const keepPinned = port === undefined && saved?.host === "127.0.0.1" &&
      saved.port !== undefined && !relayPorts.includes(saved.port)
    const address = keepPinned ? stored[RELAY_ADDRESS_KEY] as string : ""
    // A link without a port is for 19988. Drop a port only a scan found first, so the reconnect this write triggers
    // dials 19988 with the code instead of carrying it to whatever answered a scan.
    if (port === undefined) await chrome.storage.local.remove([DISCOVERED_PORT_KEY, DISCOVERED_KIND_KEY])
    pairingCodeGen++
    await chrome.storage.local.set({
      [RELAY_ADDRESS_KEY]: address,
      [PAIRING_KEY]: code.code,
      // The port this code is for: never a later scan's, nor whatever port is in use when the code is tried.
      [CODE_PORT_KEY]: port ?? defaultRelayPort,
      ...(port !== undefined ? { [DISCOVERED_PORT_KEY]: port, [DISCOVERED_KIND_KEY]: "hint" } : {}),
    })
    // The write reconnects through storage.onChanged; only an unchanged address and code need the explicit nudge.
    if ((stored[RELAY_ADDRESS_KEY] ?? "") === address && stored[PAIRING_KEY] === code.code)
      ctx.resetAndConnect("pairing", "Pairing changed")
    return true
  }

  const reconnect = () => {
    ctx.log.add("reconnect.requested")
    pairingFileRead = undefined
    tokenRefused = undefined
    ctx.resetAndConnect("user")
  }

  return {
    settle,
    credential,
    pairingHint,
    prepareHello,
    hello,
    verify,
    onCloseRefusal,
    onPairingStorageChanged,
    connectTo,
    pairLink,
    reconnect,
  }
}
