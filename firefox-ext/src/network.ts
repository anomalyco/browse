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
export type TabGrant = { readonly id: symbol; readonly source: TabGrantSource; readonly grantedAt: number }

export type CaptureLease = {
  readonly leaseId: string
  readonly bodies: boolean
  readonly maxBodyBytes: number
}

export type EmitFn = (event: string, params: Record<string, unknown>) => void

const MAX_HOPS = 2000
const NET_QUIET_ARM_MS = 5_000
const PENDING_POPUP_TTL_MS = 10_000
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
  timer: ReturnType<typeof setTimeout>
  until: number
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

const UTF8_ENCODER = new TextEncoder()

function formEncodeUtf8Bytes(bytes: Uint8Array): string {
  let out = ""
  for (let i = 0; i < bytes.length; i++) {
    const b = bytes[i]!
    if (
      (b >= 0x30 && b <= 0x39) ||
      (b >= 0x41 && b <= 0x5a) ||
      (b >= 0x61 && b <= 0x7a) ||
      b === 0x2a ||
      b === 0x2d ||
      b === 0x2e ||
      b === 0x5f
    ) {
      out += String.fromCharCode(b)
    } else if (b === 0x20) {
      out += "+"
    } else {
      out += "%" + b.toString(16).toUpperCase().padStart(2, "0")
    }
  }
  return out
}

/** Encodes `text` into application/x-www-form-urlencoded ASCII, stopping on whole Unicode code points
 *  before exceeding `maxBytes` UTF-8 bytes (so percent-escapes and multi-byte chars are never split). */
function formEncodeCapped(text: string, maxBytes: number): { encoded: string; bytesUsed: number; truncated: boolean } {
  if (maxBytes <= 0) return { encoded: "", bytesUsed: 0, truncated: text.length > 0 }
  let out = ""
  let used = 0
  let truncated = false
  for (const ch of text) {
    const enc = formEncodeUtf8Bytes(UTF8_ENCODER.encode(ch))
    if (used + enc.length > maxBytes) {
      truncated = true
      break
    }
    out += enc
    used += enc.length
  }
  return { encoded: out, bytesUsed: used, truncated }
}

/** Trims any incomplete trailing multi-byte UTF-8 sequence so decoding never expands a truncated tail into U+FFFD. */
function trimIncompleteUtf8Tail(bytes: Uint8Array): Uint8Array {
  const len = bytes.length
  if (len === 0) return bytes
  let cont = 0
  while (cont < 3 && cont < len && (bytes[len - 1 - cont]! & 0xc0) === 0x80) {
    cont++
  }
  if (cont === len) return bytes.subarray(0, 0)
  const leadIdx = len - 1 - cont
  const lead = bytes[leadIdx]!
  let expected = 1
  if ((lead & 0x80) === 0) expected = 1
  else if ((lead & 0xe0) === 0xc0) expected = 2
  else if ((lead & 0xf0) === 0xe0) expected = 3
  else if ((lead & 0xf8) === 0xf0) expected = 4
  else return bytes
  const actual = cont + 1
  return actual < expected ? bytes.subarray(0, leadIdx) : bytes
}

/** Caps request body UTF-8 bytes BEFORE decoding or serialization.
 *  Serializes `formData` as true `application/x-www-form-urlencoded` so downstream redactors parse field names
 *  and scrub credentials accurately while strictly budgeting keys, separators, and values in UTF-8 bytes. */
export function decodeBodyCapped(rb: BrowserRequestBody | undefined, maxBytes: number): string | null {
  if (!rb || maxBytes <= 0) return null
  if (rb.formData) {
    try {
      const parts: string[] = []
      let remaining = maxBytes
      let stopped = false
      for (const [key, values] of Object.entries(rb.formData)) {
        if (stopped || remaining <= 0) break
        const encodedKey = formEncodeUtf8Bytes(UTF8_ENCODER.encode(key))
        const list = Array.isArray(values) ? values : []
        for (const v of list) {
          const sepBytes = parts.length > 0 ? 1 : 0
          const prefixBytes = sepBytes + encodedKey.length + 1 // [&]key=
          if (prefixBytes > remaining) {
            stopped = true
            break
          }
          const valueBudget = remaining - prefixBytes
          const encVal = formEncodeCapped(String(v), valueBudget)
          parts.push(`${encodedKey}=${encVal.encoded}`)
          remaining -= prefixBytes + encVal.bytesUsed
          if (encVal.truncated || remaining <= 0) {
            stopped = true
            break
          }
        }
      }
      return parts.length > 0 ? parts.join("&") : ""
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
    const clean = trimIncompleteUtf8Tail(combined)
    try {
      return new TextDecoder("utf-8", { fatal: false }).decode(clean)
    } catch {
      return null
    }
  }
  return null
}

export function createNetworkManager(onBadgeChange?: () => void) {
  const authorizedTabs = new Map<number, TabGrant>()
  const pendingPopups = new Map<number, { readonly openerTabId: number; readonly createdAt: number }>()
  const attachLeases = new Map<number, Set<string>>()
  const pendingAttachLeases = new Map<number, Map<string, symbol>>()
  const captureLeases = new Map<number, Map<string, CaptureLease>>()
  const captureListeners = new Map<number, CaptureListenerSet>()
  const netQuietListeners = new Map<number, NetQuietListenerSet>()
  const requestHops = new Map<string, { hop: number; previousUrl: string }>()
  let emitFn: EmitFn = () => {}

  function isAuthorized(tabId: number): boolean {
    return authorizedTabs.has(tabId)
  }

  function getTabGrant(tabId: number): TabGrant | undefined {
    return authorizedTabs.get(tabId)
  }

  function hasExactGrant(tabId: number, grant: TabGrant): boolean {
    const cur = authorizedTabs.get(tabId)
    return cur !== undefined && cur.id === grant.id
  }

  function isTracked(tabId: number): boolean {
    const leases = attachLeases.get(tabId)
    return authorizedTabs.has(tabId) && leases !== undefined && leases.size > 0
  }

  function grantTab(tabId: number, source: TabGrantSource): TabGrant {
    pendingPopups.delete(tabId)
    const existing = authorizedTabs.get(tabId)
    if (existing) return existing
    const grant: TabGrant = { id: Symbol("tab-grant"), source, grantedAt: Date.now() }
    authorizedTabs.set(tabId, grant)
    onBadgeChange?.()
    return grant
  }

  function promotePendingPopup(tabId: number): TabGrant | undefined {
    const pending = pendingPopups.get(tabId)
    if (!pending) return undefined
    pendingPopups.delete(tabId)
    if (Date.now() - pending.createdAt > PENDING_POPUP_TTL_MS) return undefined
    if (!authorizedTabs.has(pending.openerTabId)) return undefined
    return grantTab(tabId, "popup")
  }

  /** Reserves an attach lease BEFORE awaiting browser APIs so a concurrent detach invalidates it. */
  function reserveAttachLease(tabId: number, leaseId: string): symbol {
    let pending = pendingAttachLeases.get(tabId)
    if (!pending) {
      pending = new Map()
      pendingAttachLeases.set(tabId, pending)
    }
    const token = Symbol("attach-reservation")
    pending.set(leaseId, token)
    return token
  }

  function cancelAttachReservation(tabId: number, leaseId: string, token: symbol) {
    const pending = pendingAttachLeases.get(tabId)
    if (pending?.get(leaseId) === token) {
      pending.delete(leaseId)
      if (pending.size === 0) pendingAttachLeases.delete(tabId)
    }
  }

  /** Activates a reserved attach lease ONLY if its exact reservation and tab grant are still live. */
  function activateAttachLease(tabId: number, leaseId: string, token: symbol, grant: TabGrant): boolean {
    const pending = pendingAttachLeases.get(tabId)
    if (pending?.get(leaseId) !== token) return false
    pending.delete(leaseId)
    if (pending.size === 0) pendingAttachLeases.delete(tabId)
    if (!hasExactGrant(tabId, grant)) return false
    let set = attachLeases.get(tabId)
    if (!set) {
      set = new Set()
      attachLeases.set(tabId, set)
    }
    set.add(leaseId)
    onBadgeChange?.()
    return true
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
    const pending = pendingAttachLeases.get(tabId)
    if (leaseId) {
      const removedActive = set ? set.delete(leaseId) : false
      const removedPending = pending ? pending.delete(leaseId) : false
      if (set && set.size === 0) {
        attachLeases.delete(tabId)
        disarmNetQuiet(tabId)
      }
      if (pending && pending.size === 0) {
        pendingAttachLeases.delete(tabId)
      }
      if (removedActive || removedPending) onBadgeChange?.()
      return removedActive || removedPending
    }
    const hadAny = Boolean(set?.size || pending?.size)
    attachLeases.delete(tabId)
    pendingAttachLeases.delete(tabId)
    disarmNetQuiet(tabId)
    if (hadAny) onBadgeChange?.()
    return hadAny
  }

  function hasAttachLease(tabId: number, leaseId: string): boolean {
    return attachLeases.get(tabId)?.has(leaseId) === true || pendingAttachLeases.get(tabId)?.has(leaseId) === true
  }

  function hasAnyAttachOrReservation(tabId: number): boolean {
    return (attachLeases.get(tabId)?.size ?? 0) > 0 || (pendingAttachLeases.get(tabId)?.size ?? 0) > 0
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
    const until = Date.now() + Math.max(100, durationMs)
    // Already watching: keep the listeners (and the requests they've seen) and only push the expiry out.
    const active = netQuietListeners.get(tabId)
    if (active) {
      if (until <= active.until) return
      clearTimeout(active.timer)
      active.until = until
      active.timer = setTimeout(() => disarmNetQuiet(tabId), until - Date.now())
      return
    }
    const filter = { urls: ["<all_urls>"], tabId, types: NET_QUIET_TYPES }
    const onBeforeRequest = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId)) return
      emitFn("net.started", {
        tabId: d.tabId,
        requestId: String(d.requestId),
        resourceType: d.type || "other",
      })
    }
    const onBeforeRedirect = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    const onCompleted = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    const onErrorOccurred = (d: BrowserWebRequestDetails) => {
      if (d.tabId !== tabId || !isTracked(tabId)) return
      emitFn("net.done", { tabId: d.tabId, requestId: String(d.requestId) })
    }
    // Lightweight metadata-only listeners: zero extraInfoSpecs (no bodies, no headers). They keep running during a
    // network capture: capture events go to the capture stream only, so the quiet signal needs its own.
    ffBrowser().webRequest.onBeforeRequest.addListener(onBeforeRequest, filter)
    ffBrowser().webRequest.onBeforeRedirect.addListener(onBeforeRedirect, filter)
    ffBrowser().webRequest.onCompleted.addListener(onCompleted, filter)
    ffBrowser().webRequest.onErrorOccurred.addListener(onErrorOccurred, filter)
    const timer = setTimeout(() => disarmNetQuiet(tabId), until - Date.now())
    netQuietListeners.set(tabId, { timer, until, onBeforeRequest, onBeforeRedirect, onCompleted, onErrorOccurred })
  }

  function revokeTab(tabId: number, notifyRelay = false) {
    const wasAuthorized = authorizedTabs.has(tabId)
    const wasTracked = isTracked(tabId)
    authorizedTabs.delete(tabId)
    pendingPopups.delete(tabId)
    for (const [childId, pending] of pendingPopups.entries()) {
      if (pending.openerTabId === tabId) pendingPopups.delete(childId)
    }
    attachLeases.delete(tabId)
    pendingAttachLeases.delete(tabId)
    disableCaptureLease(tabId)
    disarmNetQuiet(tabId)
    onBadgeChange?.()
    if (notifyRelay && (wasTracked || wasAuthorized)) {
      emitFn("tab.removed", { tabId })
    }
  }

  function clearAll() {
    for (const tabId of [...captureListeners.keys()]) removeCaptureListeners(tabId)
    for (const tabId of [...netQuietListeners.keys()]) disarmNetQuiet(tabId)
    authorizedTabs.clear()
    pendingPopups.clear()
    attachLeases.clear()
    pendingAttachLeases.clear()
    captureLeases.clear()
    requestHops.clear()
    onBadgeChange?.()
  }

  function attachListeners(emit: EmitFn) {
    emitFn = emit

    ffBrowser().tabs.onCreated.addListener((tab) => {
      // Only forward popups opened by an already-authorized tab; never forward personal tabs.
      if (typeof tab.id !== "number" || typeof tab.openerTabId !== "number") return
      const openerGrant = authorizedTabs.get(tab.openerTabId)
      if (!openerGrant) return
      // Popups from a user-lent tab are only adopted while an agent is actively working in it; never grant
      // them upfront so an idle lent tab's personal popup cannot be used unless the relay explicitly attaches.
      if (openerGrant.source === "lent") {
        pendingPopups.set(tab.id, { openerTabId: tab.openerTabId, createdAt: Date.now() })
      } else {
        grantTab(tab.id, "popup")
      }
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
    getTabGrant,
    hasExactGrant,
    isTracked,
    grantTab,
    promotePendingPopup,
    revokeTab,
    reserveAttachLease,
    cancelAttachReservation,
    activateAttachLease,
    addAttachLease,
    removeAttachLease,
    hasAttachLease,
    hasAnyAttachOrReservation,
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