import { isJsonObject, type JsonObject } from "../../agent-relay/protocol"
import { DebuggerHub } from "../debugger-hub"
import type { RelayContext } from "./context"
import { DETACHED_COMMAND, FOREIGN_FRAME, NAVIGATE_DETACHED, number, sleep, string, text } from "./wire"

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
  /** Re-attaches the relay to a tab whose debugger dropped; true when it is attached again. */
  const reattach = (tabId: number) =>
    DebuggerHub.attach(tabId).then(
      () => {
        // Focus emulation is the relay's to set (it knows which tab the user is looking at); forcing it on here would
        // leave a background tab reporting document.hidden and document.hasFocus() as if it were the active one.
        if (!deps.relayTabs.has(tabId)) {
          deps.relayTabs.add(tabId)
          deps.notify()
        }
        return true
      },
      (error: unknown) => {
        deps.log.add("reattach.error", { tabId, error: text(error) })
        return false
      },
    )

  const evictForeignFrames = async (tabId: number) => {
    const result: unknown = await chrome.tabs
      .sendMessage(tabId, { action: "evict-extension-frames" })
      .catch(() => undefined)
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

  const sendCommand = async (params: JsonObject | undefined): Promise<JsonObject> => {
    const tabId = number(params, "tabId")
    const method = string(params, "method")
    const sessionId = typeof params?.sessionId === "string" ? params.sessionId : undefined
    const cdpParams = isJsonObject(params?.params) ? params.params : undefined
    const navigateUrl = method === "Page.navigate" && typeof cdpParams?.url === "string" ? aboutBlankNavigation(cdpParams.url) : undefined
    const sendParams = navigateUrl !== undefined && navigateUrl !== cdpParams?.url ? { ...cdpParams, url: navigateUrl } : cdpParams
    const debuggee = sessionId ? { tabId, sessionId } : { tabId }
    const startEpoch = DebuggerHub.epoch(tabId)
    const call = async () => {
      const result = await chrome.debugger.sendCommand(debuggee, method, sendParams)
      return isJsonObject(result) ? result : {}
    }
    try {
      return await call()
    } catch (error) {
      if (sessionId === undefined && navigateUrl !== undefined && DETACHED_COMMAND.test(text(error))) return navigateDetached(tabId, error)
      // Never evict another extension's UI (e.g. 1Password passkey prompt) while waiting on the user,
      // and never reattach a tab that was intentionally detached while this command was in flight.
      if (!FOREIGN_FRAME.test(text(error)) || isWaiting(tabId) || DebuggerHub.epoch(tabId) !== startEpoch) throw error
      for (let attempt = 0; attempt < 2; attempt++) {
        if (DebuggerHub.epoch(tabId) !== startEpoch) throw error
        deps.log.add("cdp.recover", { tabId, cdp: method, attempt, error: text(error) })
        await evictForeignFrames(tabId)
        await sleep(45)
        if (DebuggerHub.epoch(tabId) !== startEpoch) throw error
        if (sessionId === undefined) await reattach(tabId)
        try {
          return await call()
        } catch (retryError) {
          if (!FOREIGN_FRAME.test(text(retryError))) throw retryError
        }
      }
      // The page keeps a frame the debugger cannot get past; navigating without it still works.
      if (sessionId === undefined && method === "Page.navigate" && navigateUrl !== undefined) {
        deps.log.add("cdp.navigateFallback", { tabId })
        await chrome.tabs.update(tabId, { url: navigateUrl })
        return { frameId: String(tabId) }
      }
      throw error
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
    let kept = false
    if (tab) {
      await evictForeignFrames(tabId)
      await sleep(45)
      kept = await reattach(tabId)
    }
    if (!kept) deps.forget(tabId)
    deps.log.add("debugger.recovered", { tabId, ok: kept })
    // A new attachment starts with no domains enabled: the relay sets the tab up again when it's told so.
    deps.send({ method: "debugger.detached", params: { tabId, reason, ...(kept ? { reattached: true } : {}) } })
  }

  return { sendCommand, reattach, evictForeignFrames, recover }
}
