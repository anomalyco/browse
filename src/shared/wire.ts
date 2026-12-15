// Shared wire constants, close-code classification, and runtime decoders for both Chrome and Firefox extensions.
// Checked for parity with rust/crates/browse-relay/src/protocol.rs by scripts/release-check.ts.

export type JsonPrimitive = string | number | boolean | null
export type JsonValue = JsonPrimitive | JsonValue[] | { readonly [key: string]: JsonValue }
export type JsonObject = { readonly [key: string]: JsonValue }

/** Used by extension workers, the relay handshake and the public /version probe. */
export const extensionProtocolVersion = 3
export const extensionRoute = "/extension"
export const firefoxExtensionRoute = "/firefox-extension"

/** The extension can keep a released agent tab open and tracked for idle cleanup (`debugger.detach` release). */
export const extensionCapabilityTabRelease = "tab-release"
/** The extension places a new tab by `newWindow`, `beside` and `follow`, and answers `tabs.windows`. */
export const extensionCapabilityTabWindows = "tab-windows"
/** The extension can hold a tab past its own idle cleanup (`tabs.keepOpen`, `keepOpen` on `tabs.create`). */
export const extensionCapabilityKeepOpen = "keep-open"
/** The extension answers `tabs.pages`: the url and title of tabs whose debugger is detached. */
export const extensionCapabilityTabPages = "tab-pages"
/** The extension answers `net.quiet`: whether an agent tab's network went quiet in the 5 s after its document committed. */
export const extensionCapabilityNetQuiet = "net-quiet"
/** The Firefox WebExtension packages browse's isolated-world helpers + InjectedScript locally at this version. */
export const extensionCapabilityFfextHelpers = "ffext-helpers-v1"
export const firefoxHelperBundleVersion = extensionCapabilityFfextHelpers

/** The relay's default port (rust/crates/browse-relay/src/protocol.rs DEFAULT_PORT). */
export const defaultRelayPort = 19988

/**
 * The ports an unpinned relay falls back to when another program holds 19988, in the order it tries them. Must match
 * rust/crates/browse-relay/src/protocol.rs FALLBACK_PORTS (19989 is Browser Control's, so it is skipped there and here).
 */
export const relayFallbackPorts = [19990, 19991, 19992, 19993, 19994, 19995, 19996, 19997] as const

/** Every port a browse relay can listen on, in the order the extension dials and scans them. */
export const relayPorts: readonly number[] = [defaultRelayPort, ...relayFallbackPorts]

/** A port that can be a browse relay's: the default or a fallback. Anything else is ignored as a pairing hint. */
export const relayPortHint = (value: unknown): number | undefined =>
  typeof value === "number" && relayPorts.includes(value) ? value : undefined

export const CONNECT_TIMEOUT = 10_000
export const BACKOFF_BASE = 500
export const BACKOFF_CAP = 15_000
/** A never-opened socket usually means nothing is listening (or the upgrade was refused or timed out); retries are
 * cheap, and the 30 s reconnect alarm still governs a suspended worker. */
export const BACKOFF_CAP_UNOPENED = 3_000

/** The wait before the next attempt: jittered, and shorter when the last socket never opened. */
export function retryDelay(attempt: number, opened: boolean, random = Math.random()): number {
  const base = Math.min(opened ? BACKOFF_CAP : BACKOFF_CAP_UNOPENED, BACKOFF_BASE * 2 ** attempt)
  return Math.round(base * (0.75 + random * 0.5))
}

/** Explicit user-initiated disconnect (`browse disconnect`), distinct from transient drops. */
export const closeCodeUserDisconnect = 4007

export const CLOSE_CODES: Record<number, string> = {
  1000: "normal",
  1001: "going away",
  1006: "abnormal (no relay, or the connection dropped)",
  1011: "handshake failed",
  4001: "replaced by a newer connection",
  4002: "hello missing or liveness probe failed",
  4003: "protocol incompatible",
  4004: "another browser or profile is connected",
  4005: "relay requires pairing (this extension is too old)",
  4006: "pairing failed",
  [closeCodeUserDisconnect]: "disconnected by user",
}

/** Close codes that represent a deliberate or permanent refusal and MUST NOT trigger automatic reconnection. */
export const TERMINAL_CLOSE_CODES: ReadonlySet<number> = new Set([4001, 4002, 4003, 4004, 4005, 4006, closeCodeUserDisconnect])

export function isTerminalCloseCode(code: number): boolean {
  return TERMINAL_CLOSE_CODES.has(code)
}

export function isJsonObject(value: unknown): value is JsonObject {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

export function isValidNonce(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9_-]{22,128}$/.test(value)
}

export function decodeJsonMessage(raw: unknown): JsonObject | undefined {
  if (typeof raw !== "string") return undefined
  try {
    const parsed: unknown = JSON.parse(raw)
    return isJsonObject(parsed) ? parsed : undefined
  } catch {
    return undefined
  }
}

export type RelayReadyEvent = {
  readonly browserId: string | null
  readonly browserName: string | null
}

export function decodeRelayReady(message: JsonObject): RelayReadyEvent | undefined {
  if (message.type !== "event" || message.event !== "relay.ready" || !isJsonObject(message.params)) return undefined
  return {
    browserId: typeof message.params.browserId === "string" ? message.params.browserId : null,
    browserName: typeof message.params.browserName === "string" ? message.params.browserName : null,
  }
}

export type WireRpcRequest = {
  readonly id: number
  readonly method: string
  readonly params: Record<string, unknown>
}

export function decodeRpcRequest(message: JsonObject): WireRpcRequest | undefined {
  if (typeof message.id !== "number" || !Number.isSafeInteger(message.id) || typeof message.method !== "string") return undefined
  if (message.params !== undefined && !isJsonObject(message.params)) return undefined
  return {
    id: message.id,
    method: message.method,
    params: (message.params ?? {}) as Record<string, unknown>,
  }
}

export const DEFAULT_MAX_REQUEST_BODY_BYTES = 64 * 1024
export const HARD_MAX_REQUEST_BODY_BYTES = 1024 * 1024

export type NetworkCaptureParams = {
  readonly tabId: number
  readonly enabled: boolean
  readonly leaseId: string
  readonly bodies: boolean
  readonly maxBodyBytes: number
}

export function decodeNetworkCaptureParams(params: Record<string, unknown>): NetworkCaptureParams | undefined {
  if (typeof params.tabId !== "number" || !Number.isInteger(params.tabId)) return undefined
  const enabled = Boolean(params.enabled)
  const leaseId = typeof params.leaseId === "string" && params.leaseId.trim() ? params.leaseId.trim() : "default"
  const bodies = params.bodies === true
  const rawCap = typeof params.maxBodyBytes === "number" && Number.isFinite(params.maxBodyBytes) && params.maxBodyBytes > 0
    ? Math.floor(params.maxBodyBytes)
    : DEFAULT_MAX_REQUEST_BODY_BYTES
  const maxBodyBytes = Math.min(rawCap, HARD_MAX_REQUEST_BODY_BYTES)
  return { tabId: params.tabId, enabled, leaseId, bodies, maxBodyBytes }
}