// The extension side of the browse relay's protocol (version 3). The Rust relay
// (rust/crates/browse-relay/src/protocol.rs) runs agent sessions for the browse MCP server and CLI, and drives tabs
// through this extension. Checked for parity with Rust by scripts/release-check.ts.

type JsonPrimitive = string | number | boolean | null
type JsonValue = JsonPrimitive | JsonValue[] | { readonly [key: string]: JsonValue }
export type JsonObject = { readonly [key: string]: JsonValue }

/** Used by the extension worker, the relay handshake and the public /version probe. */
export const extensionProtocolVersion = 3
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
/** The extension observes browser-managed downloads on agent tabs when Labs downloads is enabled. */
export const extensionCapabilityDownloads = "downloads"

export const unpackedExtensionId = "afeafocngkodbmaipcngoamamfmekgfo"
export const unpackedReloadAdvice = "Reload browse on your browser's extensions page (↻)."
// A close reason, not an RPC. Older workers just see extension-older; newer workers verify the build locally.
export const checkoutReloadPrefix = "Extension protocol incompatible: extension-older; reload "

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

/**
 * Chrome's minimum alarm period. A disconnected extension's MV3 worker sleeps until this alarm fires, so the
 * relay waits at least this long for the extension to reconnect.
 */
export const extensionReconnectAlarmPeriodMs = 30_000

export type PageStatus = {
  readonly state: "attached" | "running" | "waiting"
  readonly owner: "session" | "user"
  readonly sessionId?: string
  readonly readOnly?: boolean
  readonly message?: string
  readonly handoffId?: string
  /** The tab is being recorded: nothing may be drawn in the page, so a handoff notifies instead of showing a card. */
  readonly recording?: boolean
}

const commandMethods = [
  "ping",
  "debugger.attach",
  "debugger.detach",
  "debugger.sendCommand",
  "tabs.create",
  "tabs.remove",
  "tabs.keepOpen",
  "tabs.windows",
  "tabs.pages",
  "net.quiet",
  "tabs.group",
  "tabs.ungroup",
  "action.setAttached",
  "action.setBadge",
  "pageStatus.set",
  "pageStatus.clear",
  "runtime.reload",
  "tabs.cleanup",
  "update.notice",
  "relay.settings",
  "settings.get",
  "settings.set",
] as const

export type ExtensionCommand = {
  readonly id: number
  readonly method: (typeof commandMethods)[number]
  readonly params?: JsonObject
}

export function parseExtensionCommand(input: string | unknown): ExtensionCommand {
  const parsed: unknown = typeof input === "string" ? JSON.parse(input) : input
  if (
    !isJsonObject(parsed) ||
    typeof parsed.id !== "number" ||
    typeof parsed.method !== "string" ||
    !(commandMethods as readonly string[]).includes(parsed.method) ||
    (parsed.params !== undefined && !isJsonObject(parsed.params))
  )
    throw new Error("Invalid extension command")
  return parsed as ExtensionCommand
}

export function isJsonObject(value: unknown): value is JsonObject {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

export function pageStatusFromJson(value: unknown): PageStatus | undefined {
  if (!isJsonObject(value)) return undefined
  const state = value.state
  const owner = value.owner
  if ((state !== "attached" && state !== "running" && state !== "waiting") || (owner !== "session" && owner !== "user"))
    return undefined
  const message = value.message
  const handoffId = value.handoffId
  if (state === "waiting" && (typeof message !== "string" || typeof handoffId !== "string")) return undefined
  return {
    state,
    owner,
    ...(typeof value.sessionId === "string" ? { sessionId: value.sessionId } : {}),
    ...(value.readOnly === true ? { readOnly: true } : {}),
    ...(typeof message === "string" ? { message } : {}),
    ...(typeof handoffId === "string" ? { handoffId } : {}),
    ...(value.recording === true ? { recording: true } : {}),
  }
}
