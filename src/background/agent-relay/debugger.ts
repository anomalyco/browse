import { isJsonObject, type JsonObject } from "../../agent-relay/protocol"
import { DebuggerHub } from "../debugger-hub"
import { PageScripts } from "../page-scripts"
import type { RelayContext } from "./context"
import { DETACHED_COMMAND, FOREIGN_FRAME, INTERRUPTED_COMMAND, NAVIGATE_DETACHED, number, sleep, string, text, withTimeout } from "./wire"

/** How long eviction waits on the page: a wedged frame must not hold up recovery. */
const EVICT_TIMEOUT = 1_500
/** A failed reattach the relay should hear about instead of a bare detach: a foreign frame, or a page Chrome keeps it out of. */
const ATTACH_REFUSED = /Cannot access a chrome-extension:\/\/ URL|Cannot attach to this target/i
/** Chrome refused attach specifically because another extension's frame (password manager, passkey prompt) is open. */
const PROTECTED_UI_ERROR = /chrome-extension:\/\//i
/**
 * Commands that change nothing in the page, so running one twice is harmless: a detach loses a command's answer, not
 * proof that Chrome didn't run it, and only these are sent again after one. A script, input, or navigation may already
 * have submitted a form or clicked something.
 */
const REPLAYABLE = /^\w+\.(enable|disable|get[A-Z]\w*|describeNode|captureScreenshot|createIsolatedWorld|setLifecycleEventsEnabled|setAutoAttach)$/

/** A chrome.debugger command waiting on Chrome, which drops its callback when the debugger detaches. */
type Inflight = { sessionId?: string; reject: (error: Error) => void }
type Recovery = { ok: boolean; error?: unknown }
const canceled = (): Recovery => ({ ok: false, error: new Error("Canceled by user.") })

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
    Partial<Pick<RelayContext, "badgesChanged">>,
) {
  const isWaiting = (tabId: number) => deps.pageStatuses.get(tabId)?.state === "waiting"
  const inflight = new Map<number, Set<Inflight>>()
  const recovering = new Map<number, Promise<Recovery>>()
  /** Per-tab attachment lifetime; aborted on user cancel so in-flight recoveries never reattach after a disconnect. */
  const sessions = new Map<number, AbortController>()
  const isCanceled = (tabId: number) => sessions.get(tabId)?.signal.aborted === true
  const session = (tabId: number) => {
    let controller = sessions.get(tabId)
    if (!controller) {
      controller = new AbortController()
      sessions.set(tabId, controller)
    }
    return controller
  }
  const onAttached = (tabId: number) => {
    if (isCanceled(tabId)) sessions.delete(tabId)
    return session(tabId).signal
  }
  const forgetTab = (tabId: number) => {
    sessions.get(tabId)?.abort()
    sessions.delete(tabId)
    recovering.delete(tabId)
  }

  /** Attaches again to a tab whose debugger dropped, keeping why it failed. */
  const attachAgain = (tabId: number, signal = session(tabId).signal): Promise<Recovery> => {
    if (signal.aborted) return Promise.resolve(canceled())
    return DebuggerHub.attach(tabId).then(
      async () => {
        if (signal.aborted) {
          if (isCanceled(tabId)) await DebuggerHub.detach(tabId)
          return canceled()
        }
        // Focus emulation is the relay's to set (it knows which tab the user is looking at); forcing it on here would
        // leave a background tab reporting document.hidden and document.hasFocus() as if it were the active one.
        if (!deps.relayTabs.has(tabId)) {
          deps.relayTabs.add(tabId)
          deps.notify()
          deps.badgesChanged?.()
        }
        return { ok: true }
      },
      (error: unknown) => {
        deps.log.add("reattach.error", { tabId, error: text(error) })
        return { ok: false, error }
      },
    )
  }
  /** Re-attaches the relay to a tab whose debugger dropped; true when it is attached again. */
  const reattach = (tabId: number) => attachAgain(tabId).then((recovery) => recovery.ok)

  /**
   * Removes foreign extension frames from `tabId`. Never called autonomously on detach or sendCommand failure:
   * only runs when the relay explicitly authorizes eviction via `debugger.attach { tabId, evict: true }`.
   */
  const evictForeignFrames = async (tabId: number) => {
    const signal = session(tabId).signal
    // A tab the page-status script isn't in yet gets it injected first.
    const result: unknown = await withTimeout(
      PageScripts.send(tabId, { action: "evict-extension-frames" }, () => !signal.aborted).catch(() => undefined),
      EVICT_TIMEOUT,
    )
    const removed = isJsonObject(result) && typeof result.removed === "number" ? result.removed : 0
    if (removed) deps.log.add("evict", { tabId, removed })
  }

  /** The tab outlived the detach: attach again and say where it ended up, instead of reporting it closed. */
  const navigateDetached = async (tabId: number, error: unknown, signal: AbortSignal): Promise<never> => {
    if (!(await chrome.tabs.get(tabId).catch(() => undefined)) || signal.aborted) throw error
    const recovery = await recoverTab(tabId, signal)
    if (signal.aborted) throw error
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (!tab || signal.aborted) throw error
    const url = tab.pendingUrl ?? tab.url ?? ""
    deps.log.add("cdp.navigateDetached", { tabId, reattached: recovery.ok, status: tab.status ?? "" })
    if (!recovery.ok && PROTECTED_UI_ERROR.test(text(recovery.error))) {
      throw new Error(`${NAVIGATE_DETACHED}${url}\n${text(recovery.error)}`)
    }
    throw new Error(`${NAVIGATE_DETACHED}${url}`)
  }

  /**
   * Attempts one plain, non-evicting reattach for a tab whose debugger detached. A detach mid-command reaches both
   * the command that failed and the onDetach handler, so concurrent recoveries of a tab share one run.
   */
  const recoverTab = (tabId: number, signal: AbortSignal): Promise<Recovery> => {
    const running = recovering.get(tabId)
    if (running) return running
    const work = attachAgain(tabId, signal).finally(() => {
      if (recovering.get(tabId) === work) recovering.delete(tabId)
    })
    recovering.set(tabId, work)
    return work
  }

  /**
   * Chrome drops the callbacks of commands in flight when the debugger detaches; fail them now instead of leaving the
   * relay to wait out its timeout. A child session's detach fails only that session's commands.
   */
  const onDetached = (tabId: number, sessionId?: string, reason?: string) => {
    if (sessionId === undefined && reason !== undefined && reason !== "target_closed") {
      session(tabId).abort(new Error("Canceled by user."))
      recovering.delete(tabId)
    }
    for (const entry of inflight.get(tabId) ?? []) {
      if (sessionId === undefined || entry.sessionId === sessionId) entry.reject(new Error("Detached while handling command."))
    }
  }

  const sendCommand = async (params: JsonObject | undefined): Promise<JsonObject> => {
    const tabId = number(params, "tabId")
    const method = string(params, "method")
    const sessionId = typeof params?.sessionId === "string" ? params.sessionId : undefined
    const cdpParams = isJsonObject(params?.params) ? params.params : undefined
    const navigateUrl = method === "Page.navigate" && typeof cdpParams?.url === "string" ? aboutBlankNavigation(cdpParams.url) : undefined
    const sendParams = navigateUrl !== undefined && navigateUrl !== cdpParams?.url ? { ...cdpParams, url: navigateUrl } : cdpParams
    const debuggee = sessionId ? { tabId, sessionId } : { tabId }
    const signal = session(tabId).signal
    signal.throwIfAborted()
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
            reject(error)
          },
        )
      })
    try {
      return await call()
    } catch (error) {
      if (signal.aborted) throw error
      if (sessionId === undefined && navigateUrl !== undefined && DETACHED_COMMAND.test(text(error)))
        return navigateDetached(tabId, error, signal)
      if (FOREIGN_FRAME.test(text(error))) {
        // Navigating an existing tab away from a page blocked by a foreign frame still works via chrome.tabs.update
        // (after the relay already checked the tab's domain allowlist), without touching the page DOM.
        if (!isWaiting(tabId) && sessionId === undefined && method === "Page.navigate" && navigateUrl !== undefined) {
          deps.log.add("cdp.navigateFallback", { tabId })
          await chrome.tabs.update(tabId, { url: navigateUrl })
          return { frameId: String(tabId) }
        }
        throw error
      }
      // Recover transient top-session detaches without ever evicting foreign extension UI.
      const detached = sessionId === undefined && DETACHED_COMMAND.test(text(error))
      if (!detached || isWaiting(tabId)) throw error
      // A closed tab detaches the same way, and stays reported as such.
      if (!(await chrome.tabs.get(tabId).catch(() => undefined)) || signal.aborted) throw error
      // Chrome's detach event can trail the failed command; one the user asked for is left alone.
      await sleep(45)
      if (signal.aborted) throw error
      const replay = REPLAYABLE.test(method)
      deps.log.add("cdp.recover", { tabId, cdp: method, attempt: 0, error: text(error), replay })
      const recovery = await recoverTab(tabId, signal)
      if (signal.aborted) throw error
      if (!recovery.ok) {
        // Keep the original mid-flight detach text alongside the attach refusal so the relay knows the command may
        // already have executed and must not replay non-idempotent input.
        throw ATTACH_REFUSED.test(text(recovery.error)) ? new Error(`${text(error)} (${text(recovery.error)})`) : error
      }
      if (!replay) throw new Error(`${method} ${INTERRUPTED_COMMAND}`)
      return await call()
    }
  }

  /**
   * Chrome reports a foreign extension frame taking over as target_closed, the same as a closed tab. Preserve foreign
   * extension UI by default (never evict autonomously): while waiting on the user, stay detached; otherwise try one
   * plain non-evicting attach, and if Chrome refuses it (`ATTACH_REFUSED`), keep the tab in `relayTabs` and tell the
   * relay it is blocked so passkey prompts stay alive until the user finishes or the relay authorizes eviction.
   */
  const recover = async (tabId: number, reason: string) => {
    const signal = session(tabId).signal
    if (signal.aborted) return
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (signal.aborted) return
    if (!tab) {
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
    const recovery = await recoverTab(tabId, signal)
    if (signal.aborted) return
    if (recovery.ok) {
      deps.log.add("debugger.recovered", { tabId, ok: true })
      // A new attachment starts with no domains enabled: the relay sets the tab up again when it's told so.
      deps.send({ method: "debugger.detached", params: { tabId, reason, reattached: true } })
      return
    }
    const message = text(recovery.error)
    if (ATTACH_REFUSED.test(message)) {
      const protectedUi = PROTECTED_UI_ERROR.test(message)
      deps.log.add("debugger.blocked", { tabId, reason, protectedUi })
      deps.send({
        method: "debugger.detached",
        params: { tabId, reason, blocked: true, ...(protectedUi ? { protectedUi: true } : {}) },
      })
      return
    }
    deps.forget(tabId)
    deps.log.add("debugger.recovered", { tabId, ok: false })
    deps.send({ method: "debugger.detached", params: { tabId, reason } })
  }

  return { sendCommand, reattach, evictForeignFrames, recover, onDetached, onAttached, isCanceled, forgetTab }
}
