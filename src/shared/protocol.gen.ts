// Generated from protocol.json by scripts/gen-tables.ts. Do not edit.

export const extensionProtocolVersion = 3
export const minExtensionProtocolVersion = 3
export const pairingScheme = "opencode-browser-pairing-v3"
export const publicStoreId = "mfnicocicmmlkpjnaffgihfjhdgjkdjg"
export const unpackedExtensionId = "afeafocngkodbmaipcngoamamfmekgfo"
export const firefoxExtensionId = "browse@anoma.ly"
export const unpackedReloadAdvice = "Reload browse on your browser's extensions page (↻)."
export const defaultRelayPort = 19988
export const relayFallbackPorts = [19990, 19991, 19992, 19993, 19994, 19995, 19996, 19997] as const
export const extensionRoute = "/extension"
export const firefoxExtensionRoute = "/firefox-extension"

export const extensionCapabilityTabRelease = "tab-release"
export const extensionCapabilityTabWindows = "tab-windows"
export const extensionCapabilityKeepOpen = "keep-open"
export const extensionCapabilityTabPages = "tab-pages"
export const extensionCapabilityNetQuiet = "net-quiet"
export const extensionCapabilityFfextHelpers = "ffext-helpers-v1"
export const extensionCapabilityToolbarIntent = "toolbar-intent"

export const closeCodeReplaced = 4001
export const closeCodeHelloOrLiveness = 4002
export const closeCodeIncompatible = 4003
export const closeCodeConflict = 4004
export const closeCodePairingRequired = 4005
export const closeCodePairingFailed = 4006
export const closeCodeUserDisconnect = 4007
export const protocolCloseCodes: Record<number, string> = {
  4001: "replaced by a newer connection",
  4002: "hello missing or liveness probe failed",
  4003: "protocol incompatible",
  4004: "another browser or profile is connected",
  4005: "relay requires pairing (this extension is too old)",
  4006: "pairing failed",
  4007: "disconnected by user",
}
export const terminalCloseCodes = [4001, 4002, 4003, 4004, 4005, 4006, 4007] as const

export const wireErrorCodes = ["missing_tab", "already_attached", "foreign_debugger", "protected_ui", "unattachable", "not_attached", "detached", "timeout", "nav_detached", "crashed", "disconnected", "overloaded", "unsupported", "protocol"] as const
export type WireErrorCode = (typeof wireErrorCodes)[number]
export const internalSchemes = ["chrome", "chrome-extension", "chrome-untrusted", "chrome-search", "devtools", "edge", "brave", "opera", "vivaldi"] as const
export const restrictedSchemes = ["file", "chrome", "chrome-extension", "chrome-untrusted", "chrome-search", "devtools", "view-source", "edge", "brave", "opera", "vivaldi", "filesystem"] as const
export const webSchemes = ["http", "https", "about", "data", "blob", "file", "view-source"] as const
export const storeHosts = ["chromewebstore.google.com", "chrome.google.com/webstore"] as const
