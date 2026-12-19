// RPC dispatcher and popup/options UI handler for OpenCode Browse (Firefox MV2 WebExtension).
// Enforces strict per-connection tab ownership grants, targeted-only screenshots (no captureVisibleTab fallback),
// explicit `about:blank` preservation, lease-aware attach/capture lifecycle, and docToken forwarding.

import { decodeNetworkCaptureParams, firefoxHelperBundleVersion } from "../../src/shared/wire"
import {
  ffBrowser,
  hasFfBrowser,
  type BrowserEventTarget,
  type BrowserFrameInfo,
  type BrowserNavDetails,
} from "./browser"
import {
  createAutoPairInterceptor,
  hasPersistedCredentials,
  isShareableTabUrl,
  type PendingPairLaunch,
} from "./autopair"
import {
  createConsoleCapture,
  isMissingReceiver,
  LABS_CONSOLE_KEY,
  setConsoleHooks,
  type ConsoleCapture,
} from "./console"
import { createNetworkManager, type NetworkManager, type TabGrant } from "./network"
import { createFirefoxRelayClient, FIREFOX_STORAGE_KEYS } from "./relay-client"

const CONTENT_SCRIPTS = ["helpers-bundle.js", "content-bundle.js"] as const

type ContentResponse = {
  ok?: boolean
  docToken?: string
  result?: unknown
  error?: Record<string, unknown>
}

function errorMessage(err: unknown): string {
  if (err && typeof err === "object" && "message" in err && typeof (err as { message?: unknown }).message === "string") {
    return (err as { message: string }).message
  }
  return String(err)
}

function isClosedTabError(err: unknown): boolean {
  const m = errorMessage(err).toLowerCase()
  return m.includes("invalid tab id") || m.includes("no tab with id")
}

function requireTabIdNumber(raw: unknown): number {
  if (typeof raw !== "number" || !Number.isInteger(raw) || raw < 0) {
    throw { code: "protocol", message: "missing or invalid tabId" }
  }
  return raw
}

export function createBackgroundController(
  net: NetworkManager,
  onBadgeUpdate: () => void,
  consoleCapture?: ConsoleCapture,
) {
  function requireGrant(raw: unknown, isCurrent: () => boolean): { tabId: number; grant: TabGrant } {
    if (!isCurrent()) {
      throw { code: "disconnected", message: "connection closed" }
    }
    const tabId = requireTabIdNumber(raw)
    const grant = net.getTabGrant(tabId)
    if (!grant) {
      throw { code: "refused", message: `tab ${tabId} is not authorized for this connection` }
    }
    return { tabId, grant }
  }

  function assertGrantStillValid(tabId: number, grant: TabGrant, isCurrent: () => boolean, action: string) {
    if (!isCurrent()) {
      throw { code: "disconnected", message: `connection closed before ${action}` }
    }
    if (!net.hasExactGrant(tabId, grant)) {
      throw { code: "refused", message: `tab ${tabId} authorization revoked before ${action}` }
    }
  }

  async function ensureContentAndSend(
    tabId: number,
    frameId: number,
    action: string,
    payload: Record<string, unknown>,
    revalidate?: () => void,
  ): Promise<ContentResponse> {
    revalidate?.()
    const msg = { __bfx: true, action, payload }
    try {
      return (await ffBrowser().tabs.sendMessage(tabId, msg, { frameId })) as ContentResponse
    } catch (err) {
      const m = errorMessage(err)
      if (isClosedTabError(err)) throw { code: "closed", message: m }
      if (isMissingReceiver(err)) {
        try {
          for (const file of CONTENT_SCRIPTS) {
            revalidate?.()
            await ffBrowser().tabs.executeScript(tabId, {
              file,
              frameId,
              runAt: "document_start",
              matchAboutBlank: true,
            })
          }
        } catch (injErr) {
          if (injErr && typeof injErr === "object" && "code" in injErr) throw injErr
          if (isClosedTabError(injErr)) throw { code: "closed", message: errorMessage(injErr) }
          throw { code: "stale", message: "content script unavailable in frame: " + errorMessage(injErr) }
        }
        revalidate?.()
        return (await ffBrowser().tabs.sendMessage(tabId, msg, { frameId })) as ContentResponse
      }
      throw { code: "stale", message: m }
    }
  }

  async function captureTabScreenshot(tabId: number, opts: Record<string, unknown>): Promise<string> {
    // Strictly targeted tab capture only. NEVER fall back to `captureVisibleTab(windowId)` which can capture
    // an unrelated personal tab if focus changes.
    if (typeof ffBrowser().tabs.captureTab !== "function") {
      throw { code: "unsupported", message: "background tab screenshot (browser.tabs.captureTab unavailable)" }
    }
    try {
      return await ffBrowser().tabs.captureTab!(tabId, opts)
    } catch (err) {
      if (isClosedTabError(err)) throw { code: "closed", message: errorMessage(err) }
      throw {
        code: "unsupported",
        message: "background tab screenshot (browser.tabs.captureTab failed: " + errorMessage(err) + ")",
      }
    }
  }

  async function traverseStep(
    tabId: number,
    direction: number,
    revalidate: () => void,
  ): Promise<{ ok: boolean; before: string } | null> {
    const fn = direction < 0 ? ffBrowser().tabs.goBack : ffBrowser().tabs.goForward
    if (typeof fn !== "function") return null
    revalidate()
    const before = (await ffBrowser().tabs.get(tabId)).url || ""
    revalidate()
    let navigated = false
    let resolveNav!: (value: boolean) => void
    const navSeen = new Promise<boolean>((resolve) => {
      resolveNav = resolve
    })
    const onNav = (d: BrowserNavDetails) => {
      if (d && d.tabId === tabId && d.frameId === 0) {
        navigated = true
        resolveNav(true)
      }
    }
    const sources = [
      ffBrowser().webNavigation?.onBeforeNavigate,
      ffBrowser().webNavigation?.onCommitted,
      ffBrowser().webNavigation?.onHistoryStateUpdated,
      ffBrowser().webNavigation?.onReferenceFragmentUpdated,
    ].filter((s): s is BrowserEventTarget<(details: BrowserNavDetails) => void> => Boolean(s))
    for (const s of sources) s.addListener(onNav)
    try {
      revalidate()
      await fn.call(ffBrowser().tabs, tabId)
      if (!navigated) {
        await Promise.race([navSeen, new Promise((r) => setTimeout(r, 150))])
      }
      if (!navigated) {
        revalidate()
        const after = (await ffBrowser().tabs.get(tabId)).url || ""
        navigated = after !== before
      }
      return { ok: navigated, before }
    } catch (err) {
      if (err && typeof err === "object" && "code" in err) throw err
      return { ok: false, before }
    } finally {
      for (const s of sources) s.removeListener(onNav)
    }
  }

  async function handleRpc(
    method: string,
    params: Record<string, unknown>,
    isCurrent: () => boolean = () => true,
  ): Promise<unknown> {
    async function openTabInNewWindow(url: string, active: boolean, isCurrent: () => boolean) {
      const win = await ffBrowser().windows.create({ focused: active, url })
      const tab = win.tabs?.[0]
      if (!tab || typeof tab.id !== "number") {
        throw { code: "protocol", message: "windows.create returned no tab" }
      }
      if (!isCurrent()) {
        void ffBrowser().tabs.remove(tab.id).catch(() => {})
        throw { code: "disconnected", message: "connection closed during tabs.create" }
      }
      net.grantTab(tab.id, "created")
      return { tabId: tab.id, windowId: win.id }
    }

    switch (method) {
      // `tabs.list` is intentionally removed: the extension never enumerates unlent personal tabs.

      case "tabs.create": {
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed before tabs.create" }
        // Preserve explicit `about:blank` so Firefox does not substitute a customized new-tab page.
        const url = typeof params.url === "string" && params.url.length > 0 ? params.url : "about:blank"
        const active = Boolean(params.active)
        if (params.newWindow) {
          return openTabInNewWindow(url, active, isCurrent)
        }
        let windowId: number | undefined
        if (params.besideTabId !== undefined) {
          const { tabId: besideId, grant: besideGrant } = requireGrant(params.besideTabId, isCurrent)
          try {
            const refTab = await ffBrowser().tabs.get(besideId)
            windowId = refTab.windowId
          } catch (err) {
            throw { code: "stale", message: "reference tab gone: " + errorMessage(err) }
          }
          assertGrantStillValid(besideId, besideGrant, isCurrent, "tabs.create")
        }
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed before tabs.create" }
        const createOpts: { url: string; active: boolean; windowId?: number } = { url, active }
        if (typeof windowId === "number") createOpts.windowId = windowId
        let tab
        try {
          tab = await ffBrowser().tabs.create(createOpts)
        } catch (err) {
          if (
            windowId === undefined &&
            params.besideTabId === undefined &&
            isCurrent() &&
            typeof ffBrowser().windows.getAll === "function"
          ) {
            const normalWindows = await ffBrowser().windows.getAll!({ windowTypes: ["normal"] }).catch(() => null)
            if (Array.isArray(normalWindows) && normalWindows.length === 0) {
              if (!isCurrent()) throw { code: "disconnected", message: "connection closed before tabs.create" }
              return openTabInNewWindow(url, active, isCurrent)
            }
          }
          throw err
        }
        if (typeof tab.id !== "number") throw { code: "protocol", message: "tabs.create returned no tabId" }
        if (!isCurrent()) {
          void ffBrowser().tabs.remove(tab.id).catch(() => {})
          throw { code: "disconnected", message: "connection closed during tabs.create" }
        }
        const createdGrant = net.grantTab(tab.id, "created")
        if (active) {
          if (typeof tab.windowId === "number") {
            assertGrantStillValid(tab.id, createdGrant, isCurrent, "tabs.create focus window")
            try {
              await ffBrowser().windows.update(tab.windowId, { focused: true })
            } catch {}
          }
          assertGrantStillValid(tab.id, createdGrant, isCurrent, "tabs.create activate tab")
          try {
            await ffBrowser().tabs.update(tab.id, { active: true })
          } catch {}
        }
        return { tabId: tab.id, windowId: tab.windowId, active: tab.active }
      }

      case "tabs.close": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        if (grant.source === "lent") {
          throw { code: "refused", message: "cannot close a user-lent tab; use tabs.release" }
        }
        const allTabs = await ffBrowser().tabs.query({})
        assertGrantStillValid(tabId, grant, isCurrent, "tabs.close")
        if (allTabs.length <= 1) {
          await ffBrowser().tabs.update(tabId, { url: "about:blank" })
          if (net.hasExactGrant(tabId, grant)) net.revokeTab(tabId, false)
          return { ok: true, navigatedBlank: true }
        }
        net.revokeTab(tabId, false)
        await ffBrowser().tabs.remove(tabId)
        return { ok: true }
      }

      case "tabs.release": {
        const tabId = requireTabIdNumber(params.tabId)
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed before tabs.release" }
        net.revokeTab(tabId, false)
        onBadgeUpdate()
        return { ok: true }
      }

      case "tabs.windows": {
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed" }
        // Only inspect explicitly authorized tabs; never enumerate unrelated personal tabs.
        const requested =
          Array.isArray(params.tabIds) && params.tabIds.length > 0
            ? params.tabIds.filter((id): id is number => typeof id === "number" && Number.isInteger(id))
            : Array.from(net.authorizedTabs.keys())
        const out: Record<string, string> = {}
        for (const tabId of requested) {
          const grant = net.getTabGrant(tabId)
          if (!grant || !isCurrent()) continue
          try {
            const tab = await ffBrowser().tabs.get(tabId)
            if (isCurrent() && net.hasExactGrant(tabId, grant) && typeof tab.windowId === "number") {
              out[String(tabId)] = String(tab.windowId)
            }
          } catch {}
        }
        return out
      }

      case "tabs.attach": {
        if (!isCurrent()) {
          throw { code: "disconnected", message: "connection closed" }
        }
        const tabId = requireTabIdNumber(params.tabId)
        let grant = net.getTabGrant(tabId)
        let promotedPopup = false
        if (!grant) {
          grant = net.promotePendingPopup(tabId)
          promotedPopup = Boolean(grant)
        }
        if (!grant) {
          throw { code: "refused", message: `tab ${tabId} is not authorized for this connection` }
        }
        const leaseId = typeof params.leaseId === "string" && params.leaseId.trim() ? params.leaseId.trim() : "default"
        // Reserve BEFORE awaiting `tabs.get` so a concurrent `tabs.detach` invalidates this pending lease.
        const reservation = net.reserveAttachLease(tabId, leaseId)
        let tab
        try {
          tab = await ffBrowser().tabs.get(tabId).catch((err) => {
            if (isClosedTabError(err)) throw { code: "closed", message: errorMessage(err) }
            throw { code: "protocol", message: errorMessage(err) }
          })
          assertGrantStillValid(tabId, grant, isCurrent, "tabs.attach")
          if (!net.activateAttachLease(tabId, leaseId, reservation, grant)) {
            throw { code: "stale", message: "attach lease cancelled before activation" }
          }
        } catch (err) {
          net.cancelAttachReservation(tabId, leaseId, reservation)
          if (promotedPopup && net.hasExactGrant(tabId, grant) && !net.hasAnyAttachOrReservation(tabId)) {
            net.revokeTab(tabId, false)
          }
          throw err
        }
        onBadgeUpdate()
        return {
          tabId: tab.id,
          windowId: tab.windowId,
          url: tab.url || "about:blank",
          leaseId,
          helpersVersion: firefoxHelperBundleVersion,
        }
      }

      case "tabs.detach": {
        const tabId = requireTabIdNumber(params.tabId)
        const leaseId = typeof params.leaseId === "string" && params.leaseId.trim() ? params.leaseId.trim() : undefined
        const grant = net.getTabGrant(tabId)
        if (leaseId && net.hasAttachLease(tabId, leaseId)) {
          net.removeAttachLease(tabId, leaseId)
          if (!net.isTracked(tabId)) {
            net.disableCaptureLease(tabId)
            consoleCapture?.disable(tabId)
          }
          if (grant?.source === "lent" && !net.hasAnyAttachOrReservation(tabId)) {
            net.revokeTab(tabId, false)
          }
          onBadgeUpdate()
          return { ok: true }
        }
        if (!grant) {
          // Idempotent success if lease was already torn down; refuse unauthorized tab detach without known lease.
          if (leaseId) return { ok: true }
          throw { code: "refused", message: `tab ${tabId} is not authorized for this connection` }
        }
        net.removeAttachLease(tabId, leaseId)
        if (!net.isTracked(tabId)) {
          net.disableCaptureLease(tabId)
          consoleCapture?.disable(tabId)
        }
        if (grant.source === "lent" && !net.hasAnyAttachOrReservation(tabId)) {
          net.revokeTab(tabId, false)
        }
        onBadgeUpdate()
        return { ok: true }
      }

      case "tabs.captureNetwork": {
        const parsed = decodeNetworkCaptureParams(params)
        if (!parsed) throw { code: "protocol", message: "invalid captureNetwork params" }
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed during captureNetwork" }
        if (parsed.enabled) {
          requireGrant(parsed.tabId, isCurrent)
          net.enableCaptureLease(parsed.tabId, {
            leaseId: parsed.leaseId,
            bodies: parsed.bodies,
            maxBodyBytes: parsed.maxBodyBytes,
          })
          return { ok: true, leaseId: parsed.leaseId, bodies: parsed.bodies }
        }
        // Idempotent disable by leaseId (allowed even if tab already closed or was already disabled).
        if (!net.isAuthorized(parsed.tabId) && !net.hasCaptureLease(parsed.tabId, parsed.leaseId)) {
          if (typeof params.leaseId === "string" && params.leaseId.trim()) return { ok: true }
          throw { code: "refused", message: `tab ${parsed.tabId} is not authorized for this connection` }
        }
        net.disableCaptureLease(parsed.tabId, typeof params.leaseId === "string" ? parsed.leaseId : undefined)
        return { ok: true }
      }

      case "tabs.captureConsole": {
        const tabId = requireTabIdNumber(params.tabId)
        const leaseId = typeof params.leaseId === "string" ? params.leaseId.trim() : ""
        if (!leaseId || leaseId.length > 128 || typeof params.enabled !== "boolean") {
          throw { code: "protocol", message: "invalid captureConsole params" }
        }
        if (!consoleCapture) throw { code: "unsupported", message: "unknown method: " + method }
        if (!isCurrent()) throw { code: "disconnected", message: "connection closed during captureConsole" }
        if (params.enabled) {
          const { grant } = requireGrant(tabId, isCurrent)
          await consoleCapture.enable(tabId, leaseId)
          if (!isCurrent() || !net.hasExactGrant(tabId, grant)) {
            consoleCapture.disable(tabId, leaseId)
            throw { code: "refused", message: `tab ${tabId} authorization revoked before captureConsole` }
          }
          // The toggle turned off or the lease was disabled while the frames were being hooked.
          if (!consoleCapture.hasLease(tabId, leaseId) || !consoleCapture.isActive(tabId)) {
            consoleCapture.disable(tabId, leaseId)
            throw { code: "refused", message: "console capture stopped before it started" }
          }
          return { ok: true, leaseId }
        }
        // Idempotent disable by leaseId, even once the tab is closed or released.
        consoleCapture.disable(tabId, leaseId)
        return { ok: true }
      }

      case "tabs.armNetQuiet": {
        const { tabId } = requireGrant(params.tabId, isCurrent)
        const durationMs = typeof params.durationMs === "number" && params.durationMs > 0 ? params.durationMs : undefined
        net.armNetQuiet(tabId, durationMs)
        return { ok: true }
      }

      case "tabs.disarmNetQuiet": {
        const tabId = requireTabIdNumber(params.tabId)
        if (!net.isAuthorized(tabId)) return { ok: true }
        net.disarmNetQuiet(tabId)
        return { ok: true }
      }

      case "tabs.frames": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        const revalidate = () => assertGrantStillValid(tabId, grant, isCurrent, "tabs.frames")
        const tab = await ffBrowser().tabs.get(tabId).catch((err) => {
          if (isClosedTabError(err)) throw { code: "closed", message: errorMessage(err) }
          throw { code: "protocol", message: errorMessage(err) }
        })
        revalidate()
        let frames: BrowserFrameInfo[] | null = null
        try {
          frames = await ffBrowser().webNavigation.getAllFrames({ tabId })
        } catch {
          frames = null
        }
        revalidate()
        const list: Array<{
          frameId: number
          parentFrameId: number
          url: string
          name: string
          docToken: string | null
          helpersVersion: string | null
        }> =
          Array.isArray(frames) && frames.length > 0
            ? frames.map((f) => ({
                frameId: f.frameId,
                parentFrameId: f.parentFrameId,
                url: f.url || "",
                name: "",
                docToken: null,
                helpersVersion: null,
              }))
            : [{ frameId: 0, parentFrameId: -1, url: tab.url || "about:blank", name: "", docToken: null, helpersVersion: null }]
        await Promise.all(
          list.map(async (f) => {
            try {
              revalidate()
              const ping = (await ffBrowser().tabs.sendMessage(
                tabId,
                { __bfx: true, action: "ping", payload: {} },
                { frameId: f.frameId },
              )) as ContentResponse | undefined
              if (ping?.ok && ping.result && typeof ping.result === "object") {
                const info = ping.result as Record<string, unknown>
                if (typeof info.name === "string") f.name = info.name
                if (typeof info.docToken === "string") f.docToken = info.docToken
                else if (typeof ping.docToken === "string") f.docToken = ping.docToken
                if (typeof info.helpersVersion === "string") f.helpersVersion = info.helpersVersion
              }
            } catch {}
          }),
        )
        revalidate()
        return list
      }

      case "tabs.navigate": {
        const { tabId } = requireGrant(params.tabId, isCurrent)
        if (typeof params.url !== "string") throw { code: "protocol", message: "missing url" }
        await ffBrowser().tabs.update(tabId, { url: params.url })
        return { ok: true }
      }

      case "tabs.reload": {
        const { tabId } = requireGrant(params.tabId, isCurrent)
        await ffBrowser().tabs.reload(tabId, { bypassCache: Boolean(params.bypassCache) })
        return { ok: true }
      }

      case "tabs.traverseHistory": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        const revalidate = () => assertGrantStillValid(tabId, grant, isCurrent, "tabs.traverseHistory")
        const delta = Number(params.delta || 0)
        if (delta === 0) return { ok: true }
        if (delta === -1 || delta === 1) {
          const step = await traverseStep(tabId, delta, revalidate)
          if (step !== null) return step
        }
        const res = await ensureContentAndSend(tabId, 0, "historyGo", { delta }, revalidate)
        const ok = Boolean(res?.ok && res.result && typeof res.result === "object" && (res.result as { ok?: unknown }).ok)
        return { ok }
      }

      case "tabs.screenshot": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        await ffBrowser().tabs.get(tabId).catch((err) => {
          if (isClosedTabError(err)) throw { code: "closed", message: errorMessage(err) }
          throw { code: "protocol", message: errorMessage(err) }
        })
        assertGrantStillValid(tabId, grant, isCurrent, "tabs.screenshot")
        const format = params.format === "jpeg" ? "jpeg" : "png"
        const opts: Record<string, unknown> = { format }
        if (format === "jpeg" && typeof params.quality === "number") {
          opts.quality = Math.max(0, Math.min(100, Math.round(params.quality)))
        }
        if (params.rect && typeof params.rect === "object") {
          const rect = params.rect as Record<string, unknown>
          const { x, y, width, height } = rect
          if (
            typeof x === "number" &&
            typeof y === "number" &&
            typeof width === "number" &&
            typeof height === "number" &&
            [x, y, width, height].every((v) => Number.isFinite(v)) &&
            width > 0 &&
            height > 0
          ) {
            opts.rect = { x, y, width, height }
          }
        }
        if (typeof params.scale === "number" && Number.isFinite(params.scale) && params.scale > 0) {
          opts.scale = params.scale
        }
        const dataUrl = await captureTabScreenshot(tabId, opts)
        assertGrantStillValid(tabId, grant, isCurrent, "tabs.screenshot return")
        const comma = dataUrl.indexOf(",")
        return { base64: comma >= 0 ? dataUrl.slice(comma + 1) : dataUrl, format }
      }

      case "frame.rpc": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        const revalidate = () => assertGrantStillValid(tabId, grant, isCurrent, "frame.rpc")
        const frameId = typeof params.frameId === "number" ? params.frameId : 0
        const action = typeof params.action === "string" ? params.action : ""
        const payload =
          params.payload && typeof params.payload === "object" && !Array.isArray(params.payload)
            ? (params.payload as Record<string, unknown>)
            : {}
        const res = await ensureContentAndSend(tabId, frameId, action, payload, revalidate)
        revalidate()
        if (!res) throw { code: "stale", message: "empty response from content script" }
        if (!res.ok) throw res.error || { code: "protocol", message: "content script error" }
        const docToken = typeof res.docToken === "string" && res.docToken.length > 0 ? res.docToken : null
        if (!docToken) throw { code: "stale", message: "missing document identity token from frame" }
        return { result: res.result, docToken }
      }

      case "frame.evalMain": {
        const { tabId, grant } = requireGrant(params.tabId, isCurrent)
        const revalidate = () => assertGrantStillValid(tabId, grant, isCurrent, "frame.evalMain")
        const frameId = typeof params.frameId === "number" ? params.frameId : 0
        const scripting = ffBrowser().scripting
        if (!scripting || typeof scripting.executeScript !== "function") {
          throw { code: "unsupported", message: "MAIN world execution (browser.scripting unavailable)" }
        }
        const expectedDocToken =
          typeof params.expectedDocToken === "string" && params.expectedDocToken.length > 0 ? params.expectedDocToken : null
        if (!expectedDocToken) {
          throw { code: "stale", message: "missing verified expectedDocToken for MAIN world eval" }
        }
        const ping = await ensureContentAndSend(tabId, frameId, "ping", {}, revalidate)
        const docToken = typeof ping?.docToken === "string" && ping.docToken.length > 0 ? ping.docToken : null
        if (!docToken || docToken !== expectedDocToken) {
          throw { code: "stale", message: "document changed before MAIN world eval" }
        }
        // Bind MAIN-world execution to the exact documentId when Firefox's webNavigation.getFrame provides it.
        let target: { tabId: number; frameIds?: number[]; documentIds?: string[] } = { tabId, frameIds: [frameId] }
        if (typeof ffBrowser().webNavigation?.getFrame === "function") {
          try {
            const frameInfo = await ffBrowser().webNavigation.getFrame!({ tabId, frameId })
            if (frameInfo && typeof frameInfo.documentId === "string" && frameInfo.documentId.length > 0) {
              target = { tabId, documentIds: [frameInfo.documentId] }
            }
          } catch {}
        }
        revalidate()
        const rawArgs = Array.isArray(params.args) ? params.args : []
        const results = await scripting.executeScript({
          target,
          world: "MAIN",
          func: async (isCall: boolean, code: string, taggedArgs: unknown[], awaitPromise: boolean) => {
            try {
              let val: unknown
              if (isCall) {
                const decoded = taggedArgs.map((entry) => {
                  if (entry && typeof entry === "object" && (entry as { kind?: unknown }).kind === "undefined") {
                    return undefined
                  }
                  if (entry && typeof entry === "object" && (entry as { kind?: unknown }).kind === "json") {
                    return (entry as { value?: unknown }).value
                  }
                  return entry
                })
                const fn = (0, eval)("(" + code + ")") as (...fnArgs: unknown[]) => unknown
                val = fn.apply(globalThis, decoded)
              } else {
                val = (0, eval)(code)
              }
              if (awaitPromise && val && typeof (val as PromiseLike<unknown>).then === "function") {
                val = await (val as PromiseLike<unknown>)
              }
              if (val === undefined) return { ok: true, value: null }
              const s = JSON.stringify(val)
              return { ok: true, value: s === undefined ? null : JSON.parse(s) }
            } catch (err) {
              const isObj = err !== null && typeof err === "object"
              const rec = isObj ? (err as Record<string, unknown>) : undefined
              return {
                ok: false,
                error: {
                  code: "js_error",
                  name: rec && typeof rec.name === "string" ? rec.name : null,
                  message: rec && typeof rec.message === "string" ? rec.message : String(err),
                  stack: rec && typeof rec.stack === "string" ? rec.stack : null,
                  isSyntax: err instanceof SyntaxError,
                },
              }
            }
          },
          args: [Boolean(params.isCall), String(params.code || ""), rawArgs, Boolean(params.awaitPromise)],
        })
        revalidate()
        const first = Array.isArray(results) && results[0] ? (results[0].result as Record<string, unknown> | undefined) : null
        if (!first) throw { code: "stale", message: "MAIN world script returned no result" }
        if (!first.ok) throw first.error || { code: "js_error", message: "MAIN world error" }
        // Fail closed on post-execution identity verification: if ping fails or token is missing/changed, refuse result.
        const postPing = await ensureContentAndSend(tabId, frameId, "ping", {}, revalidate).catch(() => null)
        revalidate()
        const afterToken = typeof postPing?.docToken === "string" && postPing.docToken.length > 0 ? postPing.docToken : null
        if (!afterToken || afterToken !== expectedDocToken) {
          throw { code: "stale", message: "document identity could not be verified after MAIN world eval" }
        }
        return { result: { kind: "json", value: first.value }, docToken: afterToken }
      }

      default:
        throw { code: "unsupported", message: "unknown method: " + method }
    }
  }

  return { handleRpc, captureTabScreenshot }
}

async function listAuthorizedTabs(net: NetworkManager) {
  const tabs: Array<{ id: number; title: string; url: string; active: boolean; source: string }> = []
  for (const [tabId, grant] of net.authorizedTabs.entries()) {
    try {
      const t = await ffBrowser().tabs.get(tabId)
      if (typeof t.id === "number") {
        tabs.push({
          id: t.id,
          title: t.title || "(untitled)",
          url: t.url || "",
          active: Boolean(t.active),
          source: grant.source,
        })
      }
    } catch {
      net.revokeTab(tabId, false)
    }
  }
  return tabs
}

async function getActiveTabSummary(net: NetworkManager) {
  try {
    const activeTabs = await ffBrowser().tabs.query({ active: true, currentWindow: true })
    const tab = activeTabs[0]
    if (!tab || typeof tab.id !== "number") return null
    const grant = net.getTabGrant(tab.id)
    const url = tab.url || ""
    return {
      id: tab.id,
      title: tab.title || "(untitled)",
      url,
      authorized: Boolean(grant),
      source: grant?.source ?? null,
      shareable: isShareableTabUrl(url),
    }
  } catch {
    return null
  }
}

const PENDING_PAIR_TTL_MS = 120_000

/** Applies an explicit, idempotent grant/revoke authorization decision for a specific tab ID. */
export async function setTabAuthorization(
  deps: {
    readonly net: Pick<NetworkManager, "isAuthorized" | "grantTab" | "revokeTab">
    readonly isConnected: () => boolean
    readonly emit: (event: string, params: Record<string, unknown>) => void
    readonly getTab: (tabId: number) => Promise<{ id?: number; windowId?: number; url?: string }>
  },
  request: { readonly tabId: unknown; readonly authorized: unknown },
): Promise<{ ok: boolean; tabId?: number; authorized?: boolean; error?: string }> {
  if (typeof request.tabId !== "number" || !Number.isInteger(request.tabId) || request.tabId < 0) {
    return { ok: false, error: "Invalid tab ID" }
  }
  if (typeof request.authorized !== "boolean") {
    return { ok: false, error: "Explicit desired authorization is required" }
  }
  const tabId = request.tabId

  // Revoke is always idempotent: if an agent already released the tab, NEVER re-grant it.
  if (!request.authorized) {
    if (deps.net.isAuthorized(tabId)) {
      deps.net.revokeTab(tabId, true)
    }
    return { ok: true, tabId, authorized: false }
  }

  if (!deps.isConnected()) return { ok: false, error: "Relay is not connected" }
  try {
    const tab = await deps.getTab(tabId)
    if (!deps.isConnected()) return { ok: false, error: "Relay disconnected" }
    if (!tab || tab.id !== tabId) return { ok: false, error: "Tab is no longer open" }
    if (deps.net.isAuthorized(tabId)) return { ok: true, tabId, authorized: true }
    if (!isShareableTabUrl(tab.url)) {
      return { ok: false, error: "Browser internal pages cannot be shared with agents" }
    }
    deps.net.grantTab(tabId, "lent")
    deps.emit("tab.created", {
      tabId,
      openerTabId: null,
      windowId: tab.windowId ?? null,
      url: tab.url || "about:blank",
      lent: true,
    })
    return { ok: true, tabId, authorized: true }
  } catch (err) {
    return { ok: false, error: errorMessage(err) }
  }
}

// Bootstrap only when running in a real WebExtension background environment (not during direct unit imports).
if (hasFfBrowser() && ffBrowser().tabs) {
  let relayRef: ReturnType<typeof createFirefoxRelayClient> | undefined
  let pendingPair: (PendingPairLaunch & { readonly expiresAt: number }) | null = null
  let consoleRef: ConsoleCapture | undefined
  const net = createNetworkManager(
    () => relayRef?.updateBadge(),
    (tabId) => consoleRef?.disable(tabId),
  )
  const consoleCapture = createConsoleCapture({
    isAuthorized: (tabId) => net.isAuthorized(tabId),
    setHooks: (tabId, enabled, frameId) =>
      setConsoleHooks(CONTENT_SCRIPTS, () => consoleCapture.isActive(tabId), tabId, enabled, frameId),
    emit: () => relay.emit,
  })
  consoleRef = consoleCapture
  void ffBrowser()
    .storage.local.get(LABS_CONSOLE_KEY)
    .then((stored) => consoleCapture.setLab(stored[LABS_CONSOLE_KEY] === true))
    .catch(() => {})
  ffBrowser().webNavigation.onCommitted.addListener((d) => {
    if (consoleCapture.isActive(d.tabId)) void consoleCapture.frameCommitted(d.tabId, d.frameId)
  })
  ffBrowser().webNavigation.onDOMContentLoaded.addListener((d) => {
    if (consoleCapture.isActive(d.tabId)) void consoleCapture.frameCommitted(d.tabId, d.frameId)
  })
  ffBrowser().storage.onChanged.addListener((changes, area) => {
    if (area === "local" && LABS_CONSOLE_KEY in changes) consoleCapture.setLab(changes[LABS_CONSOLE_KEY]?.newValue === true)
  })
  const relay = createFirefoxRelayClient({
    getAuthorizedTabCount: () => net.authorizedTabs.size,
    isActiveTabAuthorized: async () => {
      const activeTabs = await ffBrowser().tabs.query({ active: true, currentWindow: true })
      const tab = activeTabs[0]
      return typeof tab?.id === "number" && net.isAuthorized(tab.id)
    },
    onConnectionReset: () => {
      net.clearAll()
      consoleCapture.clearAll()
    },
  })
  relayRef = relay
  const controller = createBackgroundController(net, () => relay.updateBadge(), consoleCapture)
  const autoPair = createAutoPairInterceptor({
    hasPersistedCredentials: () =>
      hasPersistedCredentials(ffBrowser().storage.local, FIREFOX_STORAGE_KEYS, relay.getStatus()),
    redirectTab: (tabId, url) => ffBrowser().tabs.update(tabId, { url, loadReplace: true }),
    closeTabOnScrubFailure: (tabId) => ffBrowser().tabs.remove(tabId),
    getOptionsUrl: (mode) => ffBrowser().runtime.getURL(`options.html?pair=${mode}`),
    onPendingLaunch: (launch) => {
      pendingPair = { ...launch, expiresAt: Date.now() + PENDING_PAIR_TTL_MS }
    },
  })

  const activePendingPair = (): PendingPairLaunch | null => {
    if (!pendingPair) return null
    if (relay.isConnected() || Date.now() > pendingPair.expiresAt) {
      pendingPair = null
      return null
    }
    return { address: pendingPair.address, scrubbedSecret: pendingPair.scrubbedSecret }
  }

  const extOrigin = typeof ffBrowser().runtime.getURL === "function" ? ffBrowser().runtime.getURL("") : ""

  ffBrowser().runtime.onMessage.addListener((msg, sender) => {
    // Entries captured by this extension's own content scripts in a tab that is capturing its console.
    if (msg && typeof msg === "object" && (msg as { bfxConsole?: unknown }).bfxConsole === "entry") {
      const tabId = sender?.tab?.id
      if (!sender || sender.id !== ffBrowser().runtime.id || typeof tabId !== "number") return
      return Promise.resolve({ ok: consoleCapture.report(tabId, sender.frameId ?? 0, (msg as { entry?: unknown }).entry) })
    }
    // Only accept UI messages from this extension's own moz-extension:// UI pages (popup.html / options.html),
    // never from content scripts injected into web pages.
    if (
      !sender ||
      sender.id !== ffBrowser().runtime.id ||
      !extOrigin ||
      typeof sender.url !== "string" ||
      !sender.url.startsWith(extOrigin)
    ) {
      return
    }
    if (!msg || typeof msg !== "object" || typeof (msg as { bfxUi?: unknown }).bfxUi !== "string") return
    const payload = msg as Record<string, unknown>
    switch (payload.bfxUi) {
      case "getStatus":
        return Promise.all([listAuthorizedTabs(net), getActiveTabSummary(net)]).then(([tabs, activeTab]) => ({
          ...relay.getStatus(),
          version: ffBrowser().runtime.getManifest().version,
          tabs,
          activeTab,
          pendingPair: activePendingPair(),
        }))
      case "connect":
        return relay.connectTo(payload.address, payload.code).then((res) => {
          if (res?.ok) pendingPair = null
          return res
        })
      case "reconnect":
        relay.reconnect()
        return Promise.resolve({ ok: true })
      case "unpair":
        pendingPair = null
        return relay.unpair()
      case "lendCurrentTab":
        return ffBrowser().tabs
          .query({ active: true, currentWindow: true })
          .then((activeTabs) =>
            setTabAuthorization(
              { net, isConnected: () => relay.isConnected(), emit: relay.emit, getTab: (id) => ffBrowser().tabs.get(id) },
              { tabId: activeTabs[0]?.id, authorized: true },
            ),
          )
          .catch((err) => ({ ok: false, error: errorMessage(err) }))
      case "setTabAuthorization":
        return setTabAuthorization(
          { net, isConnected: () => relay.isConnected(), emit: relay.emit, getTab: (id) => ffBrowser().tabs.get(id) },
          { tabId: payload.tabId, authorized: payload.authorized },
        )
      case "revokeTab":
        if (typeof payload.tabId !== "number") return Promise.resolve({ ok: false })
        net.revokeTab(payload.tabId, true)
        return Promise.resolve({ ok: true })
      case "focusTab":
        if (typeof payload.tabId !== "number" || !net.isAuthorized(payload.tabId)) return Promise.resolve({ ok: false })
        return ffBrowser().tabs
          .update(payload.tabId, { active: true })
          .then((tab) =>
            tab && typeof tab.windowId === "number" ? ffBrowser().windows.update(tab.windowId, { focused: true }) : undefined,
          )
          .then(() => ({ ok: true }))
          .catch(() => ({ ok: false }))
      default:
        return undefined
    }
  })

  ffBrowser().tabs.onActivated?.addListener(() => relay.updateBadge())
  ffBrowser().windows.onFocusChanged?.addListener(() => relay.updateBadge())
  autoPair.attach()
  net.attachListeners(relay.emit)
  relay.start(controller.handleRpc)
}