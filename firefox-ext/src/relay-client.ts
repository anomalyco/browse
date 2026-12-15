// Firefox WebExtension adapter over the shared `src/shared/connection.ts` relay state machine.
// Enforces loopback-only relay addresses and preserves Firefox's `bfx*` storage keys.

import {
  createRelayConnection,
  type BundledPairingFile,
  type LocalTarget,
  type RelayConnectionState,
  type RpcHandler,
  type StorageKeyMap,
} from "../../src/shared/connection"
import { normalizePairingCode } from "../../src/shared/pairing"
import {
  defaultRelayPort,
  extensionCapabilityFfextHelpers,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  firefoxExtensionRoute,
  isJsonObject,
} from "../../src/shared/wire"

import { ffBrowser } from "./browser"

const PAIRING_FILE = "relay-pairing.json"

export const FIREFOX_STORAGE_KEYS: StorageKeyMap = {
  profile: "bfxProfile",
  address: "bfxRelayAddress",
  tokens: "bfxTokens",
  pairing: "bfxPairingCode",
  codePort: "bfxCodePort",
  spent: "bfxSpentCodes",
}

export const FIREFOX_CAPABILITIES = [
  extensionCapabilityTabRelease,
  extensionCapabilityTabWindows,
  extensionCapabilityKeepOpen,
  extensionCapabilityNetQuiet,
  extensionCapabilityFfextHelpers,
] as const

export function parseLocalAddress(raw: unknown): LocalTarget | null {
  const text = typeof raw === "string" ? raw.trim() : ""
  if (!text) return { host: "127.0.0.1", port: defaultRelayPort, address: `127.0.0.1:${defaultRelayPort}` }
  const clean = text.replace(/^wss?:\/\//i, "").replace(/^https?:\/\//i, "").replace(/\/.*$/, "")
  let host = clean
  let port = defaultRelayPort
  if (clean.startsWith("[")) {
    const end = clean.indexOf("]")
    if (end < 0) return null
    host = clean.slice(1, end)
    const rest = clean.slice(end + 1)
    if (rest) {
      if (!rest.startsWith(":")) return null
      port = Number(rest.slice(1))
    }
  } else if (clean.includes(":")) {
    const parts = clean.split(":")
    if (parts.length !== 2) return null
    host = parts[0]!
    port = Number(parts[1]!)
  }
  const lower = host.toLowerCase()
  if (!["127.0.0.1", "localhost", "::1"].includes(lower)) return null
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null
  const normalizedHost = lower === "localhost" ? "127.0.0.1" : lower
  const formatted = normalizedHost === "::1" ? `[::1]:${port}` : `${normalizedHost}:${port}`
  return { host: normalizedHost, port, address: formatted }
}

async function readBundledPairingFile(): Promise<BundledPairingFile | undefined> {
  try {
    const resp = await fetch(ffBrowser().runtime.getURL(PAIRING_FILE))
    if (!resp.ok) return undefined
    const data: unknown = await resp.json()
    if (!isJsonObject(data)) return undefined
    const code = normalizePairingCode(data.code, { allowLegacy: false })
    const port =
      typeof data.port === "number" && Number.isInteger(data.port) && data.port > 0 && data.port <= 65535
        ? data.port
        : undefined
    if (!code && port === undefined) return undefined
    return { ...(code ? { code } : {}), ...(port !== undefined ? { port } : {}) }
  } catch {
    return undefined
  }
}

export type BadgeAppearance = {
  readonly text: string
  readonly color: string
  readonly textColor: string
}

export function computeBadge(status: string, activeAuthorized: boolean, authorizedCount: number): BadgeAppearance {
  if (status === "connected") {
    if (activeAuthorized) return { text: "ON", color: "#16a34a", textColor: "#ffffff" }
    if (authorizedCount > 0) return { text: String(authorizedCount), color: "#3b3b3b", textColor: "#fafafa" }
    return { text: "", color: "#3b3b3b", textColor: "#fafafa" }
  }
  if (
    status === "unpaired" ||
    status === "refused" ||
    status === "incompatible" ||
    status === "replaced" ||
    status === "disconnected"
  ) {
    return { text: "!", color: "#d97706", textColor: "#ffffff" }
  }
  return { text: "", color: "#3b3b3b", textColor: "#fafafa" }
}

export function createFirefoxRelayClient(options: {
  readonly getAuthorizedTabCount: () => number
  readonly isActiveTabAuthorized?: () => Promise<boolean>
  readonly onConnectionReset: () => void
}) {
  let badgeSeq = 0
  const applyBadge = (appearance: BadgeAppearance) => {
    const action = ffBrowser().browserAction
    if (!action?.setBadgeText) return
    void action.setBadgeText({ text: appearance.text }).catch(() => {})
    if (appearance.text) {
      void action.setBadgeBackgroundColor?.({ color: appearance.color }).catch(() => {})
      void action.setBadgeTextColor?.({ color: appearance.textColor }).catch(() => {})
    }
  }

  const updateBadge = (state: RelayConnectionState) => {
    const seq = ++badgeSeq
    const count = options.getAuthorizedTabCount()
    if (state.status !== "connected" || count === 0 || !options.isActiveTabAuthorized) {
      applyBadge(computeBadge(state.status, false, count))
      return
    }
    void options
      .isActiveTabAuthorized()
      .then((activeAuthorized) => {
        if (seq !== badgeSeq) return
        applyBadge(computeBadge(connection.getStatus().status, activeAuthorized, options.getAuthorizedTabCount()))
      })
      .catch(() => {
        if (seq !== badgeSeq) return
        applyBadge(computeBadge(connection.getStatus().status, false, options.getAuthorizedTabCount()))
      })
  }

  const connection = createRelayConnection({
    storage: ffBrowser().storage.local,
    keys: FIREFOX_STORAGE_KEYS,
    route: firefoxExtensionRoute,
    defaultPort: defaultRelayPort,
    allowLegacy: false,
    capabilities: FIREFOX_CAPABILITIES,
    parseAddress: parseLocalAddress,
    readPairingFile: readBundledPairingFile,
    manifestVersion: () => ffBrowser().runtime.getManifest().version,
    browserInfo: async () => {
      try {
        const getBrowserInfo = ffBrowser().runtime.getBrowserInfo
        if (getBrowserInfo) {
          const info = await getBrowserInfo()
          return { name: info?.name || "Firefox", version: info?.version || "" }
        }
      } catch {}
      return { name: "Firefox", version: "" }
    },
    onConnectionReset: options.onConnectionReset,
    onStatusChange: updateBadge,
  })

  ffBrowser().storage.onChanged.addListener((changes, area) => {
    connection.handleStorageChanged(changes, area)
  })

  return {
    start: (onRpc: RpcHandler) => connection.start(onRpc),
    emit: (event: string, params: Record<string, unknown>) => connection.emit(event, params),
    updateBadge: () => updateBadge(connection.getStatus()),
    getStatus: () => connection.getStatus(),
    isConnected: () => connection.isConnected(),
    connectTo: (address: unknown, code: unknown) => connection.connectTo(address, code),
    reconnect: () => connection.reconnect(),
    unpair: () => connection.unpair(),
  }
}