// Per-connection tab ownership grants, attach/capture leases, and dynamic per-tab webRequest observation.
// Security invariants:
// 1. ZERO webRequest listeners are registered at idle; listeners exist ONLY for authorized tabs with an active
//    capture lease or brief post-navigation network-quiet watch, scoped by `{ urls: ["<all_urls>"], tabId }`.
// 2. When `bodies: false` (default metadata-only), `requestBody` and `requestHeaders` extraInfoSpecs are NEVER
//    requested, POST bytes are NEVER decoded, `postData` is NEVER transmitted, and sensitive headers are stripped.
// 3. When `bodies: true`, request body bytes/formData are capped BEFORE decoding/serialization.

import {
  ffBrowser,
  type BrowserHttpHeader,
  type BrowserRequestBody,
  type BrowserWebRequestDetails,
} from "./browser"

export type TabGrantSource = "created" | "popup" | "lent"
export type TabGrant = { readonly source: TabGrantSource; readonly grantedAt: number }

export type CaptureLease = {
  readonly leaseId: string
  readonly bodies: boolean
  readonly maxBodyBytes: number
}

export type EmitFn = (event: string, params: Record<string, unknown>) => void

const MAX_HOPS = 2000
const NET_QUIET_ARM_MS = 5_000
const NET_QUIET_TYPES = ["main_frame", "sub_frame", "script", "xmlhttprequest", "other"]

const METADATA_SAFE_HEADERS = new Set([
  "content-type",
  "content-length",
  "location",
  "cache-control",
  "etag",
  "last-modified",
  "content-encoding",
  "content-disposition",
])

const REDACTED_HEADERS = new Set([
  "authorization",
  "proxy-authorization",
  "cookie",
  "set-cookie",
  "proxy-authenticate",
  "www-authenticate",
])

type CaptureListenerSet = {
  readonly bodies: boolean
  readonly onBeforeRequest: (d: BrowserWebRequestDetails) => void
  readonly onSendHeaders?: (d: BrowserWebRequestDetails) => void
  readonly onBeforeRedirect: (d: BrowserWebRequestDetails) => void
  readonly onResponseStarted: (d: BrowserWebRequestDetails) => void
  readonly onCompleted: (d: BrowserWebRequestDetails) => void
  readonly onErrorOccurred: (d: BrowserWebRequestDetails) => void
}

type NetQuietListenerSet = {
  readonly timer: ReturnType<typeof setTimeout>
  readonly onBeforeRequest: (d: BrowserWebRequestDetails) => void
  readonly onBeforeRedirect: (d: BrowserWebRequestDetails) => void
  readonly onCompleted: (d: BrowserWebRequestDetails) => void
  readonly onErrorOccurred: (d: BrowserWebRequestDetails) => void
}

function normalizeHeaders(list: BrowserHttpHeader[] | undefined, metadataOnly: boolean): Array<[string, string]> {
  if (!Array.isArray(list)) return []
  const out: Array<[string, string]> = []
  for (const h of list) {
    const name = String(h.name || "")
    const lower = name.toLowerCase()
    if (!name || REDACTED_HEADERS.has(lower)) continue
    if (metadataOnly && !METADATA_SAFE_HEADERS.has(lower)) continue
    out.push([name, String(h.value || "")])
  }
  return out
}

/** Caps request body bytes BEFORE UTF-8 decoding or JSON serialization. */
export function decodeBodyCapped(rb: BrowserRequestBody | undefined, maxBytes: number): string | null {
  if (!rb || maxBytes <= 0) return null
  if (rb.formData) {
    try {
      const capped: Record<string, string[]> = {}
      let budget = maxBytes
      for (const [key, values] of Object.entries(rb.formData)) {
        if (budget <= 0) break
        const nextValues: string[] = []
        for (const v of Array.isArray(values) ? values : []) {
          const text = String(v)
          if (text.length > budget) {
            nextValues.push(text.slice(0, budget))
            budget = 0
            break
          }
          nextValues.push(text)
          budget -= text.length
        }
        capped[key] = nextValues
      }
      const serialized = JSON.stringify(capped)
      return serialized.length > maxBytes ? serialized.slice(0, maxBytes) : serialized
    } catch {
      return null
    }
  }
  if (Array.isArray(rb.raw) && rb.raw.length > 0) {
    const chunks: Uint8Array[] = []
    let remaining = maxBytes
    for (const part of rb.raw) {
      if (remaining <= 0 || !part?.bytes) break
      const view = new Uint8Array(part.bytes)
      const slice = view.byteLength > remaining ? view.subarray(0, remaining) : view
      chunks.push(slice)
      remaining -= slice.byteLength
    }
    if (chunks.length === 0) return null
    const total = chunks.reduce((sum, c) => sum + c.byteLength, 0)
    const combined = new Uint8Array(total)
    let offset = 0
    for (const c of chunks) {
      combined.set(c, offset)
      offset += c.byteLength
    }
    try {
      return new TextDecoder("utf-8", { fatal: false }).decode(combined)
    } catch {
      return null
    }
  }
  return null
}

export function createNetworkManager(onBadgeChange?: () => void) {
  const authorizedTabs = new Map<number, TabGrant>()
  const attachLeases = new Map<number, Set<string>>()
  const captureLeases = new Map<number, Map<string, CaptureLease>>()
  const captureListeners = new Map<number, CaptureListenerSet>()
  const netQuietListeners = new Map<number, NetQuietListenerSet>()
  const requestHops = new Map<string, { hop: number; previousUrl: string }>()
  let emitFn: EmitFn = () => {}

  function isAuthorized(tabId: number): boolean {
    return authorizedTabs.has(tabId)
  }

  function isTracked(tabId: number): boolean {
    const leases = attachLeases.get(tabId)
    return authorizedTabs.has(tabId) && leases !== undefined && leases.size > 0
  }

  function grantTab(tabId: number, source: TabGrantSource) {
    if (!authorizedTabs.has(tabId)) {
      authorizedTabs.set(tabId, { source, grantedAt: Date.now() })
      onBadgeChange?.()
    }
  }

  function addAttachLease(tabId: number, leaseId: string) {
    let set = attachLeases.get(tabId)
    if (!set) {
      set = new Set()
      attachLeases.set(tabId, set)
    }
    set.add(leaseId)
    onBadgeChange?.()
  }

  function removeAttachLease(tabId: number, leaseId?: string): boolean {
    const set = attachLeases.get(tabId)
    if (!set) return false
    if (leaseId) {
      const removed = set.delete(leaseId)
      if (set.size === 0) {
        attachLeases.delete(tabId)
        disarmNetQuiet(tabId)
      }
      onBadgeChange?.()
      return removed
    }
    attachLeases.delete(tabId)
    disarmNetQuiet(tabId)
    onBadgeChange?.()
    return true
  }

  function hasAttachLease(tabId: number, leaseId: string): boolean {
    return attachLeases.get(tabId)?.has(leaseId) === true
  }

  function currentHopId(rawId: string): string {
    const state = requestHops.get(rawId)
    return state ? `${rawId}:r${state.hop}` : rawId
  }

  function bumpHop(rawId: string, url: string) {
    const prev = requestHops.get(rawId)
    if (requestHops.size >= MAX_HOPS) {
      const oldest = requestHops.keys().next().value
      if (oldest !== undefined) requestHops.delete(oldest)
    }
    requestHops.set(rawId, { hop: (prev ? prev.hop : 0) + 1, previousUrl: url })
  }

  function removeCaptureListeners(tabId: number) {
    const active = captureListeners.get(tabId)
    if (!active) return
    captureListeners.delete(tabId)
    ffBrowser().webRequest.onBeforeRequest.removeListener(active.onBeforeRequest)
    if (active.onSendHeaders) ffBrowser().webRequest.onSendHeaders.removeListener(active.onSendHeaders)
    ffBrowser().webRequest.onBeforeRedirect.removeListener(active.onBeforeRedirect)
    ffBrowser().webRequest.onResponseStarted.removeListener(active.onResponseStarted)
    ffBrowser().webRequest.onCompleted.removeListener(active.onCompleted)
    ffBrowser().webRequest.onErrorOccurred.removeListener(active.onErrorOccurred)
  }

  function installCaptureListeners(tabId: number, bodies: boolean, maxBodyBytes: number) {
    removeCaptureListeners(tabId)
    const filter = { urls: ["<all_urls>"], tabId }
    const metadataOnly = !bodies

    const onBeforeRequest = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
      const rawId = String(d.requestId)
      const prev = requestHops.get(rawId)
      const reqId = prev ? `${rawId}:r${prev.hop}` : rawId
      const redirectOf = prev ? prev.previousUrl : null
      const payload: Record<string, unknown> = {
        tabId: d.tabId,
        frameId: d.frameId ?? 0,
        requestId: reqId,
        redirectOf,
        url: d.url || "",
        method: d.method || "GET",
        resourceType: d.type || "other",
      }
      if (bodies) {
        payload.postData = decodeBodyCapped(d.requestBody, maxBodyBytes)
      }
      emitFn("net.request", payload)
    }

    const onSendHeaders = bodies
      ? (d: BrowserWebRequestDetails) => {
          if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
          emitFn("net.sendHeaders", {
            tabId: d.tabId,
            requestId: currentHopId(String(d.requestId)),
            headers: normalizeHeaders(d.requestHeaders, false),
          })
        }
      : undefined

    const onBeforeRedirect = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
      const rawId = String(d.requestId)
      const prev = requestHops.get(rawId)
      const reqId = prev ? `${rawId}:r${prev.hop}` : rawId
      const headers = normalizeHeaders(d.responseHeaders, metadataOnly)
      emitFn("net.response", {
        tabId: d.tabId,
        requestId: reqId,
        status: d.statusCode || 0,
        statusText: d.statusLine || "",
        headers,
      })
      emitFn("net.finished", {
        tabId: d.tabId,
        requestId: reqId,
        status: d.statusCode || 0,
        headers,
      })
      bumpHop(rawId, d.url || "")
    }

    const onResponseStarted = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
      emitFn("net.response", {
        tabId: d.tabId,
        requestId: currentHopId(String(d.requestId)),
        status: d.statusCode || 0,
        statusText: d.statusLine || "",
        headers: normalizeHeaders(d.responseHeaders, metadataOnly),
      })
    }

    const onCompleted = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
      const rawId = String(d.requestId)
      const reqId = currentHopId(rawId)
      requestHops.delete(rawId)
      emitFn("net.finished", {
        tabId: d.tabId,
        requestId: reqId,
        status: d.statusCode || 0,
        headers: normalizeHeaders(d.responseHeaders, metadataOnly),
      })
    }

    const onErrorOccurred = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !authorizedTabs.has(tabId) || !captureLeases.has(tabId)) return
      const rawId = String(d.requestId)
      const reqId = currentHopId(rawId)
      requestHops.delete(rawId)
      emitFn("net.failed", {
        tabId: d.tabId,
        requestId: reqId,
        error: d.error || "request failed",
      })
    }

    if (bodies) {
      ffBrowser().webRequest.onBeforeRequest.addListener(onBeforeRequest, filter, ["requestBody"])
      if (onSendHeaders) ffBrowser().webRequest.onSendHeaders.addListener(onSendHeaders, filter, ["requestHeaders"])
    } else {
      // Metadata-only: NEVER request `requestBody` or `requestHeaders`.
      ffBrowser().webRequest.onBeforeRequest.addListener(onBeforeRequest, filter)
    }
    ffBrowser().webRequest.onBeforeRedirect.addListener(onBeforeRedirect, filter, ["responseHeaders"])
    ffBrowser().webRequest.onResponseStarted.addListener(onResponseStarted, filter, ["responseHeaders"])
    ffBrowser().webRequest.onCompleted.addListener(onCompleted, filter, ["responseHeaders"])
    ffBrowser().webRequest.onErrorOccurred.addListener(onErrorOccurred, filter)

    captureListeners.set(tabId, {
      bodies,
      onBeforeRequest,
      onSendHeaders,
      onBeforeRedirect,
      onResponseStarted,
      onCompleted,
      onErrorOccurred,
    })
  }

  function enableCaptureLease(tabId: number, lease: CaptureLease) {
    let tabLeases = captureLeases.get(tabId)
    if (tabLeases) {
      const existing = tabLeases.get(lease.leaseId)
      if (existing) return // Idempotent replay for the same leaseId
      for (const other of tabLeases.values()) {
        if (other.bodies !== lease.bodies) {
          throw { code: "refused", message: "conflicting network capture bodies mode on tab" }
        }
      }
    } else {
      tabLeases = new Map()
      captureLeases.set(tabId, tabLeases)
    }
    tabLeases.set(lease.leaseId, lease)
    let maxCap = lease.maxBodyBytes
    for (const l of tabLeases.values()) maxCap = Math.min(maxCap, l.maxBodyBytes)
    if (!captureListeners.has(tabId)) {
      installCaptureListeners(tabId, lease.bodies, maxCap)
    }
  }

  function disableCaptureLease(tabId: number, leaseId?: string): boolean {
    const tabLeases = captureLeases.get(tabId)
    if (!tabLeases) return false
    if (leaseId) {
      const existed = tabLeases.delete(leaseId)
      if (tabLeases.size === 0) {
        captureLeases.delete(tabId)
        removeCaptureListeners(tabId)
      }
      return existed
    }
    captureLeases.delete(tabId)
    removeCaptureListeners(tabId)
    return true
  }

  function hasCaptureLease(tabId: number, leaseId: string): boolean {
    return captureLeases.get(tabId)?.has(leaseId) === true
  }

  function disarmNetQuiet(tabId: number) {
    const active = netQuietListeners.get(tabId)
    if (!active) return
    netQuietListeners.delete(tabId)
    clearTimeout(active.timer)
    ffBrowser().webRequest.onBeforeRequest.removeListener(active.onBeforeRequest)
    ffBrowser().webRequest.onBeforeRedirect.removeListener(active.onBeforeRedirect)
    ffBrowser().webRequest.onCompleted.removeListener(active.onCompleted)
    ffBrowser().webRequest.onErrorOccurred.removeListener(active.onErrorOccurred)
  }

  function armNetQuiet(tabId: number, durationMs = NET_QUIET_ARM_MS) {
    if (!authorizedTabs.has(tabId) || !isTracked(tabId)) return
    disarmNetQuiet(tabId)
    const filter = { urls: ["<all_urls>"], tabId, types: NET_QUIET_TYPES }
    const onBeforeRequest = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId) || captureLeases.has(tabId)) return
      emitFn("net.started", {
        tabId: d.tabId,
        requestId: String(d.requestId),
        resourceType: d.type || "other",
      })
    }
    const onBeforeRedirect = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId) || captureLeases.has(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    const onCompleted = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId) || captureLeases.has(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    const onErrorOccurred = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId) || captureLeases.has(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    // Lightweight metadata-only listeners: zero extraInfoSpecs (no bodies, no headers).
    ffBrowser().webRequest.onBeforeRequest.addListener(onBeforeRequest, filter)
    ffBrowser().webRequest.onBeforeRedirect.addListener(onBeforeRedirect, filter)
    ffBrowser().webRequest.onCompleted.addListener(onCompleted, filter)
    ffBrowser().webRequest.onErrorOccurred.addListener(onErrorOccurred, filter)
    const timer = setTimeout(() => disarmNetQuiet(tabId), Math.max(100, durationMs))
    netQuietListeners.set(tabId, { timer, onBeforeRequest, onBeforeRedirect, onCompleted, onErrorOccurred })
  }

  function revokeTab(tabId: number, notifyRelay = false) {
    const wasTracked = isTracked(tabId)
    authorizedTabs.delete(tabId)
    attachLeases.delete(tabId)
    disableCaptureLease(tabId)
    disarmNetQuiet(tabId)
    onBadgeChange?.()
    if (notifyRelay && wasTracked) {
      emitFn("tab.removed", { tabId })
    }
  }

  function clearAll() {
    for (const tabId of [...captureListeners.keys()]) removeCaptureListeners(tabId)
    for (const tabId of [...netQuietListeners.keys()]) disarmNetQuiet(tabId)
    authorizedTabs.clear()
    attachLeases.clear()
    captureLeases.clear()
    requestHops.clear()
    onBadgeChange?.()
  }

  function attachListeners(emit: EmitFn) {
    emitFn = emit

    ffBrowser().tabs.onCreated.addListener((tab) => {
      // Only grant and forward popups opened by an already-authorized agent tab; never forward personal tabs.
      if (typeof tab.id !== "number" || typeof tab.openerTabId !== "number" || !authorizedTabs.has(tab.openerTabId)) return
      grantTab(tab.id, "popup")
      emitFn("tab.created", {
        tabId: tab.id,
        openerTabId: tab.openerTabId,
        windowId: tab.windowId ?? null,
        url: tab.url || tab.pendingUrl || "about:blank",
      })
    })

    ffBrowser().tabs.onRemoved.addListener((tabId) => {
      revokeTab(tabId, true)
    })

    ffBrowser().webNavigation.onBeforeNavigate.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.started", {
        tabId: d.tabId,
        frameId: d.frameId,
        parentFrameId: d.parentFrameId ?? -1,
        url: d.url || "",
      })
    })

    ffBrowser().webNavigation.onCommitted.addListener((d) => {
      if (!isTracked(d.tabId)) return
      if (d.frameId === 0) armNetQuiet(d.tabId)
      emitFn("nav.committed", {
        tabId: d.tabId,
        frameId: d.frameId,
        parentFrameId: d.parentFrameId ?? -1,
        url: d.url || "",
      })
    })

    ffBrowser().webNavigation.onDOMContentLoaded.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.domContentLoaded", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" })
    })

    ffBrowser().webNavigation.onCompleted.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.completed", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" })
    })

    ffBrowser().webNavigation.onReferenceFragmentUpdated.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.urlChanged", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" })
    })

    ffBrowser().webNavigation.onHistoryStateUpdated.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.urlChanged", { tabId: d.tabId, frameId: d.frameId, url: d.url || "" })
    })

    ffBrowser().webNavigation.onErrorOccurred.addListener((d) => {
      if (!isTracked(d.tabId)) return
      emitFn("nav.aborted", {
        tabId: d.tabId,
        frameId: d.frameId,
        url: d.url || "",
        error: d.error || "navigation error",
      })
    })
  }

  return {
    authorizedTabs,
    attachLeases,
    captureLeases,
    isAuthorized,
    isTracked,
    grantTab,
    revokeTab,
    addAttachLease,
    removeAttachLease,
    hasAttachLease,
    enableCaptureLease,
    disableCaptureLease,
    hasCaptureLease,
    armNetQuiet,
    disarmNetQuiet,
    clearAll,
    attachListeners,
  }
}

export type NetworkManager = ReturnType<typeof createNetworkManager>