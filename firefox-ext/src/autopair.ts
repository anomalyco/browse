// Zero-copy-paste loopback auto-pairing interceptor (`http://127.0.0.1:<port>/pair#code=XXXX-XXXX`).
// Strictly validates loopback origin, exact `/pair` pathname, valid port, and 8-char Crockford code,
// refuses cross-port hijacking of already-connected extensions, and strips `#code=` immediately.

import { normalizePairingCode } from "../../src/shared/pairing"
import { ffBrowser } from "./browser"

export type AutoPairTarget = {
  readonly host: string
  readonly port: number
  readonly address: string
  readonly code: string
}

const RAW_CODE_SHAPE = /^[0-9A-Za-z]{4}-?[0-9A-Za-z]{4}$/
const ACCEPTABLE_AUTO_PAIR_STATUSES = new Set(["unpaired", "refused", "offline", "disconnected"])
const DEDUP_WINDOW_MS = 5_000

/** Parses a loopback `/pair#code=XXXX-XXXX` URL, or returns null if anything does not match strictly. */
export function parseAutoPairUrl(rawUrl: unknown): AutoPairTarget | null {
  if (typeof rawUrl !== "string" || !rawUrl) return null
  let parsed: URL
  try {
    parsed = new URL(rawUrl)
  } catch {
    return null
  }
  if (parsed.protocol !== "http:") return null
  if (parsed.username || parsed.password) return null
  if (parsed.pathname !== "/pair") return null

  const hostname = parsed.hostname.toLowerCase()
  const isV4 = hostname === "127.0.0.1"
  const isV6 = hostname === "[::1]" || hostname === "::1"
  if (!isV4 && !isV6) return null

  if (!/^\d+$/.test(parsed.port)) return null
  const port = Number(parsed.port)
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null

  if (!parsed.hash.startsWith("#")) return null
  const fragment = new URLSearchParams(parsed.hash.slice(1))
  const rawCode = fragment.get("code")
  if (!rawCode || !RAW_CODE_SHAPE.test(rawCode)) return null
  const norm = normalizePairingCode(rawCode, { allowLegacy: false })
  if (!norm) return null

  const host = isV6 ? "::1" : "127.0.0.1"
  const address = isV6 ? `[::1]:${port}` : `127.0.0.1:${port}`
  return { host, port, address, code: norm.code }
}

/** Prevents a local process on another port from hijacking an already-connected extension. */
export function shouldAcceptAutoPair(
  current: { readonly status: string; readonly address?: string },
  targetAddress: string,
): boolean {
  if (current.address && current.address === targetAddress) return true
  return ACCEPTABLE_AUTO_PAIR_STATUSES.has(current.status)
}

/** Whether a tab URL can be shared with agents (blocks browser-internal and restricted pages). */
export function isShareableTabUrl(rawUrl: string | undefined): boolean {
  if (!rawUrl) return false
  try {
    const parsed = new URL(rawUrl)
    return parsed.protocol === "http:" || parsed.protocol === "https:" || parsed.protocol === "file:"
  } catch {
    return false
  }
}

export type AutoPairDeps = {
  readonly getStatus: () => { readonly status: string; readonly address?: string }
  readonly connectTo: (address: string, code: string) => Promise<unknown>
  readonly redirectTab: (tabId: number, url: string) => Promise<unknown>
  readonly getOptionsUrl: () => string
  readonly now?: () => number
}

export function createAutoPairInterceptor(deps: AutoPairDeps) {
  const seen = new Map<string, number>()
  const now = deps.now ?? (() => Date.now())

  function handleNavigation(tabId: number, rawUrl: unknown, frameId = 0): boolean {
    if (frameId !== 0 || !Number.isInteger(tabId) || tabId < 0) return false
    const parsed = parseAutoPairUrl(rawUrl)
    if (!parsed) return false
    if (!shouldAcceptAutoPair(deps.getStatus(), parsed.address)) return false

    const ts = now()
    for (const [k, at] of seen.entries()) {
      if (ts - at > DEDUP_WINDOW_MS) seen.delete(k)
    }
    const key = `${tabId}:${parsed.address}:${parsed.code}`
    const prev = seen.get(key)
    if (prev !== undefined && ts - prev <= DEDUP_WINDOW_MS) return false
    seen.set(key, ts)

    // Strip `#code=` from the tab URL immediately by redirecting to our own options confirmation page.
    void deps.redirectTab(tabId, deps.getOptionsUrl()).catch(() => {})
    void deps.connectTo(parsed.address, parsed.code).catch(() => {})
    return true
  }

  function attach() {
    ffBrowser().tabs.onUpdated?.addListener((tabId, changeInfo, tab) => {
      const candidate = changeInfo?.url ?? tab?.url
      if (typeof candidate === "string" && candidate.includes("/pair#")) {
        handleNavigation(tabId, candidate, 0)
      }
    })
    ffBrowser().webNavigation.onCommitted.addListener((details) => {
      if (details.frameId === 0 && typeof details.url === "string" && details.url.includes("/pair#")) {
        handleNavigation(details.tabId, details.url, details.frameId)
      }
    })
  }

  return { handleNavigation, attach }
}