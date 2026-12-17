// Service worker: keeps the link to the local browse relay (agent-relay.ts), which drives tabs for agents. The
// toolbar button lets agents use the current tab, or stops them (before setup, it opens the onboarding page). The
// onboarding page (onboarding.html) walks through setup; the settings page (settings.html, the options page) shows the
// connection.
import { AGENT_DIAGNOSTICS, STATUS_PORT, type FromStatusPage, type ToStatusPage } from "../shared/protocol"
import { ACTIVE_ICON, DEFAULT_ICON, ON_COLOR, tabCount, toolbarTitle } from "../shared/toolbar"
import { createAgentRelay } from "./agent-relay"
import { ATTACHED_TITLE } from "./agent-relay/wire"
import { serialQueue } from "./serial"
import { TabCleanup } from "./tab-cleanup"

const BADGE_COLORS: Record<string, string> = { default: "#3b3b3b", ON: ON_COLOR, RUN: "#b45309", WAIT: "#2563eb" }
const badgeQueue = serialQueue()
let refreshQueued = false
const pages = new Set<chrome.runtime.Port>()
const agents = createAgentRelay({
  changed: (state) => broadcast({ type: "agents", state }),
  badgesChanged: () => void updateBadges(),
})

// Action menus survive worker restarts. Recreate them before the first badge refresh updates the count.
let menuCount = 0
if (chrome.contextMenus) {
  void badgeQueue(async () => {
    await chrome.contextMenus.removeAll()
    chrome.contextMenus.create({ id: "disconnect-all", contexts: ["action"], title: "Disconnect tabs", enabled: false })
    chrome.contextMenus.create({ id: "open-settings", contexts: ["action"], title: "Open settings" })
  })
  chrome.contextMenus.onClicked.addListener(({ menuItemId }) => {
    if (menuItemId === "open-settings") void chrome.runtime.openOptionsPage()
    if (menuItemId === "disconnect-all") void agents.disconnectAll().catch(() => chrome.runtime.openOptionsPage())
  })
}

chrome.action.onClicked.addListener((tab) => {
  // Before setup (or while the relay refuses this browser, or speaks another version) a click can't reach an agent:
  // show the onboarding page, which says what to do, instead of queueing it silently.
  const { status } = agents.state()
  if (status === "unpaired" || status === "untrusted" || status === "incompatible") return void openOnboarding()
  if (tab.id !== undefined) agents.attachTab(tab.id)
})

declare const __OPENCODE_BROWSER_TEST_HOOKS__: boolean
// Test builds only (OPENCODE_BROWSER_TEST_HOOKS=1 when building): the stress harness clicks the toolbar button through
// this worker's DevTools target, as CDP can't click browser UI. Pages can't reach the worker's globals, and other
// builds compile this out.
if (__OPENCODE_BROWSER_TEST_HOOKS__)
  Object.assign(globalThis, { __opencodeBrowserTest: { toolbarClick: (tabId: number) => agents.attachTab(tabId) } })

chrome.runtime.onConnect.addListener((port) => {
  // Only this extension's own pages may drive the relay: a content script in a page shares our extension id, but its
  // sender URL is the page's, not chrome-extension://<id>/.
  const sender = port.sender
  const origin = `chrome-extension://${chrome.runtime.id}`
  const page = sender?.id === chrome.runtime.id &&
    sender.url?.startsWith(`${origin}/`) === true &&
    (sender.origin === undefined || sender.origin === origin || sender.origin === `${origin}/`)
  if (port.name !== STATUS_PORT || !page) return
  pages.add(port)
  port.onDisconnect.addListener(() => pages.delete(port))
  port.onMessage.addListener((message: FromStatusPage) => {
    if (typeof message !== "object" || message === null) return
    if (message.type === "agents.reconnect") agents.reconnect()
    if (message.type === "tabs.cleanup") void TabCleanup.cleanup({ minutes: 0 })
    if (message.type === "tabs.disconnectAll")
      void agents.disconnectAll().then(
        (count) => post(port, { type: "tabs.disconnectAll.result", ok: true, count }),
        () => post(port, { type: "tabs.disconnectAll.result", ok: false, count: 0 }),
      )
    if (message.type === "autoUpdate.set") agents.setAutoUpdate(message.mode)
    if (message.type === "pairing.link")
      void agents.pairLink(message.code, message.port).then((ok) => post(port, { type: "pairing.link.result", ok }))
    if (message.type === "relay.connect")
      void agents.connectTo(message.address, message.code).then((result) => post(port, { type: "relay.result", ...result }))
  })
  post(port, { type: "agents", state: agents.state() })
})

// Content scripts (page status, handoffs) talk to the relay link; extension pages ask it for diagnostics.
chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  const relay = agents.runtimeMessage(message, sender, sendResponse)
  if (relay !== undefined) return relay
  const page = sender.id === chrome.runtime.id && sender.url?.startsWith(`chrome-extension://${chrome.runtime.id}/`)
  if (!page || typeof message !== "object" || message?.action !== AGENT_DIAGNOSTICS) return false
  void agents.diagnostics().then(
    (text) => sendResponse({ text }),
    (error: unknown) => sendResponse({ text: `Diagnostics failed: ${String(error)}` }),
  )
  return true
})

chrome.runtime.onInstalled.addListener((details) => {
  if (details.reason === "install") void chrome.tabs.create({ url: chrome.runtime.getURL("onboarding.html?first-run") })
})

/** Focuses an open onboarding tab, or opens one. */
async function openOnboarding() {
  const page = chrome.runtime.getURL("onboarding.html")
  const open = (await chrome.tabs.query({}).catch(() => [])).find((tab) => tab.url?.startsWith(page))
  if (open?.id === undefined) return void chrome.tabs.create({ url: page })
  await chrome.tabs.update(open.id, { active: true })
  if (open.windowId !== undefined) await chrome.windows.update(open.windowId, { focused: true })
}

// Newly opened tabs inherit the global icon/tooltip and get explicit per-tab sync immediately.
chrome.tabs.onCreated.addListener((tab) => {
  void updateBadges([tab])
})

// Tab-specific badges and icons reset when a tab navigates; the relay's state for it doesn't.
chrome.tabs.onUpdated.addListener((_tabId, change, tab) => {
  if (change.url || change.status === "loading") void updateBadges([tab])
})

void chrome.action.setBadgeBackgroundColor({ color: BADGE_COLORS.default })
void chrome.action.setBadgeTextColor?.({ color: "#ffffff" })

/**
 * The toolbar badge shows the agents' state for attached tabs (ON, RUN, WAIT) with the default icon.
 * Unattached tabs show the subtle green-dot active icon, empty badge text, and active-count tooltip while any tab is
 * attached, and revert to the default icon and tooltip once none remain.
 */
function updateBadges(tabs?: chrome.tabs.Tab[]) {
  // A disconnect burst can request a full refresh per tab. One queued pass reads the latest state for all of them.
  if (!tabs && refreshQueued) return
  if (!tabs) refreshQueued = true
  return badgeQueue(async () => {
    if (!tabs) refreshQueued = false
    const count = agents.activeCount()
    const unattachedIcon = count > 0 ? ACTIVE_ICON : DEFAULT_ICON
    const unattachedTitle = `${toolbarTitle(count)} · Click to let agents use this tab`
    if (menuCount !== count) {
      const title = count ? `Disconnect ${tabCount(count)}` : "Disconnect tabs"
      await chrome.contextMenus?.update("disconnect-all", { title, enabled: count > 0 }).catch(() => undefined)
      menuCount = count
    }
    if (tabs === undefined) {
      await chrome.action.setIcon({ path: unattachedIcon }).catch(() => undefined)
      await chrome.action.setBadgeText({ text: "" }).catch(() => undefined)
      await chrome.action.setBadgeBackgroundColor({ color: BADGE_COLORS.default }).catch(() => undefined)
      await chrome.action.setTitle({ title: unattachedTitle }).catch(() => undefined)
    }
    const targets = tabs ?? (await chrome.tabs.query({}).catch(() => []))
    await Promise.all(
      targets.map(async (tab) => {
        if (tab.id === undefined) return
        const badge = agents.badge(tab.id)
        const attached = badge !== undefined || agents.isAttached(tab.id)
        const text = badge?.text ?? ""
        const color = BADGE_COLORS[text] ?? BADGE_COLORS.default
        const icon = attached ? DEFAULT_ICON : unattachedIcon
        const title = attached ? (badge?.title?.replace(/^browse · /, "OpenCode Browse · ") ?? ATTACHED_TITLE) : unattachedTitle
        await chrome.action.setIcon({ tabId: tab.id, path: icon }).catch(() => undefined)
        await chrome.action.setBadgeText({ tabId: tab.id, text }).catch(() => undefined)
        await chrome.action.setBadgeBackgroundColor({ tabId: tab.id, color }).catch(() => undefined)
        await chrome.action.setTitle({ tabId: tab.id, title }).catch(() => undefined)
      }),
    )
  })
}

function broadcast(message: ToStatusPage) {
  pages.forEach((port) => post(port, message))
}

function post(port: chrome.runtime.Port, message: ToStatusPage) {
  try {
    port.postMessage(message)
  } catch {
    pages.delete(port)
  }
}
