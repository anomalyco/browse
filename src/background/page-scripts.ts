export * as PageScripts from "./page-scripts"

import { DebuggerHub } from "./debugger-hub"

// The page-status script (src/content/page-status.ts) runs only in tabs agents use: it is injected with the first
// page status the relay sends for a tab and again after each navigation of such a tab, never into every page the
// user visits. Injecting twice is harmless; the script keeps its first copy in a document.

const FILE = "content.js"

/** Injects the page-status script into the tab's top frame; restricted pages (chrome://, the Web Store) refuse it. */
async function inject(tabId: number) {
  await chrome.scripting
    .executeScript({ target: { tabId }, files: [FILE], injectImmediately: true })
    .catch(() => undefined)
}

/**
 * Messages the tab's page-status script, injecting it first when the document doesn't have it yet. Pages that refuse
 * the script (about:blank, chrome://, the Web Store) get nothing: the caller keeps the status, and the script asks for
 * it ("page-status.ready") once the tab navigates to a page that takes the injection.
 */
export async function send(tabId: number, message: object, shouldSend?: () => boolean) {
  if (shouldSend && !shouldSend()) return undefined
  try {
    return await chrome.tabs.sendMessage(tabId, message)
  } catch {
    if (shouldSend && !shouldSend()) return undefined
    await inject(tabId)
    if (shouldSend && !shouldSend()) return undefined
    return await chrome.tabs.sendMessage(tabId, message).catch(() => undefined)
  }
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
