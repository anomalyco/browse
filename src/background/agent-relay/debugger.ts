import { isJsonObject, type JsonObject } from "../../agent-relay/protocol"
import { DebuggerHub } from "../debugger-hub"
import { PageScripts } from "../page-scripts"
import type { RelayContext } from "./context"
import {
  INTERRUPTED_COMMAND,
  NAVIGATE_DETACHED,
  number,
  sleep,
  string,
  tagChromeDebuggerError,
  tagChromeTabError,
  taggedError,
  text,
  wireErrorOf,
  withTimeout,
} from "./wire"

/** How long eviction waits on the page: a wedged frame must not hold up recovery. */
const EVICT_TIMEOUT = 1_500
/**
 * Commands that change nothing in the page, so running one twice is harmless: a detach loses a command's answer, not
 * proof that Chrome didn't run it, and only these are sent again after one. A script, input, or navigation may already
 * have submitted a form or clicked something.
 */
const REPLAYABLE = /^\w+\.(enable|disable|get[A-Z]\w*|describeNode|captureScreenshot|createIsolatedWorld|setLifecycleEventsEnabled|setAutoAttach)$/

/** A chrome.debugger command waiting on Chrome, which drops its callback when the debugger detaches. */
type Inflight = { sessionId?: string; reject: (error: Error) => void }
type Recovery = { ok: boolean; error?: unknown }

// about:blank with a fragment crashes Chrome and Vivaldi when navigated through CDP; the fragment means nothing on
// about:blank, so send plain about:blank instead. The current page isn't checked, and url spelling varies.
function aboutBlankNavigation(url: string): string {
  try {
    const parsed = new URL(url)
    if (parsed.protocol === "about:" && parsed.pathname.toLowerCase() === "blank" && parsed.search === "" && url.includes("#")) return "about:blank"
  } catch {
    // Not a URL: leave it for Chrome to reject.
  }
  return url
}

export function createRelayDebugger(
  deps: Pick<RelayContext, "log" | "relayTabs" | "pageStatuses" | "notify" | "forget" | "send"> &
    Partial<Pick<RelayContext, "revokedTabs" | "revocationGen">>,
) {
  const isWaiting = (tabId: number) => deps.pageStatuses.get(tabId)?.state === "waiting"
  const isRevoked = (tabId: number) => deps.revokedTabs?.has(tabId) === true
  const revokeGen = (tabId: number) => deps.revocationGen?.get(tabId) ?? 0
  const revokedError = () =>
    taggedError("Cannot attach to this target: the user took this tab back", { code: "unattachable" })
  const inflight = new Map<number, Set<Inflight>>()
  const recovering = new Map<number, Promise<Recovery>>()
  /** Why each tab's debugger last detached, so a detach the user asked for (canceled_by_user) isn't undone. */
  const detachReasons = new Map<number, string>()
  /** Tabs known to be blocked or unattached so top-level Page.navigate goes straight to chrome.tabs.update. */
  const blockedTabs = new Set<number>()
  const navigateFallback = async (tabId: number, url: string): Promise<JsonObject> => {
    deps.log.add("cdp.navigateFallback", { tabId })
    await chrome.tabs.update(tabId, { url }).catch((err: unknown) => {
      throw tagChromeTabError(err)
    })
    blockedTabs.delete(tabId)
    return { frameId: String(tabId) }
  }
  /** Attaches again to a tab whose debugger dropped, keeping why it failed. */
  const attachAgain = async (tabId: number): Promise<Recovery> => {
    if (isRevoked(tabId)) return { ok: false, error: revokedError() }
    const gen = revokeGen(tabId)
    try {
      await DebuggerHub.attach(tabId)
    } catch (error: unknown) {
      deps.log.add("reattach.error", { tabId, error: text(error) })
      return { ok: false, error }
    }
    if (isRevoked(tabId) || revokeGen(tabId) !== gen) {
      if (isRevoked(tabId)) await DebuggerHub.detach(tabId)
      return { ok: false, error: revokedError() }
    }
    // Focus emulation is the relay's to set (it knows which tab the user is looking at); forcing it on here would
    // leave a background tab reporting document.hidden and document.hasFocus() as if it were the active one.
    detachReasons.delete(tabId)
    blockedTabs.delete(tabId)
    if (!deps.relayTabs.has(tabId)) {
      deps.relayTabs.add(tabId)
      deps.notify()
    }
    return { ok: true }
  }
  /** Re-attaches the relay to a tab whose debugger dropped; true when it is attached again. */
  const reattach = (tabId: number) => attachAgain(tabId).then((recovery) => recovery.ok)

  /**
   * Removes foreign extension frames from `tabId`. Never called autonomously on detach or sendCommand failure:
   * only runs when the relay explicitly authorizes eviction via `debugger.attach { tabId, evict: true }`. Returns how
   * many frames it removed.
   */
  const evictForeignFrames = async (tabId: number): Promise<number> => {
    // Every frame of the tab, each with its own wait: a cross-site frame's document is out of the top frame's reach,
    // so a popup another extension put inside it is only removed by the script there. A frame the page-status script
    // isn't in yet gets it injected first.
    const frameIds = await withTimeout(PageScripts.frames(tabId), EVICT_TIMEOUT)
    const counts = await Promise.all(
      (Array.isArray(frameIds) ? frameIds : [0]).map(async (frameId) => {
        const result: unknown = await withTimeout(
          PageScripts.send(tabId, { action: "evict-extension-frames" }, frameId).catch(() => undefined),
          EVICT_TIMEOUT,
        )
        return isJsonObject(result) && typeof result.removed === "number" ? result.removed : 0
      }),
    )
    const removed = counts.reduce((sum, count) => sum + count, 0)
    if (removed) deps.log.add("evict", { tabId, removed })
    return removed
  }

  /** The tab outlived the detach: attach again and say where it ended up, instead of reporting it closed. */
  const navigateDetached = async (tabId: number, error: unknown, gen: number): Promise<never> => {
    if (!(await chrome.tabs.get(tabId).catch(() => undefined))) throw error
    if (isRevoked(tabId) || revokeGen(tabId) !== gen) throw revokedError()
    const recovery = await recoverTab(tabId)
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (!tab) throw error
    const url = tab.pendingUrl ?? tab.url ?? ""
    deps.log.add("cdp.navigateDetached", { tabId, reattached: recovery.ok, status: tab.status ?? "" })
    if (!recovery.ok && wireErrorOf(recovery.error)?.code === "protected_ui") {
      throw taggedError(`${NAVIGATE_DETACHED}${url}\n${text(recovery.error)}`, {
        code: "nav_detached",
        url,
        cause: { code: "protected_ui", interrupted: false },
      })
    }
    throw taggedError(`${NAVIGATE_DETACHED}${url}`, { code: "nav_detached", url })
  }

  /**
   * Attempts one plain, non-evicting reattach for a tab whose debugger detached. A detach mid-command reaches both
   * the command that failed and the onDetach handler, so concurrent recoveries of a tab share one run.
   */
  const recoverTab = (tabId: number): Promise<Recovery> => {
    const running = recovering.get(tabId)
    if (running) return running
    const work = attachAgain(tabId).finally(() => recovering.delete(tabId))
    recovering.set(tabId, work)
    return work
  }

  /**
   * Chrome drops the callbacks of commands in flight when the debugger detaches; fail them now instead of leaving the
   * relay to wait out its timeout. A child session's detach fails only that session's commands.
   */
  const onDetached = (tabId: number, sessionId?: string, reason?: string) => {
    if (sessionId === undefined && reason !== undefined) detachReasons.set(tabId, reason)
    for (const entry of inflight.get(tabId) ?? []) {
      if (sessionId === undefined || entry.sessionId === sessionId)
        entry.reject(taggedError("Detached while handling command.", { code: "detached", interrupted: true }))
    }
  }

  const sendCommand = async (params: JsonObject | undefined): Promise<JsonObject> => {
    const tabId = number(params, "tabId")
    if (isRevoked(tabId)) throw revokedError()
    const gen = revokeGen(tabId)
    const isStale = () => isRevoked(tabId) || revokeGen(tabId) !== gen
    const method = string(params, "method")
    const sessionId = typeof params?.sessionId === "string" ? params.sessionId : undefined
    const cdpParams = isJsonObject(params?.params) ? params.params : undefined
    const navigateUrl = method === "Page.navigate" && typeof cdpParams?.url === "string" ? aboutBlankNavigation(cdpParams.url) : undefined
    const sendParams = navigateUrl !== undefined && navigateUrl !== cdpParams?.url ? { ...cdpParams, url: navigateUrl } : cdpParams
    const debuggee = sessionId ? { tabId, sessionId } : { tabId }
    const call = () =>
      new Promise<JsonObject>((resolve, reject) => {
        const tracked = inflight.get(tabId) ?? new Set<Inflight>()
        inflight.set(tabId, tracked)
        const settle = () => {
          tracked.delete(entry)
          if (!tracked.size && inflight.get(tabId) === tracked) inflight.delete(tabId)
        }
        const entry: Inflight = {
          sessionId,
          reject: (error) => {
            settle()
            reject(error)
          },
        }
        tracked.add(entry)
        chrome.debugger.sendCommand(debuggee, method, sendParams).then(
          (result) => {
            settle()
            resolve(isJsonObject(result) ? result : {})
          },
          (error: unknown) => {
            settle()
            reject(tagChromeDebuggerError(error))
          },
        )
      })
    const topNavigate = sessionId === undefined && cdpParams?.frameId === undefined && navigateUrl !== undefined
    if (topNavigate && !isWaiting(tabId) && blockedTabs.has(tabId)) {
      return navigateFallback(tabId, navigateUrl)
    }
    try {
      const result = await call()
      if (sessionId === undefined) blockedTabs.delete(tabId)
      return result
    } catch (error) {
      if (isStale()) throw revokedError()
      const code = wireErrorOf(error)?.code
      if (topNavigate && code === "detached") return navigateDetached(tabId, error, gen)
      if (code === "protected_ui" || code === "not_attached" || code === "unattachable") {
        // Navigating an existing tab away from a page blocked by a foreign frame still works via chrome.tabs.update
        // (after the relay already checked the tab's domain allowlist), without touching the page DOM.
        if (!isWaiting(tabId) && topNavigate) return navigateFallback(tabId, navigateUrl)
        if (sessionId === undefined) blockedTabs.add(tabId)
        throw error
      }
      // Recover transient top-session detaches without ever evicting foreign extension UI.
      const detached = sessionId === undefined && code === "detached"
      if (!detached || isWaiting(tabId)) throw error
      // A closed tab detaches the same way, and stays reported as such.
      if (!(await chrome.tabs.get(tabId).catch(() => undefined))) throw error
      // Chrome's detach event can trail the failed command; one the user asked for is left alone.
      await sleep(45)
      if (isStale()) throw revokedError()
      if ((detachReasons.get(tabId) ?? "target_closed") !== "target_closed") throw error
      const replay = REPLAYABLE.test(method)
      deps.log.add("cdp.recover", { tabId, cdp: method, attempt: 0, error: text(error), replay })
      const recovery = await recoverTab(tabId)
      if (isStale()) throw revokedError()
      if (!recovery.ok) {
        // Keep the original mid-flight detach text and interrupted flag alongside the attach refusal so the relay
        // knows the command may already have executed and must not replay non-idempotent input.
        const refusal = wireErrorOf(recovery.error)?.code
        if (refusal === "protected_ui" || refusal === "unattachable") {
          blockedTabs.add(tabId)
          throw taggedError(`${text(error)} (${text(recovery.error)})`, { code: refusal, interrupted: true })
        }
        throw error
      }
      if (!replay) throw taggedError(`${method} ${INTERRUPTED_COMMAND}`, { code: "detached", interrupted: true, reattached: true })
      return await call()
    }
  }

  /**
   * Chrome reports a foreign extension frame taking over as target_closed, the same as a closed tab. Preserve foreign
   * extension UI by default (never evict autonomously): while waiting on the user, stay detached; otherwise try one
   * plain non-evicting attach, and if Chrome refuses it (`protected_ui` or `unattachable`), keep the tab in `relayTabs` and tell the
   * relay it is blocked so passkey prompts stay alive until the user finishes or the relay authorizes eviction.
   */
  const recover = async (tabId: number, reason: string) => {
    const gen = revokeGen(tabId)
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (!tab) {
      blockedTabs.delete(tabId)
      deps.forget(tabId)
      deps.log.add("debugger.recovered", { tabId, ok: false })
      deps.send({ method: "debugger.detached", params: { tabId, reason } })
      return
    }
    if (isWaiting(tabId)) {
      deps.log.add("debugger.deferred", { tabId, reason })
      deps.send({ method: "debugger.detached", params: { tabId, reason, waiting: true } })
      return
    }
    if (isRevoked(tabId) || revokeGen(tabId) !== gen) {
      if (isRevoked(tabId)) {
        blockedTabs.delete(tabId)
        deps.forget(tabId)
      }
      return
    }
    const recovery = await recoverTab(tabId)
    if (recovery.ok) {
      deps.log.add("debugger.recovered", { tabId, ok: true })
      // A new attachment starts with no domains enabled: the relay sets the tab up again when it's told so.
      deps.send({ method: "debugger.detached", params: { tabId, reason, reattached: true } })
      return
    }
    if (isRevoked(tabId) || revokeGen(tabId) !== gen) {
      if (isRevoked(tabId)) {
        blockedTabs.delete(tabId)
        deps.forget(tabId)
      }
      return
    }
    const refusal = wireErrorOf(recovery.error)?.code
    if (refusal === "protected_ui" || refusal === "unattachable") {
      blockedTabs.add(tabId)
      const protectedUi = refusal === "protected_ui"
      deps.log.add("debugger.blocked", { tabId, reason, protectedUi })
      deps.send({
        method: "debugger.detached",
        params: { tabId, reason, blocked: true, ...(protectedUi ? { protectedUi: true } : {}) },
      })
      return
    }
    blockedTabs.delete(tabId)
    deps.forget(tabId)
    deps.log.add("debugger.recovered", { tabId, ok: false })
    deps.send({ method: "debugger.detached", params: { tabId, reason } })
  }

  return { sendCommand, reattach, evictForeignFrames, recover, onDetached }
}
