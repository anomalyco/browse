// Per-tab browser download attribution (Labs: `labs.downloads`).
// Zero listeners and zero overhead while disabled or when Chrome has not granted the optional `downloads` permission.
// Primary signal: CDP `Page.downloadWillBegin` / `Page.downloadProgress` on agent tabs' debugger sessions.
// Secondary signal: short-lived, tab-scoped `webRequest` redirect tracking for `target="_blank"` transient download tabs.
// Completion & file discovery: `chrome.downloads.onCreated` / `onChanged` + `chrome.downloads.search`, correlated 1-to-1
// (strict bijection) with CDP / transient-popup records so concurrent identical-filename downloads never collide.
import type { JsonObject } from "../../agent-relay/protocol"
import type { RelayContext } from "./context"

export const ACTIVE_DOWNLOADS_STORAGE_KEY = "relayActiveDownloads"

const CDP_TTL_MS = 15_000
const POPUP_TTL_MS = 15_000
const POPUP_CLOSE_GRACE_MS = 5_000
const UNCLAIMED_TTL_MS = 10_000
const MATCH_WINDOW_MS = 10_000
const CANCEL_GRACE_MS = 250
const HYDRATE_MAX_AGE_MS = 10 * 60_000
const MAX_EMITTED_IDS = 200

export type DownloadsClock = {
  now(): number
  setTimeout(run: () => void, ms: number): unknown
  clearTimeout(handle: unknown): void
}

const realClock: DownloadsClock = {
  now: () => Date.now(),
  setTimeout: (run, ms) => setTimeout(run, ms),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
}

type CdpRecord = {
  readonly guid: string
  readonly tabId: number
  readonly url: string
  readonly suggestedFilename: string
  tabUrl: string
  readonly at: number
  receivedBytes?: number
  cdpState?: string
  cancelTimer?: unknown
}

type PopupRecord = {
  readonly childTabId: number
  readonly openerTabId: number
  readonly openerUrl: string
  readonly urls: Set<string>
  committed: boolean
  readonly at: number
  expiryTimer?: unknown
  closeTimer?: unknown
  readonly onBeforeRequest: (details: { url: string }) => undefined
  readonly onBeforeRedirect: (details: { url: string; redirectUrl?: string }) => void
}

type UnclaimedItem = {
  readonly id: number
  url: string
  finalUrl: string
  referrer: string
  filename: string
  bytesReceived?: number
  readonly at: number
}

type ClaimedDownload = {
  readonly downloadId: number
  readonly tabId: number
  readonly id: string
  readonly guid?: string
  readonly suggestedFilename: string
  readonly url: string
  readonly startedAt: number
}

const stripHash = (url: string) => {
  const hash = url.indexOf("#")
  return hash === -1 ? url : url.slice(0, hash)
}

const originOf = (url: string) => {
  try {
    return new URL(url).origin
  } catch {
    return ""
  }
}

const basenameOf = (filePath: string) => {
  if (!filePath) return ""
  const slash = Math.max(filePath.lastIndexOf("/"), filePath.lastIndexOf("\\"))
  return slash === -1 ? filePath : filePath.slice(slash + 1)
}

/** Strips Chrome's ` (N)` deduplication suffix before the extension for filename comparison. */
const normalizeBase = (name: string) => {
  const base = basenameOf(name).trim().toLowerCase()
  const dot = base.lastIndexOf(".")
  if (dot > 0) {
    const stem = base.slice(0, dot).replace(/ \(\d+\)$/, "")
    return `${stem}${base.slice(dot)}`
  }
  return base.replace(/ \(\d+\)$/, "")
}

/** Truncates oversized `data:` URLs so large inline downloads never bloat wire messages. */
export const safeDownloadUrl = (raw: string | undefined): string => {
  if (!raw) return ""
  if (raw.startsWith("data:") && raw.length > 160) {
    const comma = raw.indexOf(",")
    const head = comma > 0 && comma <= 80 ? raw.slice(0, comma) : "data:application/octet-stream"
    return `${head};...`
  }
  return raw
}

const chromeDownloads = () => (globalThis as { chrome?: typeof chrome }).chrome?.downloads
const chromeWebRequest = () => (globalThis as { chrome?: typeof chrome }).chrome?.webRequest
const chromeWebNavigation = () => (globalThis as { chrome?: typeof chrome }).chrome?.webNavigation

export function createRelayDownloads(ctx: RelayContext, deps?: { clock?: DownloadsClock }) {
  const clock = deps?.clock ?? realClock
  let enabled = false
  let listenersAttached = false
  let hydrated: Promise<void> | undefined

  const tabUrls = new Map<number, string>()
  const cdpPending = new Map<string, CdpRecord>()
  const transientPopups = new Map<number, PopupRecord>()
  const unclaimedItems = new Map<number, UnclaimedItem>()
  const claimed = new Map<number, ClaimedDownload>()
  const emitted = new Set<string>()

  const markEmitted = (id: string) => {
    emitted.add(id)
    if (emitted.size > MAX_EMITTED_IDS) {
      const oldest = emitted.values().next().value
      if (oldest !== undefined) emitted.delete(oldest)
    }
  }

  const persistClaimed = () => {
    const list = [...claimed.values()]
    void chrome.storage?.session?.set({ [ACTIVE_DOWNLOADS_STORAGE_KEY]: list }).catch(() => undefined)
  }

  const cleanupPopup = (childTabId: number) => {
    const popup = transientPopups.get(childTabId)
    if (!popup) return
    transientPopups.delete(childTabId)
    clock.clearTimeout(popup.expiryTimer)
    clock.clearTimeout(popup.closeTimer)
    const wr = chromeWebRequest()
    if (wr) {
      wr.onBeforeRequest.removeListener(popup.onBeforeRequest)
      wr.onBeforeRedirect.removeListener(popup.onBeforeRedirect)
    }
  }

  const prune = () => {
    const now = clock.now()
    for (const [guid, rec] of cdpPending) {
      if (now - rec.at > CDP_TTL_MS) {
        clock.clearTimeout(rec.cancelTimer)
        cdpPending.delete(guid)
      }
    }
    for (const [id, item] of unclaimedItems) {
      if (now - item.at > UNCLAIMED_TTL_MS) unclaimedItems.delete(id)
    }
    for (const [childTabId, popup] of transientPopups) {
      if (now - popup.at > POPUP_TTL_MS) cleanupPopup(childTabId)
    }
  }

  const urlsMatch = (item: UnclaimedItem, targetUrl: string) => {
    const target = stripHash(targetUrl)
    if (!target) return item.url === "" && item.finalUrl === ""
    return stripHash(item.url) === target || (item.finalUrl !== "" && stripHash(item.finalUrl) === target)
  }

  const scoreMatch = (item: UnclaimedItem, rec: CdpRecord): number => {
    let score = 0
    if (item.referrer && rec.tabUrl) {
      if (stripHash(item.referrer) === stripHash(rec.tabUrl)) score += 4
      else {
        const refOrigin = originOf(item.referrer)
        if (refOrigin && refOrigin === originOf(rec.tabUrl)) score += 2
      }
    }
    if (item.filename && rec.suggestedFilename && normalizeBase(item.filename) === normalizeBase(rec.suggestedFilename)) {
      score += 2
    }
    if (
      (rec.cdpState === "completed" || rec.cdpState === "canceled") &&
      item.bytesReceived !== undefined &&
      rec.receivedBytes !== undefined &&
      rec.receivedBytes === item.bytesReceived
    ) {
      score += 2
    }
    return score
  }

  /** Strict 1-to-1 bijection matching unclaimed DownloadItems against CDP records, then transient popups. */
  const reconcile = () => {
    prune()
    if (unclaimedItems.size === 0) return

    // Pass 1: score every valid (DownloadItem, CdpRecord) pair and claim greedily in deterministic order.
    type Pair = { item: UnclaimedItem; rec: CdpRecord; score: number }
    const pairs: Pair[] = []
    for (const item of unclaimedItems.values()) {
      for (const rec of cdpPending.values()) {
        if (Math.abs(item.at - rec.at) > MATCH_WINDOW_MS) continue
        if (!urlsMatch(item, rec.url)) continue
        pairs.push({ item, rec, score: scoreMatch(item, rec) })
      }
    }
    pairs.sort((a, b) => b.score - a.score || a.rec.at - b.rec.at || a.item.at - b.item.at || a.item.id - b.item.id)
    let changed = false
    for (const { item, rec } of pairs) {
      if (!unclaimedItems.has(item.id) || !cdpPending.has(rec.guid)) continue
      clock.clearTimeout(rec.cancelTimer)
      unclaimedItems.delete(item.id)
      cdpPending.delete(rec.guid)
      claimed.set(item.id, {
        downloadId: item.id,
        tabId: rec.tabId,
        id: rec.guid,
        guid: rec.guid,
        suggestedFilename: rec.suggestedFilename || basenameOf(item.filename),
        url: rec.url || item.finalUrl || item.url,
        startedAt: rec.at,
      })
      changed = true
    }

    // Pass 2: fallback for target="_blank" transient download tabs that closed before debugger attached.
    for (const item of [...unclaimedItems.values()]) {
      let bestPopup: PopupRecord | undefined
      let bestScore = -1
      for (const popup of transientPopups.values()) {
        if (Math.abs(item.at - popup.at) > MATCH_WINDOW_MS) continue
        let score = -1
        for (const trackedUrl of popup.urls) {
          if (urlsMatch(item, trackedUrl)) {
            score = 4
            break
          }
        }
        if (
          score < 0 &&
          !popup.committed &&
          item.referrer &&
          popup.openerUrl &&
          stripHash(item.referrer) === stripHash(popup.openerUrl)
        ) {
          score = 1
        }
        if (score > bestScore || (score === bestScore && bestPopup && popup.at < bestPopup.at)) {
          bestScore = score
          bestPopup = popup
        }
      }
      if (!bestPopup) continue
      unclaimedItems.delete(item.id)
      const id = String(item.id)
      const suggestedFilename = basenameOf(item.filename)
      const url = item.finalUrl || item.url
      claimed.set(item.id, {
        downloadId: item.id,
        tabId: bestPopup.openerTabId,
        id,
        suggestedFilename,
        url,
        startedAt: item.at,
      })
      cleanupPopup(bestPopup.childTabId)
      changed = true
      ctx.send({
        method: "downloads.started",
        params: {
          tabId: bestPopup.openerTabId,
          id,
          url: safeDownloadUrl(url),
          suggestedFilename,
        },
      })
    }

    if (changed) persistClaimed()
  }

  const hydrate = async () => {
    const dl = chromeDownloads()
    if (!dl) return
    const stored = await chrome.storage?.session?.get(ACTIVE_DOWNLOADS_STORAGE_KEY).catch(() => undefined)
    const raw = stored?.[ACTIVE_DOWNLOADS_STORAGE_KEY]
    if (!Array.isArray(raw)) return
    const now = clock.now()
    let dirty = false
    for (const entry of raw as Partial<ClaimedDownload>[]) {
      if (
        typeof entry?.downloadId !== "number" ||
        typeof entry?.tabId !== "number" ||
        typeof entry?.id !== "string" ||
        typeof entry?.startedAt !== "number"
      ) {
        dirty = true
        continue
      }
      if (now - entry.startedAt > HYDRATE_MAX_AGE_MS) {
        dirty = true
        continue
      }
      if (claimed.has(entry.downloadId)) continue
      const found = await dl.search({ id: entry.downloadId }).catch(() => undefined)
      if (Array.isArray(found) && found.length === 0) {
        dirty = true
        continue
      }
      claimed.set(entry.downloadId, {
        downloadId: entry.downloadId,
        tabId: entry.tabId,
        id: entry.id,
        ...(typeof entry.guid === "string" ? { guid: entry.guid } : {}),
        suggestedFilename: typeof entry.suggestedFilename === "string" ? entry.suggestedFilename : "",
        url: typeof entry.url === "string" ? entry.url : "",
        startedAt: entry.startedAt,
      })
    }
    if (dirty) persistClaimed()
  }

  const ensureHydrated = () => (hydrated ??= hydrate())

  const onDownloadCreated = (item: chrome.downloads.DownloadItem) => {
    if (!enabled) return
    if (item.byExtensionId) return
    unclaimedItems.set(item.id, {
      id: item.id,
      url: item.url ?? "",
      finalUrl: item.finalUrl ?? "",
      referrer: item.referrer ?? "",
      filename: item.filename ?? "",
      bytesReceived: item.bytesReceived,
      at: clock.now(),
    })
    reconcile()
  }

  const onDownloadChanged = (delta: chrome.downloads.DownloadDelta) => {
    if (!enabled) return
    const state = delta.state?.current
    if (state !== "complete" && state !== "interrupted") return
    void handleTerminal(delta.id)
  }

  const handleTerminal = async (downloadId: number) => {
    await ensureHydrated()
    const dl = chromeDownloads()
    if (!dl || !enabled) return
    const items = await dl.search({ id: downloadId }).catch(() => [])
    const item = items[0]
    if (!item || item.byExtensionId) return
    if (!claimed.has(downloadId)) {
      unclaimedItems.set(item.id, {
        id: item.id,
        url: item.url ?? "",
        finalUrl: item.finalUrl ?? "",
        referrer: item.referrer ?? "",
        filename: item.filename ?? "",
        bytesReceived: item.bytesReceived,
        at: unclaimedItems.get(item.id)?.at ?? clock.now(),
      })
      reconcile()
    }
    const entry = claimed.get(downloadId)
    if (!entry) return
    claimed.delete(downloadId)
    persistClaimed()
    if (emitted.has(entry.id)) return
    markEmitted(entry.id)

    const status =
      item.state === "complete"
        ? "completed"
        : item.state === "interrupted" && item.error === "USER_CANCELED"
          ? "cancelled"
          : "failed"
    const suggestedFilename = entry.suggestedFilename || basenameOf(item.filename ?? "") || "download"
    const fileSize = typeof item.fileSize === "number" && item.fileSize >= 0 ? item.fileSize : undefined
    const bytes = fileSize ?? Math.max(0, typeof item.bytesReceived === "number" ? item.bytesReceived : 0)

    ctx.send({
      method: "downloads.completed",
      params: {
        tabId: entry.tabId,
        id: entry.id,
        status,
        suggestedFilename,
        ...(status === "completed" && item.filename ? { sourcePath: item.filename } : {}),
        bytes,
        ...(fileSize !== undefined ? { fileSize } : {}),
        ...(item.mime ? { mime: item.mime } : {}),
        url: safeDownloadUrl(item.finalUrl || item.url || entry.url),
        ...(item.error ? { error: item.error } : {}),
      },
    })
  }

  const onCreatedNavigationTarget = (details: { sourceTabId: number; tabId: number; url?: string }) => {
    if (!enabled || !ctx.relayTabs.has(details.sourceTabId)) return
    cleanupPopup(details.tabId)
    const urls = new Set<string>()
    if (details.url) urls.add(details.url)
    const popup: PopupRecord = {
      childTabId: details.tabId,
      openerTabId: details.sourceTabId,
      openerUrl: tabUrls.get(details.sourceTabId) ?? "",
      urls,
      committed: false,
      at: clock.now(),
      onBeforeRequest: (req) => {
        if (req.url) popup.urls.add(req.url)
        return undefined
      },
      onBeforeRedirect: (req) => {
        if (req.url) popup.urls.add(req.url)
        if (req.redirectUrl) popup.urls.add(req.redirectUrl)
      },
    }
    popup.expiryTimer = clock.setTimeout(() => cleanupPopup(details.tabId), POPUP_TTL_MS)
    transientPopups.set(details.tabId, popup)
    const wr = chromeWebRequest()
    if (wr) {
      const filter = { urls: ["<all_urls>"], tabId: details.tabId, types: ["main_frame" as chrome.webRequest.ResourceType] }
      wr.onBeforeRequest.addListener(popup.onBeforeRequest, filter)
      wr.onBeforeRedirect.addListener(popup.onBeforeRedirect, filter)
    }
  }

  const onCommitted = (details: { tabId: number; frameId: number; url?: string }) => {
    if (!enabled || details.frameId !== 0) return
    const popup = transientPopups.get(details.tabId)
    if (!popup) return
    if (details.url && details.url !== "about:blank") {
      popup.committed = true
      cleanupPopup(details.tabId)
    }
  }

  const attachListeners = () => {
    if (listenersAttached) return
    const dl = chromeDownloads()
    if (!dl) return
    dl.onCreated.addListener(onDownloadCreated)
    dl.onChanged.addListener(onDownloadChanged)
    const nav = chromeWebNavigation()
    if (nav) {
      nav.onCreatedNavigationTarget.addListener(onCreatedNavigationTarget)
      nav.onCommitted.addListener(onCommitted)
    }
    listenersAttached = true
  }

  const detachListeners = () => {
    if (!listenersAttached) return
    const dl = chromeDownloads()
    if (dl) {
      dl.onCreated.removeListener(onDownloadCreated)
      dl.onChanged.removeListener(onDownloadChanged)
    }
    const nav = chromeWebNavigation()
    if (nav) {
      nav.onCreatedNavigationTarget.removeListener(onCreatedNavigationTarget)
      nav.onCommitted.removeListener(onCommitted)
    }
    listenersAttached = false
  }

  return {
    setEnabled(on: boolean) {
      enabled = on && Boolean(chromeDownloads())
      if (enabled) {
        attachListeners()
        void ensureHydrated()
      } else {
        detachListeners()
        for (const rec of cdpPending.values()) clock.clearTimeout(rec.cancelTimer)
        cdpPending.clear()
        unclaimedItems.clear()
        for (const childTabId of [...transientPopups.keys()]) cleanupPopup(childTabId)
      }
    },
    isEnabled: () => enabled,
    onTabUrl(tabId: number, url: string) {
      if (url) tabUrls.set(tabId, url)
    },
    onDebuggerEvent(tabId: number, method: string, params: JsonObject) {
      if (!enabled) return
      if (method === "Page.downloadWillBegin") {
        const ownerTabId = ctx.relayTabs.has(tabId) ? tabId : transientPopups.get(tabId)?.openerTabId
        if (ownerTabId === undefined) return
        const guid = typeof params.guid === "string" ? params.guid : ""
        if (!guid) return
        const url = typeof params.url === "string" ? params.url : ""
        const suggestedFilename = typeof params.suggestedFilename === "string" ? params.suggestedFilename : ""
        const rec: CdpRecord = {
          guid,
          tabId: ownerTabId,
          url,
          suggestedFilename,
          tabUrl: tabUrls.get(ownerTabId) ?? "",
          at: clock.now(),
        }
        cdpPending.set(guid, rec)
        ctx.send({
          method: "downloads.started",
          params: {
            tabId: ownerTabId,
            id: guid,
            url: safeDownloadUrl(url),
            suggestedFilename,
          },
        })
        if (!rec.tabUrl) {
          void chrome.tabs
            ?.get(ownerTabId)
            .then((tab) => {
              if (tab?.url) {
                tabUrls.set(ownerTabId, tab.url)
                if (cdpPending.get(guid) === rec) {
                  rec.tabUrl = tab.url
                  reconcile()
                }
              }
            })
            .catch(() => undefined)
        }
        reconcile()
        return
      }
      if (method === "Page.downloadProgress") {
        const guid = typeof params.guid === "string" ? params.guid : ""
        const rec = guid ? cdpPending.get(guid) : undefined
        if (!rec) return
        if (typeof params.receivedBytes === "number") rec.receivedBytes = params.receivedBytes
        if (typeof params.state === "string") rec.cdpState = params.state
        if (rec.cdpState === "completed" || rec.cdpState === "canceled") {
          reconcile()
          if (rec.cdpState === "canceled" && cdpPending.has(guid) && rec.cancelTimer === undefined) {
            rec.cancelTimer = clock.setTimeout(() => {
              const current = cdpPending.get(guid)
              if (!current) return
              cdpPending.delete(guid)
              if (emitted.has(guid)) return
              markEmitted(guid)
              ctx.send({
                method: "downloads.completed",
                params: {
                  tabId: current.tabId,
                  id: guid,
                  status: "cancelled",
                  suggestedFilename: current.suggestedFilename || "download",
                  bytes: Math.max(0, current.receivedBytes ?? 0),
                  url: safeDownloadUrl(current.url),
                  error: "CANCELED",
                },
              })
            }, CANCEL_GRACE_MS)
          }
        }
      }
    },
    onTabRemoved(tabId: number) {
      tabUrls.delete(tabId)
      const popup = transientPopups.get(tabId)
      if (popup && popup.closeTimer === undefined) {
        // Keep the transient popup's recorded URLs briefly so a download starting as the popup closes still matches.
        const wr = chromeWebRequest()
        if (wr) {
          wr.onBeforeRequest.removeListener(popup.onBeforeRequest)
          wr.onBeforeRedirect.removeListener(popup.onBeforeRedirect)
        }
        popup.closeTimer = clock.setTimeout(() => cleanupPopup(tabId), POPUP_CLOSE_GRACE_MS)
      }
      // Already-claimed in-flight downloads stay in `claimed` so a download that outlives a closed tab still finishes.
    },
  }
}

export type RelayDownloads = ReturnType<typeof createRelayDownloads>