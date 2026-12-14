// Safe loopback pairing launch interceptor and secret-fragment scrubber (`http://127.0.0.1:<port>/pair`).
// Never auto-connects from URL navigations, rejects automatic replacement whenever persisted credentials exist
// (including during startup), scrubs recognized `#code=`/`?code=` fragments via `loadReplace: true` independently
// of authorization, and handles redirect failures cleanly.

import type { StorageAdapter, StorageKeyMap } from "../../src/shared/connection"
import { isJsonObject } from "../../src/shared/wire"
import { ffBrowser } from "./browser"

export type PairUrlTarget = {
  readonly host: string
  readonly port: number
  readonly address: string
  readonly hasCodeFragment: boolean
}

export type PairRedirectMode = "prompt" | "scrubbed" | "blocked"

export type PendingPairLaunch = {
  readonly address: string
  readonly scrubbedSecret: boolean
}

export type AutoPairOutcome = {
  readonly action:
    | "ignored"
    | "deduplicated"
    | "prompted"
    | "scrubbed"
    | "scrubbed_rejected"
    | "rejected_existing_credentials"
    | "closed_on_failure"
    | "redirect_failed"
  readonly scrubbed: boolean
}

const DEDUP_WINDOW_MS = 5_000

/** Parses a strict loopback `/pair` URL (with or without a `#code=`/`?code=` secret fragment), or returns null. */
export function parsePairUrl(rawUrl: unknown): PairUrlTarget | null {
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

  const hashParams = parsed.hash.startsWith("#") ? new URLSearchParams(parsed.hash.slice(1)) : null
  const hasCodeFragment = Boolean(hashParams?.has("code") || parsed.searchParams.has("code"))
  if (!hasCodeFragment && (parsed.search || parsed.hash)) return null

  const host = isV6 ? "::1" : "127.0.0.1"
  const address = isV6 ? `[::1]:${port}` : `127.0.0.1:${port}`
  return { host, port, address, hasCodeFragment }
}

/**
 * Checks whether any persisted pairing credentials exist in storage (or active connection state).
 * Always reads storage directly so startup windows before `connect()` resolves fail closed against replacement.
 */
export async function hasPersistedCredentials(
  storage: Pick<StorageAdapter, "get">,
  keys: Pick<StorageKeyMap, "tokens" | "pairing">,
  live?: { readonly status?: string; readonly pairing?: string },
): Promise<boolean> {
  if (live && (live.status === "connected" || live.status === "connecting" || (live.pairing && live.pairing !== "none"))) {
    return true
  }
  try {
    const stored = await storage.get([keys.tokens, keys.pairing])
    const rawTokens = stored[keys.tokens]
    if (isJsonObject(rawTokens)) {
      for (const value of Object.values(rawTokens)) {
        if (typeof value === "string" && value.trim().length > 0) return true
      }
    }
    const rawPairing = stored[keys.pairing]
    if (typeof rawPairing === "string" && rawPairing.trim().length > 0) return true
    return false
  } catch {
    // Fail closed if storage cannot be read during startup or transient errors.
    return true
  }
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
  readonly hasPersistedCredentials: () => Promise<boolean>
  readonly redirectTab: (tabId: number, url: string) => Promise<unknown>
  readonly closeTabOnScrubFailure?: (tabId: number) => Promise<unknown>
  readonly getOptionsUrl: (mode: PairRedirectMode) => string
  readonly onPendingLaunch?: (launch: PendingPairLaunch) => void
  readonly onRedirectError?: (tabId: number, error: unknown, hadSecretFragment: boolean) => void
  readonly now?: () => number
}

export function createAutoPairInterceptor(deps: AutoPairDeps) {
  const seen = new Map<string, number>()
  const now = deps.now ?? (() => Date.now())

  async function scrubTab(tabId: number, cleanUrl: string, hadSecretFragment: boolean): Promise<"redirected" | "closed" | "failed"> {
    try {
      await deps.redirectTab(tabId, cleanUrl)
      return "redirected"
    } catch (err) {
      deps.onRedirectError?.(tabId, err, hadSecretFragment)
      if (hadSecretFragment && deps.closeTabOnScrubFailure) {
        try {
          await deps.closeTabOnScrubFailure(tabId)
          return "closed"
        } catch {
          return "failed"
        }
      }
      return "failed"
    }
  }

  async function handleNavigation(
    tabId: number,
    rawUrl: unknown,
    frameId = 0,
    meta?: { readonly isRedirect?: boolean },
  ): Promise<AutoPairOutcome> {
    if (frameId !== 0 || !Number.isInteger(tabId) || tabId < 0) {
      return { action: "ignored", scrubbed: false }
    }
    const parsed = parsePairUrl(rawUrl)
    if (!parsed) return { action: "ignored", scrubbed: false }

    // Non-secret launch URLs initiated by redirects are ignored; secret fragments are ALWAYS scrubbed below.
    if (!parsed.hasCodeFragment && meta?.isRedirect) {
      return { action: "ignored", scrubbed: false }
    }

    const ts = now()
    for (const [k, at] of seen.entries()) {
      if (ts - at > DEDUP_WINDOW_MS) seen.delete(k)
    }
    const key = `${tabId}:${parsed.address}:${parsed.hasCodeFragment ? "secret" : "launch"}`
    const prev = seen.get(key)
    if (prev !== undefined && ts - prev <= DEDUP_WINDOW_MS) {
      return { action: "deduplicated", scrubbed: false }
    }
    seen.set(key, ts)

    let persisted = true
    try {
      persisted = await deps.hasPersistedCredentials()
    } catch {
      persisted = true
    }

    // 1. Secret-bearing `/pair#code=...` or `/pair?code=...`: ALWAYS scrub via `loadReplace: true`,
    // independently of authorization or existing credentials, and NEVER auto-connect or trust the URL code.
    if (parsed.hasCodeFragment) {
      const mode: PairRedirectMode = persisted ? "blocked" : "scrubbed"
      const result = await scrubTab(tabId, deps.getOptionsUrl(mode), true)
      if (result === "failed") {
        seen.delete(key)
        return { action: "redirect_failed", scrubbed: false }
      }
      if (result === "closed") {
        return { action: "closed_on_failure", scrubbed: true }
      }
      if (!persisted) {
        deps.onPendingLaunch?.({ address: parsed.address, scrubbedSecret: true })
        return { action: "scrubbed", scrubbed: true }
      }
      return { action: "scrubbed_rejected", scrubbed: true }
    }

    // 2. Non-secret `/pair` launch URL: reject automatic replacement whenever persisted credentials exist.
    if (persisted) {
      seen.delete(key)
      return { action: "rejected_existing_credentials", scrubbed: false }
    }

    // 3. Unpaired non-secret `/pair` launch: replace tab with options confirmation screen (never auto-connects).
    const result = await scrubTab(tabId, deps.getOptionsUrl("prompt"), false)
    if (result !== "redirected") {
      seen.delete(key)
      return { action: "redirect_failed", scrubbed: false }
    }
    deps.onPendingLaunch?.({ address: parsed.address, scrubbedSecret: false })
    return { action: "prompted", scrubbed: true }
  }

  function attach() {
    // Scrub secret-bearing `#code=`/`?code=` URLs as early as possible on tab updates.
    ffBrowser().tabs.onUpdated?.addListener((tabId, changeInfo, tab) => {
      const candidate = changeInfo?.url ?? tab?.url
      if (typeof candidate === "string" && candidate.includes("/pair")) {
        const parsed = parsePairUrl(candidate)
        if (parsed?.hasCodeFragment) {
          void handleNavigation(tabId, candidate, 0)
        }
      }
    })
    ffBrowser().webNavigation.onCommitted.addListener((details) => {
      if (details.frameId === 0 && typeof details.url === "string" && details.url.includes("/pair")) {
        const qualifiers = Array.isArray(details.transitionQualifiers) ? details.transitionQualifiers : []
        const isRedirect = qualifiers.includes("client_redirect") || qualifiers.includes("server_redirect")
        void handleNavigation(details.tabId, details.url, details.frameId, { isRedirect })
      }
    })
    ffBrowser().webNavigation.onReferenceFragmentUpdated?.addListener((details) => {
      if (details.frameId === 0 && typeof details.url === "string" && details.url.includes("/pair")) {
        void handleNavigation(details.tabId, details.url, details.frameId)
      }
    })
  }

  return { handleNavigation, attach }
}
