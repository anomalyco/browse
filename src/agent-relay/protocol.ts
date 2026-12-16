// The extension side of the browse relay's protocol (version 3). The Rust relay
// (rust/crates/browse-relay/src/protocol.rs) runs agent sessions for the browse MCP server and CLI, and drives tabs
// through this extension. Checked for parity with Rust by scripts/release-check.ts.

export {
  closeCodeUserDisconnect,
  defaultRelayPort,
  extensionCapabilityFfextHelpers,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityTabPages,
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  extensionProtocolVersion,
  extensionRoute,
  firefoxExtensionRoute,
  firefoxHelperBundleVersion,
  isJsonObject,
  relayFallbackPorts,
  relayPortHint,
  relayPorts,
  type JsonObject,
} from "../shared/wire"
import { isJsonObject, type JsonObject } from "../shared/wire"

export const unpackedExtensionId = "afeafocngkodbmaipcngoamamfmekgfo"
export const unpackedReloadAdvice = "Reload browse on your browser's extensions page (↻)."
// A close reason, not an RPC. Older workers just see extension-older; newer workers verify the build locally.
export const checkoutReloadPrefix = "Extension protocol incompatible: extension-older; reload "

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
  "tabs.focus",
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