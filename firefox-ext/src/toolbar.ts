import type { RelayConnectionStatus } from "../../src/shared/connection"
import { ACTIVE_ICON, DEFAULT_ICON, ON_COLOR, attachedTitle, toolbarTitle } from "../../src/shared/toolbar"
import { ffBrowser } from "./browser"
import type { NetworkManager } from "./network"

const needsAttention = new Set<RelayConnectionStatus>(["unpaired", "refused", "incompatible", "replaced", "disconnected"])

/** Unshared tabs inherit the global action. Only granted tabs need overrides, so we never query personal tabs. */
export function installBrowserAction(net: NetworkManager, getStatus: () => RelayConnectionStatus) {
  const { browserAction: action, tabs } = ffBrowser()
  if (!action) return () => {}

  void action.setBadgeBackgroundColor({ color: "#d97706" }).catch(() => {})
  void action.setBadgeTextColor?.({ color: "#ffffff" }).catch(() => {})
  const granted = new Set<number>()
  let queued = false
  const updateBrowserAction = () => {
    // Revoking a batch or clearing a connection needs just one pass.
    if (queued) return
    queued = true
    queueMicrotask(() => {
      queued = false
      const count = net.authorizedTabs.size
      void action.setIcon({ path: count ? ACTIVE_ICON : DEFAULT_ICON }).catch(() => {})
      void action.setTitle({ title: toolbarTitle(count) }).catch(() => {})
      void action.setBadgeText({ text: needsAttention.has(getStatus()) ? "!" : "" }).catch(() => {})
      for (const tabId of granted) {
        if (net.isAuthorized(tabId)) continue
        granted.delete(tabId)
        // Firefox clears the tab's icon override for an empty path dictionary.
        void action.setIcon({ tabId, path: {} }).catch(() => {})
        void action.setTitle({ tabId, title: null }).catch(() => {})
        void action.setBadgeBackgroundColor({ tabId, color: null }).catch(() => {})
        void action.setBadgeText({ tabId, text: null }).catch(() => {})
      }
      for (const tabId of net.authorizedTabs.keys()) {
        if (granted.has(tabId)) continue
        granted.add(tabId)
        void action.setIcon({ tabId, path: DEFAULT_ICON }).catch(() => {})
        void action.setTitle({ tabId, title: attachedTitle }).catch(() => {})
        void action.setBadgeBackgroundColor({ tabId, color: ON_COLOR }).catch(() => {})
        void action.setBadgeTextColor?.({ tabId, color: "#ffffff" }).catch(() => {})
        void action.setBadgeText({ tabId, text: "ON" }).catch(() => {})
      }
    })
  }

  tabs.onCreated.addListener(updateBrowserAction)
  tabs.onUpdated?.addListener((tabId, change) => {
    if ((change.url || change.status === "loading") && net.isAuthorized(tabId)) {
      granted.delete(tabId)
      updateBrowserAction()
    }
  })
  updateBrowserAction()
  return updateBrowserAction
}
