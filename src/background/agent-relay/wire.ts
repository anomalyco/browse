import { isJsonObject, type JsonObject } from "../../agent-relay/protocol"
import { autoUpdateMode, BROWSER_NAME_KEY, relayInstallMethods, type RelayAutoUpdate, type RelayUpdateFailure } from "../../shared/protocol"
import type { createAgentRelayLog } from "./log"
import type { ecdhKeyPair, PairingCode } from "../../shared/pairing"
import { taggedError, wireErrorOf, type WireErrorPayload } from "../../shared/wire"
export {
  BACKOFF_BASE,
  BACKOFF_CAP,
  BACKOFF_CAP_UNOPENED,
  CLOSE_CODES,
  CONNECT_TIMEOUT,
  retryDelay,
  taggedError,
  wireErrorOf,
  type WireErrorPayload,
} from "../../shared/wire"

export type AgentRelayLog = ReturnType<typeof createAgentRelayLog>

/** Badge text the relay asked for, by tab. */
export type AgentBadge = { text: string; title?: string }

/** What a connection pairs with: this browser's token for the relay, or a code to exchange for one. */
export type Credential = { kind: "token"; token: string } | { kind: "code"; code: PairingCode; source: "entered" | "bundled" }

export type Handshake = {
  nonce: string
  port: number
  credential: Credential
  protocol?: JsonObject
  capabilities?: readonly string[]
  ecdh?: Awaited<ReturnType<typeof ecdhKeyPair>>
  /** A code exchange after this extension proved the code: the session key and the relay's nonce. */
  session?: { key: Uint8Array; relayNonce: string }
}

/** Overrides the relay port, for development and isolated tests. An automatic connection never scans with it set. */
export const PORT_KEY = "agentRelayPort"
/** chrome.storage.local: the port an automatic connection currently dials (a pairing hint, a scan, or the default). */
export const DISCOVERED_PORT_KEY = "agentRelayDiscoveredPort"
/** chrome.storage.local: how that port was found, "hint" (link, file, typed address) or "scan". Missing reads as scan. */
export const DISCOVERED_KIND_KEY = "agentRelayDiscoveredKind"
/** chrome.storage.local: the port whose relay completed its HMAC proof here; only that makes a scanned port trusted. */
export const PROVEN_PORT_KEY = "agentRelayProvenPort"
/** chrome.storage.local: the port a pending pairing code was given for; it is never sent to another one. */
export const CODE_PORT_KEY = "agentRelayCodePort"
export const PROFILE_KEY = "agentRelayProfile"
/** chrome.storage.session: each agent session's tab group, so a worker restart keeps a session's tabs in one group. */
export const SESSION_GROUPS_KEY = "agentSessionGroups"
/**
 * chrome.storage.local: a pairing code to exchange for a token on the next connection, typed on the status page or
 * brought by install's link (welcome.html#code=…). Earlier versions kept their long shared code here; it's exchanged
 * the same way, once.
 */
export const PAIRING_KEY = "agentRelayPairingCode"
/** chrome.storage.local: this browser's token for each relay it paired with, by `host:port` (cli/src/browser-pairing.ts). */
export const TOKENS_KEY = "agentRelayTokens"
/** chrome.storage.local: codes already tried, so a used or refused one (install's, in the folder) isn't tried again. */
export const SPENT_KEY = "agentRelaySpentCodes"
/** Written next to the manifest by `install` for unpacked builds: a one-time code (cli/src/browser-pairing.ts). */
export const PAIRING_FILE = "relay-pairing.json"
export const ALARM = "opencode-browser-relay"
// Relay tab groups end with this marker, which Chrome renders without width: they read like the session
// groups ("opencode", or the agent session's name) but stay distinguishable for cleanup. The shared group (the
// "One shared group for all agents" setting) ends with it twice.
export const GROUP_MARKER = "\u2063"
export const SHARED_MARKER = GROUP_MARKER + GROUP_MARKER
export const GROUP_COLOR = "grey"
export const MAX_RECORDING_BUFFER = 16 * 1024 * 1024
/** The largest message the relay accepts, in bytes (256 MiB, as Playwright's CDP client); kept a little under. */
export const MAX_MESSAGE = 255 * 1024 * 1024
export const KEEPALIVE = 20_000

/** A connection that lasted this long was healthy; the next failure starts the backoff over. */
export const STABLE_AFTER = 5_000
/** CDP commands are frequent; only slow or failed ones go to the log. */
export const SLOW_CDP = 2_000
/** Storage reads and caller waits during startup/pairing must settle well inside the relay's 10 s pre-auth timeout. */
export const STORAGE_TIMEOUT_MS = 3_000
/**
 * Follows the method of a command the debugger detached under, which browse attached again but didn't send twice: it
 * may have run. A caller whose command only reads the page can retry it (INTERRUPTED_COMMAND in snapshot.rs).
 */
export const INTERRUPTED_COMMAND =
  "was cut off when another extension's UI took the debugger; browse is attached again but didn't send it twice, since it may already have run. Check the page before retrying."
/** Followed by the tab's current url; the relay reads it from there (NAVIGATE_DETACHED in relay.rs). */
export const NAVIGATE_DETACHED = "Navigation detached the debugger; the tab is at "
export const ATTACHED_TITLE = "browse · Agents can use this tab. Click to stop."

const GREASE_BRAND = /(?:^|[^a-z])not[^a-z]+a[^a-z]+brand(?:$|[^a-z])/i
const GENERIC_UA = new Set(["Mozilla", "AppleWebKit", "Chrome", "Chromium", "Safari", "Mobile", "Version", "Edg", "OPR", "CriOS", "FxiOS", "HeadlessChrome"])
const BRAND_ALIAS: Record<string, string> = { "Google Chrome": "Chrome", "Microsoft Edge": "Edge" }

/** The browser's own name for the relay to name it by, from UA-CH brands or extra UA tokens. */
export function browserBrand(
  brands: readonly string[] = (navigator as Navigator & { userAgentData?: { brands?: { brand: string }[] } }).userAgentData?.brands?.map((entry) => entry.brand) ?? [],
  userAgent: string = typeof navigator !== "undefined" ? navigator.userAgent ?? "" : "",
): string {
  const clean = brands
    .map((brand) => brand.replace(/\p{Cc}/gu, "").trim().replace(/ Browser$/, ""))
    .filter((brand) => brand && !GREASE_BRAND.test(brand))
    .map((brand) => BRAND_ALIAS[brand] ?? brand)
  const specific = clean.find((brand) => brand !== "Chrome" && brand !== "Chromium")
  if (specific) return specific.slice(0, 40)
  for (const [, token] of userAgent.replace(/\([^)]*\)/g, " ").matchAll(/([A-Za-z][A-Za-z0-9_-]*)\//g)) {
    if (!GENERIC_UA.has(token)) return token.slice(0, 40)
  }
  return clean.includes("Chrome") ? "Chrome" : clean.includes("Chromium") ? "Chromium" : "Chrome"
}

/** The name set on the status page, if any. */
export async function browserName(): Promise<string | undefined> {
  const value = (await chrome.storage.local.get(BROWSER_NAME_KEY))[BROWSER_NAME_KEY]
  return typeof value === "string" && value.trim() ? value.trim().slice(0, 60) : undefined
}

/**
 * JSON for the relay, or undefined when it's larger than the relay accepts (or too large for V8 to serialize at
 * all). Measuring UTF-8 is costly, so it only happens when the text could be over the limit.
 */
export function serialize(message: JsonObject) {
  const data = (() => {
    try {
      return JSON.stringify(message)
    } catch {
      return undefined
    }
  })()
  if (data === undefined) return undefined
  // Each UTF-16 unit is 1-3 UTF-8 bytes, so only the window in between needs measuring.
  if (data.length * 3 <= MAX_MESSAGE) return data
  if (data.length > MAX_MESSAGE) return undefined
  return new TextEncoder().encode(data).byteLength <= MAX_MESSAGE ? data : undefined
}

/** How a handoff notification names the agent: its session's chosen name, else "An agent". */
export function sessionName(sessionId?: string) {
  return autoNamed(sessionId) ? "An agent" : `Agent “${sessionId!.trim()}”`
}

/** Session ids the relay or MCP server made up (mcp-1a2b3c4d, oc-ses_..., quiet-falcon-333), rather than an agent's chosen name. */
export function autoNamed(sessionId: string | undefined) {
  return !sessionId || sessionId.startsWith("oc-") || /^mcp-[0-9a-f]{6,}$/i.test(sessionId) || /^[a-z]+-[a-z]+-\d{3}$/.test(sessionId)
}

/**
 * The tab group's name: the session's name when an agent chose one ("github"), else "Agent · <site>" for the
 * page it is on, else "Agent". The trailing marker identifies the relay's groups.
 */
export function groupTitle(sessionId: string | undefined, url?: string) {
  const host = url && /^https?:/.test(url) ? new URL(url).hostname.replace(/^www\./, "") : undefined
  // Never ending in the marker itself, which would read as the shared group.
  const name = autoNamed(sessionId) ? (host ? `Agent · ${host}` : "Agent") : sessionId!.trim().replace(/\u2063+$/, "")
  return `${name.length > 28 ? `${name.slice(0, 27)}…` : name}${GROUP_MARKER}`
}

export function ownedGroup(title: string | undefined) {
  return !!title?.endsWith(GROUP_MARKER)
}

/** The shared group's title: "Agents · 3", for every agent's tabs in its window. */
export function sharedTitle(count: number) {
  return `Agents · ${count}${SHARED_MARKER}`
}

export function sharedGroup(title: string | undefined) {
  return !!title?.endsWith(SHARED_MARKER)
}

export function sleep(ms: number) {
  return new Promise((resolve) => setTimeout(resolve, ms))
}

export const TIMED_OUT = Symbol("timed out")
/** `work`'s value, or TIMED_OUT after `ms`: a browser call that never settles must not hold an answer. */
export async function withTimeout<T>(work: Promise<T>, ms: number): Promise<T | typeof TIMED_OUT> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<typeof TIMED_OUT>((resolve) => {
    timer = setTimeout(() => resolve(TIMED_OUT), Math.max(0, ms))
  })
  try {
    return await Promise.race([work, timeout])
  } finally {
    clearTimeout(timer)
  }
}

export function text(error: unknown) {
  return error instanceof Error ? error.message : String(error)
}

/** Maps a raw Chrome `chrome.debugger` API error string into a structured `WireErrorPayload` when recognized. */
export function classifyChromeDebuggerError(message: string): WireErrorPayload | undefined {
  const trimmed = message.trim()
  if (/^cannot access a chrome-extension:\/\//i.test(trimmed)) return { code: "protected_ui" }
  if (/^cannot attach to this target\b|^cannot access contents of\b/i.test(trimmed)) return { code: "unattachable" }
  if (/^no tab with (?:given )?id\b|^invalid tab id\b/i.test(trimmed)) return { code: "missing_tab" }
  if (/^(?:another debugger is )?already attached\b/i.test(trimmed)) return { code: "already_attached", ours: false }
  if (/^another debugger (?:is attached|\(devtools)/i.test(trimmed)) return { code: "foreign_debugger" }
  if (/^debugger is not attached(?: to the tab\b|\.?$)/i.test(trimmed)) return { code: "not_attached" }
  if (/^detached while handling command\.?$/i.test(trimmed)) return { code: "detached", interrupted: true }
  if (/^target crashed(?:$|\.|[:\s])/i.test(trimmed)) return { code: "crashed" }
  return undefined
}

/** Maps a raw Chrome `chrome.tabs` API error string into a structured `WireErrorPayload` when recognized. */
export function classifyChromeTabError(message: string): WireErrorPayload | undefined {
  const trimmed = message.trim()
  if (/^no tab with (?:given )?id\b|^invalid tab id\b/i.test(trimmed)) return { code: "missing_tab" }
  if (/^cannot access a chrome-extension:\/\//i.test(trimmed)) return { code: "protected_ui" }
  if (/^cannot access contents of\b/i.test(trimmed)) return { code: "unattachable" }
  return undefined
}

function tagChromeError(error: unknown, classify: (message: string) => WireErrorPayload | undefined): Error {
  if (wireErrorOf(error) && error instanceof Error) return error
  const message = text(error)
  const payload = classify(message)
  return payload ? taggedError(message, payload) : error instanceof Error ? error : new Error(message)
}

export function tagChromeDebuggerError(error: unknown): Error {
  return tagChromeError(error, classifyChromeDebuggerError)
}

export function tagChromeTabError(error: unknown): Error {
  return tagChromeError(error, classifyChromeTabError)
}

export type ErrorReply = { id: number; error: string; err: JsonObject }

/** Builds a v3 RPC error reply: always keeps `error` as a readable string alongside sibling `err` (defaulting to `protocol`). */
export function errorReply(id: number, error: unknown, fallback?: WireErrorPayload): ErrorReply {
  const message = text(error)
  const err: WireErrorPayload = wireErrorOf(error) ?? fallback ?? { code: "protocol", message }
  return { id, error: message, err: err as unknown as JsonObject }
}

export function number(params: JsonObject | undefined, key: string) {
  const value = params?.[key]
  if (typeof value !== "number") throw new Error(`Missing number param: ${key}`)
  return value
}

export function string(params: JsonObject | undefined, key: string) {
  const value = params?.[key]
  if (typeof value !== "string") throw new Error(`Missing string param: ${key}`)
  return value
}

/** The relay's last failed installer attempt, keeping only known fields and values. */
function relayUpdateFailure(input: unknown): RelayUpdateFailure | undefined {
  if (!isJsonObject(input) || typeof input.message !== "string" || typeof input.at !== "string") return undefined
  const version = typeof input.version === "string" && input.version.length <= 100 ? input.version : undefined
  const attempts = typeof input.attempts === "number" && Number.isSafeInteger(input.attempts) && input.attempts > 0 ? input.attempts : undefined
  return { message: input.message.slice(0, 300), at: input.at.slice(0, 100), ...(version ? { version } : {}), ...(attempts ? { attempts } : {}) }
}

/** The relay's update state from `relay.settings`, keeping only known fields and values. */
export function relayAutoUpdate(input: unknown): RelayAutoUpdate | undefined {
  if (!isJsonObject(input)) return undefined
  const install =
    input.install === "binary" || input.install === "npm" || input.install === "npx" || input.install === "checkout"
      ? input.install
      : "other"
  const mode = autoUpdateMode(input.mode)
  const effective = autoUpdateMode(input.effective)
  if (!mode || !effective) return undefined
  const short = (value: unknown, max = 100) => (typeof value === "string" && value.length <= max ? value : undefined)
  const method = relayInstallMethods.find((known) => known === input.method)
  const optional = {
    method,
    updateCommand: short(input.updateCommand, 500),
    cli: short(input.cli),
    overriddenBy: short(input.overriddenBy),
    version: short(input.version),
    channel: short(input.channel),
    latest: short(input.latest),
    latestAt: short(input.latestAt),
    checkedAt: short(input.checkedAt),
    pending: short(input.pending),
    previous: short(input.previous),
    checkFailed: typeof input.checkFailed === "string" && input.checkFailed.length > 0 ? input.checkFailed.slice(0, 300) : undefined,
  }
  const lastError = relayUpdateFailure(input.lastError)
  return {
    install,
    mode,
    effective,
    ...Object.fromEntries(Object.entries(optional).filter(([, value]) => value !== undefined)),
    ...(lastError ? { lastError } : {}),
  }
}
