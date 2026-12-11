import { isJsonObject, type JsonObject } from "../../agent-relay/protocol"
import { DebuggerHub } from "../debugger-hub"
import { PageScripts } from "../page-scripts"
import type { RelayContext } from "./context"
import { DETACHED_COMMAND, FOREIGN_FRAME, INTERRUPTED_COMMAND, NAVIGATE_DETACHED, number, sleep, string, text, withTimeout } from "./wire"

/** How long eviction waits on the page: a wedged frame must not hold up recovery. */
const EVICT_TIMEOUT = 1_500
/** A failed reattach the relay should hear about instead of a bare detach: a foreign frame, or a page Chrome keeps it out of. */
const ATTACH_REFUSED = /Cannot access a chrome-extension:\/\/ URL|Cannot attach to this target/i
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
  deps: Pick<RelayContext, "log" | "relayTabs" | "pageStatuses" | "notify" | "forget" | "send">,
) {
  const isWaiting = (tabId: number) => deps.pageStatuses.get(tabId)?.state === "waiting"
  const inflight = new Map<number, Set<Inflight>>()
  const recovering = new Map<number, Promise<Recovery>>()
  /** Why each tab's debugger last detached, so a detach the user asked for (canceled_by_user) isn't undone. */
  const detachReasons = new Map<number, string>()
  /** Attaches again to a tab whose debugger dropped, keeping why it failed. */
  const attachAgain = (tabId: number): Promise<Recovery> =>
    DebuggerHub.attach(tabId).then(
      () => {
        // Focus emulation is the relay's to set (it knows which tab the user is looking at); forcing it on here would
        // leave a background tab reporting document.hidden and document.hasFocus() as if it were the active one.
        detachReasons.delete(tabId)
        if (!deps.relayTabs.has(tabId)) {
          deps.relayTabs.add(tabId)
          deps.notify()
        }
        return { ok: true }
      },
      (error: unknown) => {
        deps.log.add("reattach.error", { tabId, error: text(error) })
        return { ok: false, error }
      },
    )
  /** Re-attaches the relay to a tab whose debugger dropped; true when it is attached again. */
  const reattach = (tabId: number) => attachAgain(tabId).then((recovery) => recovery.ok)

  const evictForeignFrames = async (tabId: number) => {
    // A tab the page-status script isn't in yet gets it injected first.
    const result: unknown = await withTimeout(
      PageScripts.send(tabId, { action: "evict-extension-frames" }).catch(() => undefined),
      EVICT_TIMEOUT,
    )
    const removed = isJsonObject(result) && typeof result.removed === "number" ? result.removed : 0
    if (removed) deps.log.add("evict", { tabId, removed })
  }

  /** The tab outlived the detach: attach again and say where it ended up, instead of reporting it closed. */
  const navigateDetached = async (tabId: number, error: unknown): Promise<never> => {
    if (!(await chrome.tabs.get(tabId).catch(() => undefined))) throw error
    const reattached = await reattach(tabId)
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (!tab) throw error
    deps.log.add("cdp.navigateDetached", { tabId, reattached, status: tab.status ?? "" })
    throw new Error(`${NAVIGATE_DETACHED}${tab.pendingUrl ?? tab.url ?? ""}`)
  }

  /**
   * Recovers a tab whose debugger failed or detached. When `evictFirst` is false (generic detach), tries
   * `attachAgain` first so transient detaches never inject `content.js` or sweep the page DOM; only if Chrome
   * refuses the attach because of a foreign extension frame does it evict and retry. A detach mid-command reaches
   * both the command that failed and the onDetach handler, so concurrent recoveries of a tab share one run.
   */
  const recoverTab = (tabId: number, options?: { evictFirst?: boolean }): Promise<Recovery> => {
    const evictFirst = options?.evictFirst ?? false
    const running = recovering.get(tabId)
    if (running) return running
    const work = (async () => {
      if (evictFirst) {
        await evictForeignFrames(tabId)
        await sleep(45)
        return attachAgain(tabId)
      }
      const first = await attachAgain(tabId)
      if (first.ok || !ATTACH_REFUSED.test(text(first.error))) return first
      await evictForeignFrames(tabId)
      await sleep(45)
      return attachAgain(tabId)
    })().finally(() => recovering.delete(tabId))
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
      if (sessionId === undefined && navigateUrl !== undefined && DETACHED_COMMAND.test(text(error))) return navigateDetached(tabId, error)
      const foreign = FOREIGN_FRAME.test(text(error))
      // Another extension's UI taking focus (an autofill menu on a field being filled) detaches the debugger mid-command.
      const detached = !foreign && sessionId === undefined && DETACHED_COMMAND.test(text(error))
      // Never evict another extension's UI (e.g. 1Password passkey prompt) while waiting on the user.
      if ((!foreign && !detached) || isWaiting(tabId)) throw error
      // A closed tab detaches the same way, and stays reported as such.
      if (detached && !(await chrome.tabs.get(tabId).catch(() => undefined))) throw error
      if (detached) {
        // Chrome's detach event can trail the failed command; one the user asked for is left alone.
        await sleep(45)
        if ((detachReasons.get(tabId) ?? "target_closed") !== "target_closed") throw error
      }
      // Chrome refuses a command on a foreign frame before running it, so that one can always go again.
      const replay = foreign || REPLAYABLE.test(method)
      let refused: unknown
      for (let attempt = 0; attempt < (detached ? 1 : 2); attempt++) {
        deps.log.add("cdp.recover", { tabId, cdp: method, attempt, error: text(error), replay })
        const recovery = await recoverTab(tabId, { evictFirst: foreign })
        if (!recovery.ok && ATTACH_REFUSED.test(text(recovery.error))) refused = recovery.error
        // The tab is attached again (or why it can't be is known); whether the command ran is the caller's to find out.
        if (!replay) throw refused ?? (recovery.ok ? new Error(`${method} ${INTERRUPTED_COMMAND}`) : error)
        try {
          return await call()
        } catch (retryError) {
          if (!FOREIGN_FRAME.test(text(retryError))) throw refused ?? retryError
        }
      }
      // The page keeps a frame the debugger cannot get past; navigating without it still works.
      if (sessionId === undefined && method === "Page.navigate" && navigateUrl !== undefined) {
        deps.log.add("cdp.navigateFallback", { tabId })
        await chrome.tabs.update(tabId, { url: navigateUrl })
        return { frameId: String(tabId) }
      }
      // Why the debugger can't get back in says more than the detach that started it.
      throw refused ?? error
    }
  }

  /**
   * Chrome reports a foreign extension frame taking over as target_closed, the same as a closed tab. While
   * the tab still exists, evict the frame and attach again; the relay then verifies the tab is still usable.
   * While waiting on the user (handoff or demonstrate), leave the foreign UI untouched and stay detached so
   * password managers (e.g. 1Password passkey prompts) can finish; the relay reattaches once the user continues.
   */
  const recover = async (tabId: number, reason: string) => {
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    if (tab && isWaiting(tabId)) {
      deps.log.add("debugger.deferred", { tabId, reason })
      deps.send({ method: "debugger.detached", params: { tabId, reason, waiting: true } })
      return
    }
    const kept = tab ? (await recoverTab(tabId, { evictFirst: false })).ok : false
    if (!kept) deps.forget(tabId)
    deps.log.add("debugger.recovered", { tabId, ok: kept })
    // A new attachment starts with no domains enabled: the relay sets the tab up again when it's told so.
    deps.send({ method: "debugger.detached", params: { tabId, reason, ...(kept ? { reattached: true } : {}) } })
  }

  return { sendCommand, reattach, evictForeignFrames, recover, onDetached }
}
