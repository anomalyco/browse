// Per-tab browser download attribution (Labs: `labs.downloads`).
// Zero listeners and zero overhead while disabled or when Chrome has not granted the optional `downloads` permission.
// Primary signal: CDP `Page.downloadWillBegin` / `Page.downloadProgress` on agent tabs' debugger sessions.
// Secondary signal: short-lived, tab-scoped `webRequest` redirect tracking for `target="_blank"` transient download tabs.
// Completion & file discovery: `chrome.downloads.onCreated` / `onChanged` + `chrome.downloads.search`, correlated via
// strict unambiguous 1-to-1 reconciliation (deferring ties until distinguishing evidence arrives and failing explicitly
// if ownership remains indeterminate).
import type { JsonObject } from "../../agent-relay/protocol"
import type { RelayContext } from "./context"

export const ACTIVE_DOWNLOADS_STORAGE_KEY = "relayActiveDownloads"

const CDP_TTL_MS = 15_000
const POPUP_TTL_MS = 15_000
const POPUP_CLOSE_GRACE_MS = 5_000
const UNCLAIMED_TTL_MS = 10_000
const MATCH_WINDOW_MS = 10_000
const CANCEL_GRACE_MS = 250
const AMBIGUOUS_GRACE_MS = 250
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
  readonly guid: string; readonly tabId: number; readonly url: string; readonly suggestedFilename: string; readonly at: number
  tabUrl: string; totalBytes?: number; receivedBytes?: number; cdpState?: string
  cancelTimer?: unknown; expiryTimer?: unknown; ambiguousTimer?: unknown
}

type PopupRecord = {
  readonly childTabId: number; readonly openerTabId: number; readonly openerUrl: string; readonly urls: Set<string>; readonly at: number
  committed: boolean; expiryTimer?: unknown; closeTimer?: unknown
  readonly onBeforeRequest: (details: { url: string }) => undefined
  readonly onBeforeRedirect: (details: { url: string; redirectUrl?: string }) => void
}

type UnclaimedItem = {
  readonly id: number; readonly at: number
  url: string; finalUrl: string; referrer: string; filename: string
  bytesReceived?: number; fileSize?: number; mime?: string; state?: string; error?: string
  terminal: boolean; rawItem?: chrome.downloads.DownloadItem
}

type PersistedDownload = {
  readonly downloadId: number; readonly tabId: number; readonly id: string; readonly guid?: string
  readonly suggestedFilename: string; readonly url: string; readonly startedAt: number
}

type ClaimedDownload = PersistedDownload & {
  /** Retained in memory until completion so a conflicting concurrent download can reopen an early provisional pairing. */
  provisional?: { rec: CdpRecord; item: UnclaimedItem }
}

type PendingDelivery = { readonly id: string; readonly downloadId?: number; readonly message: JsonObject }

const stripHash = (url: string) => (url.includes("#") ? url.slice(0, url.indexOf("#")) : url)
const originOf = (url: string) => { try { return new URL(url).origin } catch { return "" } }
const basenameOf = (p: string) => (!p ? "" : p.slice(Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\")) + 1))
/** Strips Chrome's ` (N)` deduplication suffix before the extension for filename comparison. */
const normalizeBase = (name: string) => {
  const base = basenameOf(name).trim().toLowerCase()
  const dot = base.lastIndexOf(".")
  return dot > 0 ? `${base.slice(0, dot).replace(/ \(\d+\)$/, "")}${base.slice(dot)}` : base.replace(/ \(\d+\)$/, "")
}

/** Truncates oversized `data:` URLs so large inline downloads never bloat wire messages. */
export const safeDownloadUrl = (raw: string | undefined): string => {
  if (!raw) return ""
  if (raw.startsWith("data:") && raw.length > 160) {
    const comma = raw.indexOf(",")
    return `${comma > 0 && comma <= 80 ? raw.slice(0, comma) : "data:application/octet-stream"};...`
  }
  return raw
}

const isTerminalDownloadState = (state: string | undefined) => state === "complete" || state === "interrupted"
const isTerminalCdpState = (state: string | undefined) => state === "completed" || state === "canceled"

const itemKnownBytes = (item: UnclaimedItem): number | undefined => {
  if (typeof item.fileSize === "number" && item.fileSize >= 0) return item.fileSize
  if (typeof item.bytesReceived === "number" && item.bytesReceived >= 0) return item.bytesReceived
  return undefined
}

const urlsMatch = (item: Pick<UnclaimedItem, "url" | "finalUrl">, targetUrl: string) => {
  const target = stripHash(targetUrl)
  if (!target) return item.url === "" && item.finalUrl === ""
  return stripHash(item.url) === target || (item.finalUrl !== "" && stripHash(item.finalUrl) === target)
}

/** Returns pairs (left, right) that are each other's strictly unique highest-scoring candidate. */
function uniqueBestPairs<L, R, LK, RK>(
  lefts: Iterable<L>,
  rights: Iterable<R>,
  leftKey: (l: L) => LK,
  rightKey: (r: R) => RK,
  scoreOf: (l: L, r: R) => number | null,
): Array<{ left: L; right: R; score: number }> {
  const lBest = new Map<LK, { score: number; count: number }>()
  const rBest = new Map<RK, { score: number; count: number }>()
  const pairs: Array<{ left: L; right: R; score: number }> = []
  const rightList = [...rights]
  for (const left of lefts) {
    const lk = leftKey(left)
    for (const right of rightList) {
      const score = scoreOf(left, right)
      if (score === null) continue
      const rk = rightKey(right)
      pairs.push({ left, right, score })
      const lb = lBest.get(lk)
      if (!lb || score > lb.score) lBest.set(lk, { score, count: 1 })
      else if (score === lb.score) lb.count += 1
      const rb = rBest.get(rk)
      if (!rb || score > rb.score) rBest.set(rk, { score, count: 1 })
      else if (score === rb.score) rb.count += 1
    }
  }
  return pairs.filter(({ left, right, score }) => {
    const lb = lBest.get(leftKey(left))
    const rb = rBest.get(rightKey(right))
    return lb?.score === score && lb.count === 1 && rb?.score === score && rb.count === 1
  })
}

const chromeDownloads = () => (globalThis as { chrome?: typeof chrome }).chrome?.downloads
const chromeWebRequest = () => (globalThis as { chrome?: typeof chrome }).chrome?.webRequest
const chromeWebNavigation = () => (globalThis as { chrome?: typeof chrome }).chrome?.webNavigation

export function createRelayDownloads(ctx: RelayContext, deps?: { clock?: DownloadsClock }) {
  const clock = deps?.clock ?? realClock
  let enabled = false
  let relayReady = false
  let listenersAttached = false
  let hydrated: Promise<void> | undefined

  const tabUrls = new Map<number, string>()
  const cdpPending = new Map<string, CdpRecord>()
  const transientPopups = new Map<number, PopupRecord>()
  const unclaimedItems = new Map<number, UnclaimedItem>()
  const claimed = new Map<number, ClaimedDownload>()
  const pendingDeliveries = new Map<string, PendingDelivery>()
  const emitted = new Set<string>()

  const canDeliver = () => enabled && relayReady && (typeof ctx.open === "function" ? Boolean(ctx.open()) : true)

  const markEmitted = (id: string) => {
    emitted.add(id)
    if (emitted.size > MAX_EMITTED_IDS) {
      const oldest = emitted.values().next().value
      if (oldest !== undefined) emitted.delete(oldest)
    }
  }

  const persistClaimed = () => {
    const list: PersistedDownload[] = [...claimed.values()].map(
      ({ downloadId, tabId, id, guid, suggestedFilename, url, startedAt }) => ({
        downloadId,
        tabId,
        id,
        ...(guid !== undefined ? { guid } : {}),
        suggestedFilename,
        url,
        startedAt,
      }),
    )
    void chrome.storage?.session?.set({ [ACTIVE_DOWNLOADS_STORAGE_KEY]: list }).catch(() => undefined)
  }

  const clearCdpTimers = (rec: CdpRecord) => {
    clock.clearTimeout(rec.cancelTimer)
    clock.clearTimeout(rec.expiryTimer)
    clock.clearTimeout(rec.ambiguousTimer)
    rec.cancelTimer = rec.expiryTimer = rec.ambiguousTimer = undefined
  }

  const deliverCompleted = (id: string, message: JsonObject, downloadId?: number) => {
    if (emitted.has(id)) return
    if (canDeliver()) {
      pendingDeliveries.delete(id)
      markEmitted(id)
      if (downloadId !== undefined && claimed.delete(downloadId)) persistClaimed()
      ctx.send(message)
      return
    }
    pendingDeliveries.set(id, { id, downloadId, message })
  }

  const flushPendingDeliveries = () => {
    if (!canDeliver() || pendingDeliveries.size === 0) return
    let removedClaim = false
    for (const delivery of [...pendingDeliveries.values()]) {
      if (!canDeliver()) break
      pendingDeliveries.delete(delivery.id)
      if (emitted.has(delivery.id)) continue
      markEmitted(delivery.id)
      if (delivery.downloadId !== undefined && claimed.delete(delivery.downloadId)) removedClaim = true
      ctx.send(delivery.message)
    }
    if (removedClaim) persistClaimed()
  }

  const finalizeClaimed = (entry: ClaimedDownload, item: chrome.downloads.DownloadItem) => {
    entry.provisional = undefined
    const status =
      item.state === "complete"
        ? "completed"
        : item.state === "interrupted" && item.error === "USER_CANCELED"
          ? "cancelled"
          : "failed"
    const suggestedFilename = entry.suggestedFilename || basenameOf(item.filename ?? "") || "download"
    const fileSize = typeof item.fileSize === "number" && item.fileSize >= 0 ? item.fileSize : undefined
    const bytes = fileSize ?? Math.max(0, typeof item.bytesReceived === "number" ? item.bytesReceived : 0)
    deliverCompleted(
      entry.id,
      {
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
      },
      entry.downloadId,
    )
  }

  const failCdpRecord = (rec: CdpRecord, status: "cancelled" | "failed", error: string) => {
    clearCdpTimers(rec)
    cdpPending.delete(rec.guid)
    deliverCompleted(rec.guid, {
      method: "downloads.completed",
      params: {
        tabId: rec.tabId,
        id: rec.guid,
        status,
        suggestedFilename: rec.suggestedFilename || "download",
        bytes: Math.max(0, rec.receivedBytes ?? 0),
        url: safeDownloadUrl(rec.url),
        error,
      },
    })
  }

  const armExpiryTimer = (rec: CdpRecord) => {
    clock.clearTimeout(rec.expiryTimer)
    const remaining = Math.max(0, CDP_TTL_MS - (clock.now() - rec.at))
    rec.expiryTimer = clock.setTimeout(() => {
      const current = cdpPending.get(rec.guid)
      if (current) failCdpRecord(current, "failed", "DOWNLOAD_TRACKING_EXPIRED")
    }, remaining)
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
    for (const rec of [...cdpPending.values()]) {
      if (now - rec.at > CDP_TTL_MS) failCdpRecord(rec, "failed", "DOWNLOAD_TRACKING_EXPIRED")
    }
    for (const [id, item] of unclaimedItems) {
      if (now - item.at > UNCLAIMED_TTL_MS) unclaimedItems.delete(id)
    }
    for (const [childTabId, popup] of transientPopups) {
      if (now - popup.at > POPUP_TTL_MS) cleanupPopup(childTabId)
    }
  }

  const candidateScore = (item: UnclaimedItem, rec: CdpRecord): number | null => {
    if (Math.abs(item.at - rec.at) > MATCH_WINDOW_MS || !urlsMatch(item, rec.url)) return null
    if (rec.cdpState === "canceled" && item.terminal && item.state === "complete") return null
    if (rec.cdpState === "completed" && item.terminal && item.state === "interrupted") return null
    const knownBytes = itemKnownBytes(item)
    if (
      rec.cdpState === "completed" &&
      rec.receivedBytes !== undefined &&
      item.terminal &&
      item.state === "complete" &&
      knownBytes !== undefined &&
      rec.receivedBytes !== knownBytes
    ) {
      return null
    }
    let score = 0
    if (item.referrer && rec.tabUrl) {
      if (stripHash(item.referrer) === stripHash(rec.tabUrl)) score += 4
      else {
        const refOrigin = originOf(item.referrer)
        if (refOrigin && refOrigin === originOf(rec.tabUrl)) score += 2
      }
    }
    if (item.filename && rec.suggestedFilename && normalizeBase(item.filename) === normalizeBase(rec.suggestedFilename)) score += 2
    if (isTerminalCdpState(rec.cdpState) && rec.receivedBytes !== undefined && knownBytes !== undefined && rec.receivedBytes === knownBytes) score += 4
    if (rec.totalBytes !== undefined && rec.totalBytes > 0 && typeof item.fileSize === "number" && item.fileSize >= 0 && rec.totalBytes === item.fileSize) score += 2
    return score
  }

  const popupScore = (item: UnclaimedItem, popup: PopupRecord): number | null => {
    if (Math.abs(item.at - popup.at) > MATCH_WINDOW_MS) return null
    for (const trackedUrl of popup.urls) {
      if (urlsMatch(item, trackedUrl)) return 4
    }
    if (!popup.committed && item.referrer && popup.openerUrl && stripHash(item.referrer) === stripHash(popup.openerUrl)) return 1
    return null
  }

  /** Reopens non-terminal provisional claims whose URL/time window overlaps a newly arrived concurrent download. */
  const reopenConflictingProvisional = (urls: readonly string[], at: number) => {
    const candidates = urls.filter(Boolean)
    if (candidates.length === 0) return
    let reopened = false
    for (const entry of [...claimed.values()]) {
      const prov = entry.provisional
      if (!prov || pendingDeliveries.has(entry.id) || Math.abs(prov.rec.at - at) > MATCH_WINDOW_MS) continue
      const overlaps = candidates.some(
        (u) => urlsMatch(prov.item, u) || (prov.rec.url !== "" && stripHash(prov.rec.url) === stripHash(u)),
      )
      if (!overlaps) continue
      claimed.delete(entry.downloadId)
      cdpPending.set(prov.rec.guid, prov.rec)
      armExpiryTimer(prov.rec)
      unclaimedItems.set(prov.item.id, prov.item)
      reopened = true
    }
    if (reopened) persistClaimed()
  }

  const ambiguousComponents = () => {
    const itemsWithCdp = new Set<number>()
    const recToItems = new Map<string, Set<number>>()
    const itemToRecs = new Map<number, Set<string>>()
    for (const item of unclaimedItems.values()) {
      for (const rec of cdpPending.values()) {
        if (candidateScore(item, rec) === null) continue
        itemsWithCdp.add(item.id)
        let rs = recToItems.get(rec.guid)
        if (!rs) recToItems.set(rec.guid, (rs = new Set()))
        rs.add(item.id)
        let is = itemToRecs.get(item.id)
        if (!is) itemToRecs.set(item.id, (is = new Set()))
        is.add(rec.guid)
      }
    }
    const components: Array<{ recs: Set<string>; items: Set<number> }> = []
    const visited = new Set<string>()
    for (const startGuid of recToItems.keys()) {
      if (visited.has(startGuid)) continue
      const recs = new Set<string>()
      const items = new Set<number>()
      const queue = [startGuid]
      visited.add(startGuid)
      while (queue.length > 0) {
        const g = queue.shift()!
        recs.add(g)
        for (const iid of recToItems.get(g) ?? []) {
          if (items.has(iid)) continue
          items.add(iid)
          for (const nextG of itemToRecs.get(iid) ?? []) {
            if (!visited.has(nextG)) {
              visited.add(nextG)
              queue.push(nextG)
            }
          }
        }
      }
      components.push({ recs, items })
    }
    return { itemsWithCdp, components }
  }

  const failAmbiguousComponent = (guids: Set<string>, itemIds: Set<number>) => {
    for (const guid of guids) {
      const rec = cdpPending.get(guid)
      if (rec) failCdpRecord(rec, "failed", "AMBIGUOUS_DOWNLOAD_ATTRIBUTION")
    }
    for (const id of itemIds) {
      if (unclaimedItems.get(id)?.terminal) unclaimedItems.delete(id)
    }
  }

  /** Strict unambiguous 1-to-1 reconciliation: claims only strictly unique top-scoring pairs, deferring ties. */
  const reconcile = () => {
    prune()
    if (unclaimedItems.size === 0) return
    let changed = false

    // Pass 1: iteratively claim strictly unique (DownloadItem, CdpRecord) pairs.
    for (;;) {
      const unique = uniqueBestPairs(unclaimedItems.values(), cdpPending.values(), (i) => i.id, (r) => r.guid, candidateScore)
      if (unique.length === 0) break
      unique.sort((a, b) => b.score - a.score || a.right.at - b.right.at || a.left.at - b.left.at || a.left.id - b.left.id)
      let progressed = false
      for (const { left: item, right: rec } of unique) {
        if (!unclaimedItems.has(item.id) || !cdpPending.has(rec.guid)) continue
        clearCdpTimers(rec)
        unclaimedItems.delete(item.id)
        cdpPending.delete(rec.guid)
        const entry: ClaimedDownload = {
          downloadId: item.id,
          tabId: rec.tabId,
          id: rec.guid,
          guid: rec.guid,
          suggestedFilename: rec.suggestedFilename || basenameOf(item.filename),
          url: rec.url || item.finalUrl || item.url,
          startedAt: rec.at,
        }
        claimed.set(item.id, entry)
        changed = true
        if (item.terminal && item.rawItem) finalizeClaimed(entry, item.rawItem)
        else entry.provisional = { rec, item }
        progressed = true
      }
      if (!progressed) break
    }

    // Evaluate remaining ambiguous connected components: fail immediately once all terminal evidence is in,
    // or fail the entire component after a short grace window once terminal activity occurs without disambiguating.
    const { itemsWithCdp, components } = ambiguousComponents()
    for (const { recs: compRecs, items: compItems } of components) {
      const recs = [...compRecs].map((g) => cdpPending.get(g)).filter((r): r is CdpRecord => Boolean(r))
      const items = [...compItems].map((id) => unclaimedItems.get(id)).filter((i): i is UnclaimedItem => Boolean(i))
      const allItemsTerminal = items.length > 0 && items.every((i) => i.terminal)
      const allRecsTerminal = recs.length > 0 && recs.every((r) => isTerminalCdpState(r.cdpState))
      const anyTerminal = items.some((i) => i.terminal) || recs.some((r) => isTerminalCdpState(r.cdpState))
      if (allItemsTerminal && allRecsTerminal) {
        failAmbiguousComponent(compRecs, compItems)
      } else if (anyTerminal) {
        for (const rec of recs) {
          if (rec.ambiguousTimer !== undefined) continue
          rec.ambiguousTimer = clock.setTimeout(() => {
            rec.ambiguousTimer = undefined
            if (!cdpPending.has(rec.guid)) return
            reconcile()
            if (!cdpPending.has(rec.guid)) return
            const comp = ambiguousComponents().components.find((c) => c.recs.has(rec.guid))
            if (comp) failAmbiguousComponent(comp.recs, comp.items)
          }, AMBIGUOUS_GRACE_MS)
        }
      }
    }

    // Pass 2: fallback for target="_blank" transient download tabs that closed before debugger attached.
    for (;;) {
      const eligible = [...unclaimedItems.values()].filter((item) => !itemsWithCdp.has(item.id))
      const unique = uniqueBestPairs(eligible, transientPopups.values(), (i) => i.id, (p) => p.childTabId, popupScore)
      if (unique.length === 0) break
      let progressed = false
      for (const { left: item, right: popup } of unique) {
        if (!unclaimedItems.has(item.id) || !transientPopups.has(popup.childTabId)) continue
        unclaimedItems.delete(item.id)
        const id = String(item.id)
        const suggestedFilename = basenameOf(item.filename)
        const url = item.finalUrl || item.url
        const entry: ClaimedDownload = {
          downloadId: item.id,
          tabId: popup.openerTabId,
          id,
          suggestedFilename,
          url,
          startedAt: item.at,
        }
        claimed.set(item.id, entry)
        cleanupPopup(popup.childTabId)
        changed = true
        ctx.send({
          method: "downloads.started",
          params: { tabId: popup.openerTabId, id, url: safeDownloadUrl(url), suggestedFilename },
        })
        if (item.terminal && item.rawItem) finalizeClaimed(entry, item.rawItem)
        progressed = true
      }
      if (!progressed) break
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
    for (const entry of raw as Partial<PersistedDownload>[]) {
      if (
        typeof entry?.downloadId !== "number" ||
        typeof entry?.tabId !== "number" ||
        typeof entry?.id !== "string" ||
        typeof entry?.startedAt !== "number" ||
        now - entry.startedAt > HYDRATE_MAX_AGE_MS
      ) {
        dirty = true
        continue
      }
      if (claimed.has(entry.downloadId)) continue
      const found = await dl.search({ id: entry.downloadId }).catch(() => undefined)
      if (!enabled) return
      const item = Array.isArray(found) ? found[0] : undefined
      if (!item || item.byExtensionId) {
        dirty = true
        continue
      }
      const restored: ClaimedDownload = {
        downloadId: entry.downloadId,
        tabId: entry.tabId,
        id: entry.id,
        ...(typeof entry.guid === "string" ? { guid: entry.guid } : {}),
        suggestedFilename: typeof entry.suggestedFilename === "string" ? entry.suggestedFilename : "",
        url: typeof entry.url === "string" ? entry.url : "",
        startedAt: entry.startedAt,
      }
      claimed.set(restored.downloadId, restored)
      if (isTerminalDownloadState(item.state)) finalizeClaimed(restored, item)
    }
    if (dirty) persistClaimed()
  }

  const ensureHydrated = () => (hydrated ??= hydrate())

  const mergeItem = (item: chrome.downloads.DownloadItem, base: UnclaimedItem | undefined, terminal: boolean): UnclaimedItem => ({
    id: item.id,
    url: item.url ?? base?.url ?? "",
    finalUrl: item.finalUrl ?? base?.finalUrl ?? "",
    referrer: item.referrer ?? base?.referrer ?? "",
    filename: item.filename ?? base?.filename ?? "",
    bytesReceived: item.bytesReceived ?? base?.bytesReceived,
    fileSize: item.fileSize ?? base?.fileSize,
    mime: item.mime ?? base?.mime,
    state: item.state ?? base?.state,
    error: item.error ?? base?.error,
    terminal: terminal || Boolean(base?.terminal) || isTerminalDownloadState(item.state),
    rawItem: terminal || isTerminalDownloadState(item.state) ? item : base?.rawItem,
    at: base?.at ?? clock.now(),
  })

  const upsertUnclaimed = (item: chrome.downloads.DownloadItem, terminal: boolean) => {
    const record = mergeItem(item, unclaimedItems.get(item.id), terminal)
    unclaimedItems.set(item.id, record)
    return record
  }

  const onDownloadCreated = (item: chrome.downloads.DownloadItem) => {
    if (!enabled || item.byExtensionId) return
    const rec = upsertUnclaimed(item, isTerminalDownloadState(item.state))
    reopenConflictingProvisional([rec.url, rec.finalUrl], rec.at)
    reconcile()
  }

  const onDownloadChanged = (delta: chrome.downloads.DownloadDelta) => {
    if (!enabled || !isTerminalDownloadState(delta.state?.current)) return
    void handleTerminal(delta.id)
  }

  const handleTerminal = async (downloadId: number) => {
    await ensureHydrated()
    const dl = chromeDownloads()
    if (!dl || !enabled) return
    const item = (await dl.search({ id: downloadId }).catch(() => []))[0]
    if (!item || item.byExtensionId) return
    const existing = claimed.get(downloadId)
    if (existing?.provisional) {
      const updated = mergeItem(item, existing.provisional.item, true)
      if (candidateScore(updated, existing.provisional.rec) === null) {
        claimed.delete(downloadId)
        cdpPending.set(existing.provisional.rec.guid, existing.provisional.rec)
        armExpiryTimer(existing.provisional.rec)
        unclaimedItems.set(item.id, updated)
        persistClaimed()
        reconcile()
        return
      }
    }
    if (!claimed.has(downloadId)) {
      const record = upsertUnclaimed(item, true)
      reopenConflictingProvisional([record.url, record.finalUrl], record.at)
      reconcile()
      return
    }
    finalizeClaimed(claimed.get(downloadId)!, item)
  }

  const onCreatedNavigationTarget = (details: { sourceTabId: number; tabId: number; url?: string }) => {
    if (!enabled || !ctx.relayTabs.has(details.sourceTabId)) return
    cleanupPopup(details.tabId)
    const urls = new Set<string>(details.url ? [details.url] : [])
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
    if (popup && details.url && details.url !== "about:blank") {
      popup.committed = true
      cleanupPopup(details.tabId)
    }
  }

  const setListeners = (attach: boolean) => {
    if (listenersAttached === attach) return
    const dl = chromeDownloads()
    const nav = chromeWebNavigation()
    if (attach && !dl) return
    const op = attach ? "addListener" : "removeListener"
    dl?.onCreated[op](onDownloadCreated)
    dl?.onChanged[op](onDownloadChanged)
    nav?.onCreatedNavigationTarget[op](onCreatedNavigationTarget)
    nav?.onCommitted[op](onCommitted)
    listenersAttached = attach
  }

  return {
    setEnabled(on: boolean) {
      enabled = on && Boolean(chromeDownloads())
      if (enabled) {
        setListeners(true)
        void ensureHydrated().then(() => flushPendingDeliveries())
      } else {
        relayReady = false
        hydrated = undefined
        setListeners(false)
        for (const rec of cdpPending.values()) clearCdpTimers(rec)
        cdpPending.clear()
        unclaimedItems.clear()
        claimed.clear()
        pendingDeliveries.clear()
        for (const childTabId of [...transientPopups.keys()]) cleanupPopup(childTabId)
        void chrome.storage?.session?.remove(ACTIVE_DOWNLOADS_STORAGE_KEY).catch(() => undefined)
      }
    },
    setRelayReady(ready: boolean) {
      relayReady = ready && enabled
      if (relayReady) void ensureHydrated().then(() => flushPendingDeliveries())
    },
    isEnabled: () => enabled,
    onTabUrl(tabId: number, url: string) {
      if (url) tabUrls.set(tabId, url)
    },
    onDebuggerEvent(tabId: number, method: string, params: JsonObject) {
      if (!enabled) return
      if (method === "Page.downloadWillBegin") {
        const ownerTabId = ctx.relayTabs.has(tabId) ? tabId : transientPopups.get(tabId)?.openerTabId
        const guid = typeof params.guid === "string" ? params.guid : ""
        if (ownerTabId === undefined || !guid) return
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
        reopenConflictingProvisional([url], rec.at)
        cdpPending.set(guid, rec)
        armExpiryTimer(rec)
        ctx.send({
          method: "downloads.started",
          params: { tabId: ownerTabId, id: guid, url: safeDownloadUrl(url), suggestedFilename },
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
        if (!guid) return
        const pendingRec = cdpPending.get(guid)
        const claimedEntry = !pendingRec
          ? [...claimed.values()].find((entry) => entry.guid === guid && entry.provisional)
          : undefined
        const rec = pendingRec ?? claimedEntry?.provisional?.rec
        if (!rec) return
        if (typeof params.totalBytes === "number") rec.totalBytes = params.totalBytes
        if (typeof params.receivedBytes === "number") rec.receivedBytes = params.receivedBytes
        if (typeof params.state === "string") rec.cdpState = params.state
        if (pendingRec && isTerminalCdpState(rec.cdpState)) {
          reconcile()
          if (rec.cdpState === "canceled" && cdpPending.has(guid) && rec.cancelTimer === undefined) {
            rec.cancelTimer = clock.setTimeout(() => {
              const current = cdpPending.get(guid)
              if (current) failCdpRecord(current, "cancelled", "CANCELED")
            }, CANCEL_GRACE_MS)
          }
        }
      }
    },
    onTabRemoved(tabId: number) {
      tabUrls.delete(tabId)
      const popup = transientPopups.get(tabId)
      if (popup && popup.closeTimer === undefined) {
        const wr = chromeWebRequest()
        if (wr) {
          wr.onBeforeRequest.removeListener(popup.onBeforeRequest)
          wr.onBeforeRedirect.removeListener(popup.onBeforeRedirect)
        }
        popup.closeTimer = clock.setTimeout(() => cleanupPopup(tabId), POPUP_CLOSE_GRACE_MS)
      }
    },
  }
}

export type RelayDownloads = ReturnType<typeof createRelayDownloads>