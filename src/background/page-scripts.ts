export * as PageScripts from "./page-scripts"

import { DebuggerHub } from "./debugger-hub"

// The page-status script (src/content/page-status.ts) runs only in tabs agents use: it is injected with the first
// page status the relay sends for a tab and again after each navigation of such a tab, never into every page the
// user visits. Injecting twice is harmless; the script keeps its first copy in a document.

const FILE = "content.js"

/**
 * Injects the page-status script into one frame of the tab, the top frame by default; restricted pages (chrome://,
 * the Web Store, other extensions' frames) refuse it.
 */
async function inject(tabId: number, frameId = 0) {
  await chrome.scripting
    .executeScript({ target: { tabId, frameIds: [frameId] }, files: [FILE], injectImmediately: true })
    .catch(() => undefined)
}

/**
 * Messages the page-status script in one frame of the tab (the top frame by default), injecting it first when the
 * document doesn't have it yet. Pages that refuse the script (about:blank, chrome://, the Web Store) get nothing: the
 * caller keeps the status, and the script asks for it ("page-status.ready") once the tab navigates to a page that
 * takes the injection.
 */
export async function send(tabId: number, message: object, frameId = 0) {
  try {
    return await chrome.tabs.sendMessage(tabId, message, { frameId })
  } catch {
    await inject(tabId, frameId)
    return await chrome.tabs.sendMessage(tabId, message, { frameId }).catch(() => undefined)
  }
}

/**
 * The tab's frames to reach for an eviction, top frame first. The top frame can't reach into a cross-site frame's
 * document, so another extension's popup inside one is only found by the script running in that frame. Other
 * extensions' own frames are skipped: they refuse the script, and eviction removes them from their parent.
 */
export async function frames(tabId: number): Promise<number[]> {
  let all: chrome.webNavigation.GetAllFrameResultDetails[] | null | undefined
  try {
    all = await chrome.webNavigation.getAllFrames({ tabId })
  } catch {
    all = undefined
  }
  const ids = (all ?? []).filter((frame) => !frame.url.startsWith("chrome-extension://")).map((frame) => frame.frameId)
  return [0, ...ids.filter((id) => id !== 0)]
}

/** Tabs whose page still has a status agents depend on, even when the debugger isn't attached to them. */
let busy: (tabId: number) => boolean = () => false

/**
 * Tabs with a status agents wait on keep the script after a navigation even without a debugger: another extension's
 * frame can detach it while the relay keeps the tab, and a handoff waiting there must show its card again on the next
 * page.
 */
export function keepWhileBusy(check: (tabId: number) => boolean) {
  busy = check
}

// A navigation starts a new document without the script. "loading" can still be the old document, so inject on
// "complete" too.
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.status !== "loading" && change.status !== "complete") return
  if (DebuggerHub.attachedTabs().includes(tabId) || busy(tabId)) void inject(tabId)
})
