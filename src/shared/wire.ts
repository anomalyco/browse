// Shared wire constants, close-code classification, and runtime decoders for both Chrome and Firefox extensions.
// Checked for parity with rust/crates/browse-relay/src/protocol.rs by scripts/release-check.ts.

export type JsonPrimitive = string | number | boolean | null
export type JsonValue = JsonPrimitive | JsonValue[] | { readonly [key: string]: JsonValue }
export type JsonObject = { readonly [key: string]: JsonValue }

import {
  closeCodeConflict,
  closeCodeHelloOrLiveness,
  closeCodeIncompatible,
  closeCodePairingFailed,
  closeCodeReplaced,
  closeCodeUserDisconnect,
  defaultRelayPort,
  extensionCapabilityFfextHelpers,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityTabPages,
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  extensionCapabilityToolbarIntent,
  extensionProtocolVersion,
  extensionRoute,
  firefoxExtensionRoute,
  protocolCloseCodes,
  relayFallbackPorts,
  terminalCloseCodes,
  type WireErrorCode,
} from "./protocol.gen"

export {
  closeCodeConflict,
  closeCodeHelloOrLiveness,
  closeCodeIncompatible,
  closeCodePairingFailed,
  closeCodeReplaced,
  closeCodeUserDisconnect,
  defaultRelayPort,
  extensionCapabilityFfextHelpers,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityTabPages,
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  extensionCapabilityToolbarIntent,
  extensionProtocolVersion,
  extensionRoute,
  firefoxExtensionRoute,
  relayFallbackPorts,
  type WireErrorCode,
}
export const firefoxHelperBundleVersion = extensionCapabilityFfextHelpers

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

export const CLOSE_CODES: Record<number, string> = {
  1000: "normal",
  1001: "going away",
  1006: "abnormal (no relay, or the connection dropped)",
  1011: "handshake failed",
  ...protocolCloseCodes,
}

/** Close codes that represent a deliberate or permanent refusal and MUST NOT trigger automatic reconnection. */
export const TERMINAL_CLOSE_CODES: ReadonlySet<number> = new Set(terminalCloseCodes)

/** Structured sibling `err` payload matching `browse_core::WireError` (sent beside the string `error`). */
export type WireErrorPayload =
  | { readonly code: "missing_tab" }
  | { readonly code: "already_attached"; readonly ours?: boolean }
  | { readonly code: "foreign_debugger" }
  | { readonly code: "protected_ui"; readonly interrupted?: boolean; readonly extId?: string }
  | { readonly code: "unattachable"; readonly interrupted?: boolean }
  | { readonly code: "not_attached" }
  | { readonly code: "detached"; readonly interrupted?: boolean; readonly reattached?: boolean }
  | { readonly code: "timeout"; readonly ms?: number }
  | { readonly code: "nav_detached"; readonly url: string; readonly cause?: WireErrorPayload }
  | { readonly code: "crashed" }
  | { readonly code: "disconnected" }
  | { readonly code: "overloaded" }
  | { readonly code: "unsupported"; readonly op?: string }
  | { readonly code: "protocol"; readonly message: string }

type AssertNever<T extends never> = T
export type _WireErrorPayloadExhaustive = [
  AssertNever<Exclude<WireErrorCode, WireErrorPayload["code"]>>,
  AssertNever<Exclude<WireErrorPayload["code"], WireErrorCode>>,
]

const WIRE_ERROR = Symbol("wireError")
type TaggedError = Error & { [WIRE_ERROR]?: WireErrorPayload }

export function taggedError(message: string, err?: WireErrorPayload): Error {
  const error: TaggedError = new Error(message)
  if (err) error[WIRE_ERROR] = err
  return error
}

export function wireErrorOf(error: unknown): WireErrorPayload | undefined {
  return error instanceof Error ? (error as TaggedError)[WIRE_ERROR] : undefined
}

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