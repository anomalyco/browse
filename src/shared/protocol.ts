// Messages between the extension's pages (onboarding.html, settings.html) and the background service worker. The page holds
// one `chrome.runtime.connect({ name: STATUS_PORT })` port and watches the relay connection through it.

import type { PageStatus } from "../agent-relay/protocol"

/** The link to the browse relay, which runs agent sessions for the browse MCP server and CLI. */
export type AgentRelayStatus =
  /** No relay is running yet; the CLI or MCP server starts one on demand. */
  | "offline"
  | "connecting"
  | "connected"
  /** browse in another browser or profile holds the relay's connection. */
  | "conflict"
  /** The relay speaks another protocol version; updating both fixes it. */
  | "incompatible"
  /** Not paired with this relay yet: it needs a code from `browse pair`. */
  | "unpaired"
  /** The relay didn't pair: a wrong or used code, a revoked browser, an older relay, or a program posing as one. */
  | "untrusted"

/** What the next connection pairs with: this browser's token for the relay, a code to exchange for one, or nothing. */
export type PairingSource = "token" | "code" | "none"

export type AgentRelayState = {
  status: AgentRelayStatus
  pairing: PairingSource
  /** Tabs agents use, with their page status when an agent is working or waiting for the user. */
  tabs: { tabId: number; status?: PageStatus }[]
  /** A newer browse on the clone's remote branch, as the relay's update check found it, and the command to update. */
  update?: AgentRelayUpdate
  /** Settings the connected relay's environment variables fix (OPENCODE_BROWSER_AGENT_WINDOW, …). */
  overrides?: RelayOverrides
  /** How the connected relay's install updates (cli/src/auto-update.ts), as it reported it in `relay.settings`. */
  autoUpdate?: RelayAutoUpdate
  /** With status "incompatible": which side is behind, when the relay said (its protocol range, or the 4003 reason). */
  skew?: ProtocolSkew
  /** The relay refused the last pairing code (wrong, used, expired, or too many tries). */
  codeRejected?: boolean
  /** Install wrote a code into this unpacked build, so it pairs with this computer's relay by itself. */
  unpacked?: boolean
  /** Where the extension connects, `localhost:port` or `host:port`, and whether that's another computer. */
  relay: { address: string; remote: boolean }
  /** What the connected relay calls this browser; agents pass `id` to use it when several are connected. */
  browser?: { id: string; name: string }
}

/** chrome.storage.local, set on the status page: this browser's name for agents. Unset: "<browser> on <computer>". */
export const BROWSER_NAME_KEY = "browserName"

/** chrome.storage.local, set on the status page: a relay on another computer, `host` or `host:port`. Unset: this one. */
export const RELAY_ADDRESS_KEY = "agentRelayAddress"
export type RelayAddress = { host: string; port?: number }
/**
 * A typed or stored relay address (`100.64.0.2`, `devbox.tailnet.ts.net:19988`, `[fd7a::1]`, an optional `ws://`), or
 * undefined when it isn't one. Empty means this computer: `{ host: "127.0.0.1" }`.
 */
export function relayAddress(input: unknown): RelayAddress | undefined {
  if (input === undefined || input === null) return { host: "127.0.0.1" }
  if (typeof input !== "string") return undefined
  const value = input.trim().replace(/^wss?:\/\//i, "").replace(/\/(extension)?$/, "")
  if (value === "") return { host: "127.0.0.1" }
  try {
    const url = new URL(`ws://${value}`)
    if (url.username || url.password || url.pathname !== "/" || url.search || url.hash || !url.hostname) return undefined
    // This computer, however it's written.
    const host = url.hostname === "localhost" || url.hostname === "[::1]" ? "127.0.0.1" : url.hostname
    return url.port ? { host, port: Number(url.port) } : { host }
  } catch {
    return undefined
  }
}

/** update-cli: this extension is newer than the relay; update-extension: it's older than the relay supports. */
export type ProtocolSkew = "update-cli" | "update-extension"

export type AutoUpdateMode = "on" | "notify" | "off"
export const autoUpdateMode = (value: unknown): AutoUpdateMode | undefined => (value === "on" || value === "notify" || value === "off" ? value : undefined)
/**
 * How this CLI was installed, as kinds extensions have always known: binary and npm global installs update themselves.
 * Older relays send only npm, checkout or other. A bun, pnpm, yarn or volta global install reads as binary (it updates
 * itself, and `browse update` updates it), a bunx, pnpm dlx or yarn dlx run as npx; `method` names it exactly.
 */
export type RelayInstall = "binary" | "npm" | "npx" | "checkout" | "other"
/** The exact install method a newer relay reports beside `install`. */
export type RelayInstallMethod =
  | "binary"
  | "npm"
  | "bun"
  | "pnpm"
  | "yarn"
  | "volta"
  | "npx"
  | "bunx"
  | "pnpm-dlx"
  | "yarn-dlx"
  | "pacman"
  | "checkout"
  | "other"
export const relayInstallMethods: readonly RelayInstallMethod[] = [
  "binary",
  "npm",
  "bun",
  "pnpm",
  "yarn",
  "volta",
  "npx",
  "bunx",
  "pnpm-dlx",
  "yarn-dlx",
  "pacman",
  "checkout",
  "other",
]
/**
 * Installs that update themselves (the install script's binary, or a global install its package manager updates), whose
 * update mode the options page offers. Bun, pnpm, yarn and volta installs report `install: "binary"` for older pages.
 */
export const selfUpdatingInstall = (update: Pick<RelayAutoUpdate, "install" | "method"> | undefined): boolean =>
  update?.install === "npm" || update?.install === "binary"
/** The last installer attempt that failed, which version it was for, and when. */
export type RelayUpdateFailure = { message: string; at: string; version?: string; attempts?: number }
/** The relay's update state: an npm install updates itself; a checkout updates with `update`. */
export type RelayAutoUpdate = {
  install: RelayInstall
  method?: RelayInstallMethod
  /** The command that updates this install in a terminal (or switches one that can't update to one that can). */
  updateCommand?: string
  /** The command that runs the relay's CLI in a terminal: `browse` for a binary install, `npx @opencode/browse` for npm. */
  cli?: string
  mode: AutoUpdateMode
  effective: AutoUpdateMode
  overriddenBy?: string
  version?: string
  channel?: string
  latest?: string
  /** When the relay first saw `latest` (ISO 8601), so an update that never lands can be noticed. */
  latestAt?: string
  /** When the relay last checked for a release (ISO 8601). */
  checkedAt?: string
  pending?: string
  previous?: string
  lastError?: RelayUpdateFailure
  /** The last background check that failed (no network, a proxy's certificate), cleared by the next check that works. */
  checkFailed?: string
}

/** An optional update that stayed pending this long is told to the user rather than waited on quietly. */
export const AUTO_UPDATE_PENDING_MS = 24 * 60 * 60 * 1000

export type CliUpdateNotice = {
  current: string
  latest: string
  /** Why the CLI is behind: the install can't update itself, updates are off/notify, the last attempt failed, or it stayed pending. */
  reason: "install" | "mode" | "failed" | "pending"
  /** The command that updates this install in a terminal. */
  command: string
}

/**
 * The command that updates a CLI install: the relay's own when it names one; else binary and checkout update in place,
 * npm global and npx install the latest package.
 */
export function cliUpdateCommand(update: Pick<RelayAutoUpdate, "install" | "cli" | "updateCommand">): string {
  if (update.updateCommand?.trim()) return update.updateCommand.trim()
  if (update.install === "npm") return "npm install -g @opencode/browse@latest"
  if (update.install === "npx") return "npx @opencode/browse@latest install"
  return `${update.cli?.trim() || "browse"} update`
}

/** Orders the relay's versions as semver does for these shapes: dev below beta below the release, then by run. */
function versionOrder(value: string): number[] | undefined {
  const match = /^(\d+)\.(\d+)\.(\d+)(?:-(dev|beta)\.(\d+)(?:\.(\d+))?)?$/.exec(value)
  if (!match) return undefined
  const stage = match[4] === undefined ? 2 : match[4] === "beta" ? 1 : 0
  return [Number(match[1]), Number(match[2]), Number(match[3]), stage, Number(match[5] ?? 0), Number(match[6] ?? 0)]
}

/** Whether `latest` names another build than `current`, ordering known version shapes and treating anything else as different. */
export function newerCliVersion(latest: string, current: string): boolean {
  if (latest === current) return false
  const a = versionOrder(latest)
  const b = versionOrder(current)
  if (!a || !b) return true
  for (let index = 0; index < a.length; index++) if (a[index] !== b[index]) return a[index]! > b[index]!
  return false
}

/**
 * The CLI update the status pages and toolbar should mention, or undefined while there's nothing to say. A normal
 * pending auto-update stays quiet: only an install that can't update itself, updates that are off or notify-only, a
 * failed attempt, or a release that stayed uninstalled for a day is told to the user.
 */
export function cliUpdateNotice(update: RelayAutoUpdate | undefined, now = Date.now()): CliUpdateNotice | undefined {
  const { version: current, latest } = update ?? {}
  if (!update || !current || !latest || !newerCliVersion(latest, current)) return undefined
  const failed = update.lastError !== undefined && (update.lastError.version === undefined || update.lastError.version === latest)
  const selfUpdating = update.install === "binary" || update.install === "npm"
  const since = update.latestAt === undefined ? undefined : Date.parse(update.latestAt)
  const stale = since !== undefined && Number.isFinite(since) && now - since > AUTO_UPDATE_PENDING_MS
  const reason = failed ? "failed" : !selfUpdating ? "install" : update.effective !== "on" ? "mode" : stale ? "pending" : undefined
  if (!reason) return undefined
  return { current, latest, reason, command: cliUpdateCommand(update) }
}

export type AgentRelayUpdate = { summary: string; command: string }

/** chrome.runtime.sendMessage request from an extension page; the worker answers with `{ text }`. */
export const AGENT_DIAGNOSTICS = "agents.diagnostics"

/** chrome.storage.local, set on the status page: where agents open new tabs, "current" (default) or "separate". */
export const AGENT_WINDOW_KEY = "agentTabsWindow"
export type AgentWindowPlacement = "current" | "separate"
export const agentWindowPlacement = (value: unknown): AgentWindowPlacement => (value === "separate" ? "separate" : "current")

// The status page's other settings, all in chrome.storage.local. Each applies from the moment it changes (new tabs,
// the next cleanup, the next handoff or input); a missing or unknown value reads as the default.

/** How agent tabs are grouped: one shared group for every agent (default), one group per agent session, or none. */
export const AGENT_GROUPING_KEY = "agentTabsGrouping"
export type AgentGrouping = "session" | "shared" | "none"
export const agentGrouping = (value: unknown): AgentGrouping => (value === "session" || value === "none" ? value : "shared")

/** Whether browse collapses agent groups by itself: "auto" (default), or "off" to leave each group as the user set it. */
export const AGENT_GROUP_COLLAPSE_KEY = "agentTabsGroupCollapse"
export type AgentGroupCollapse = "auto" | "off"
export const agentGroupCollapse = (value: unknown): AgentGroupCollapse => (value === "off" ? "off" : "auto")

/** Minutes an agent tab may sit untouched before it closes; 0 never closes them automatically. */
export const IDLE_MINUTES_KEY = "tabCleanupIdleMinutes"
export const DEFAULT_IDLE_MINUTES = 10
export const idleMinutesSetting = (value: unknown): number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : DEFAULT_IDLE_MINUTES

/** Whether the relay sends human-like input (curved paths, paced keys): "on" (default) or "off". */
export const HUMAN_INPUT_KEY = "humanInput"
export type HumanInput = "on" | "off"
export const humanInput = (value: unknown): HumanInput => (value === "off" ? "off" : "on")

/** Whether tabs agents open are muted: "on", or "off" (default). */
export const MUTE_TABS_KEY = "muteTabs"
export type MuteTabs = "on" | "off"
export const muteTabs = (value: unknown): MuteTabs => (value === "on" ? "on" : "off")

/** When a handoff shows a system notification: only on a recorded tab (default), or on every handoff. */
export const HANDOFF_NOTIFICATIONS_KEY = "handoffNotifications"
export type HandoffNotifications = "recording" | "always"
export const handoffNotifications = (value: unknown): HandoffNotifications => (value === "always" ? "always" : "recording")

/** browse Labs: experimental features, each "off" unless the user turns it on. pdf: agents can save pages as PDF. */
export const LABS_PDF_KEY = "labsPdf"
/** browse Labs: name this browser after its profile ("Chrome – Work") when no name is set. Sent in the hello. */
export const LABS_PROFILE_NAMES_KEY = "labsProfileNames"
/** browse Labs: agents can keep the mouse button pressed for a while (click's `hold`), for long-press controls. */
export const LABS_HOLD_KEY = "labsHold"
/** browse Labs: a page tool that refuses a stale snapshot ref also returns a fresh snapshot, so agents can retry. */
export const LABS_STALE_SNAPSHOT_KEY = "labsStaleSnapshot"
/** browse Labs: agents can narrow the allowed sites of a tab that is already open, a lent one included. */
export const LABS_RESTRICT_TABS_KEY = "labsRestrictTabs"
/** browse Labs: the input tools take eval's `frame` (the <iframe> a selector is in). */
export const LABS_INPUT_FRAME_KEY = "labsInputFrame"
/** browse Labs: navigate and the input tools return the page's outline (or what changed), and so do target errors. */
export const LABS_PAGE_IN_RESULTS_KEY = "labsPageInResults"
/** browse Labs: typing sends Cyrillic and Greek letters as keys on their layout's keys instead of inserting them. */
export const LABS_KEY_LAYOUTS_KEY = "labsKeyLayouts"
/** browse Labs: type takes shiftEnter, which types newlines as Shift+Enter so web chats don't send on the first line. */
export const LABS_SHIFT_ENTER_KEY = "labsShiftEnter"
export type LabToggle = "on" | "off"
export const labToggle = (value: unknown): LabToggle => (value === "on" ? "on" : "off")

/** The settings the relay applies, sent to it after pairing and whenever they change (the `settings` event). */
export type RelaySettings = { humanInput: HumanInput; labs: { pdf: LabToggle; hold: LabToggle; staleSnapshot: LabToggle; restrictTabs: LabToggle; inputFrame: LabToggle; pageInResults: LabToggle; keyLayouts: LabToggle; shiftEnter: LabToggle }; idleMinutes: number }

/** Settings the relay's environment fixes, whatever the status page says (the relay's `relay.settings` answer). */
export type RelayLab = keyof RelaySettings["labs"]
export const RELAY_LABS: readonly RelayLab[] = ["pdf", "hold", "staleSnapshot", "restrictTabs", "inputFrame", "pageInResults", "keyLayouts", "shiftEnter"]
/** What the relay's environment fixes; `labs` are the Labs features OPENCODE_BROWSER_LABS turns on. */
export type RelayOverrides = { agentWindow?: "current" | "separate"; humanInput?: HumanInput; labs?: RelayLab[] }

export const STATUS_PORT = "opencode-browser.status"

export type ToStatusPage =
  | { type: "agents"; state: AgentRelayState }
  | { type: "pairing.link.result"; ok: boolean }
  /** The outcome of `tabs.cleanup`: how many agent tabs closed, and how many stayed (in use, playing audio or busy). */
  | { type: "tabs.cleanup.result"; closed: number; left: number }
  /** The outcome of `relay.connect`: the status the new connection settled on, or why nothing was tried. */
  | { type: "relay.result"; status: AgentRelayStatus | "invalid-address" | "invalid-code"; address?: string }
export type FromStatusPage =
  /** Save the relay address (empty or localhost: this computer) and, when given, a pairing code; reconnect and report how it went. */
  | { type: "relay.connect"; address: string; code: string }
  | { type: "agents.reconnect" }
  | { type: "tabs.cleanup" }
  /** A one-time code from install's link (welcome.html#code=…), and the relay port when it isn't 19988. */
  | { type: "pairing.link"; code: string; port?: number }
  | { type: "autoUpdate.set"; mode: AutoUpdateMode }
