export * as DebuggerHub from "./debugger-hub"

// The chrome.debugger attachments this extension holds, one per tab, for everything in it that drives tabs: today
// only the browse relay's agents. Chrome allows a single attachment per extension per tab, so a tab is either
// attached or not.

const attached = new Set<number>()
const attachedUrls = new Map<number, string | undefined>()
const pending = new Map<number, Promise<void>>()
/** Bumped on every detach/onDetach so an in-flight CDP command never resurrects a detached tab. */
const detachEpochs = new Map<number, number>()
const RELAY_KEY = "agentRelayAttached"

export function epoch(tabId: number) {
  return detachEpochs.get(tabId) ?? 0
}

function bumpEpoch(tabId: number) {
  detachEpochs.set(tabId, epoch(tabId) + 1)
}

/** Attaches the debugger to the tab; a tab this worker already attached is left as it is. */
export async function attach(tabId: number) {
  if (attached.has(tabId)) return
  const inflight = pending.get(tabId)
  if (inflight) return inflight
  const startEpoch = epoch(tabId)
  const attaching = chrome.debugger
    .attach({ tabId }, "1.3")
    .catch(async (error: unknown) => {
      // After a service worker restart this extension's earlier attachment survives; probing proves it.
      if (!/already attached/i.test(message(error)) || !(await ownedByUs(tabId)))
        throw new Error(
          /already attached/i.test(message(error))
            ? "Another debugger (DevTools or another extension) is attached to this tab. Ask the user to close it, then retry."
            : `Could not attach to this tab: ${message(error)}`,
        )
    })
    .then(async () => {
      if (epoch(tabId) !== startEpoch) {
        await chrome.debugger.detach({ tabId }).catch(() => undefined)
        return
      }
      attached.add(tabId)
      const tab = await chrome.tabs.get(tabId).catch(() => undefined)
      if (attached.has(tabId)) attachedUrls.set(tabId, tab?.url)
    })
    .finally(() => pending.delete(tabId))
  pending.set(tabId, attaching)
  await attaching
  void persist()
}

/** Detaches the debugger from the tab; the tab's debugger does not need to be attached by this call. */
export async function detach(tabId: number) {
  bumpEpoch(tabId)
  attached.delete(tabId)
  attachedUrls.delete(tabId)
  void persist()
  const inflight = pending.get(tabId)
  if (inflight) await inflight.catch(() => undefined)
  await chrome.debugger.detach({ tabId }).catch(() => undefined)
}

/** The tabs this worker holds a debugger attachment on. */
export function attachedTabs() {
  return Array.from(attached)
}

/**
 * Restores the attachments after a service worker restart (Chrome keeps them, the worker's memory does not) or an
 * extension reload or update (the attachments are gone too, so the tabs are attached again). Either way the relay
 * gets its sessions' tabs back instead of losing them.
 *
 * An attachment that outlived the worker and still answers is adopted as it is: detaching and re-attaching only
 * flashes the debugging infobar and resizes the page's viewport again. One that doesn't answer (a dialog or a paused
 * child target the old worker left nobody to answer, which made later commands time out) is replaced. The relay sets
 * the tab up again from scratch in either case, because a new worker's memory starts empty.
 */
export async function restore(probeTimeoutMs = 1500) {
  const stored = ((await chrome.storage.local.get(RELAY_KEY))[RELAY_KEY] ?? []) as unknown[]
  await Promise.all(
    stored.map(async (item) => {
      // Earlier versions stored bare tab ids.
      const { tabId, url } = typeof item === "number" ? { tabId: item, url: undefined } : (item as { tabId: number; url?: string })
      const tab = await chrome.tabs.get(tabId).catch(() => undefined)
      if (!tab) return
      if (await ownedByUs(tabId)) {
        // Target.getTargetInfo is answered by the browser even when the renderer is wedged behind an unanswered
        // dialog or paused child target; probe the renderer with a timeout before adopting.
        if (await rendererAlive(tabId, probeTimeoutMs)) {
          attached.add(tabId)
          attachedUrls.set(tabId, tab.url)
          return
        }
        await chrome.debugger.detach({ tabId }).catch(() => undefined)
        await attach(tabId).catch(() => undefined)
        return
      }
      // Tab ids restart with the browser; only re-attach the same page, never a stranger that reused the id.
      if (!url || tab.url !== url) return
      await attach(tabId).catch(() => undefined)
    }),
  )
  void persist()
}

chrome.debugger.onDetach.addListener((source) => {
  if (source.tabId === undefined) return
  bumpEpoch(source.tabId)
  attached.delete(source.tabId)
  attachedUrls.delete(source.tabId)
  void persist()
})

/** Set while the extension reloads itself: the detaches that follow mustn't erase the tabs it re-attaches. */
let frozen = false

/** Keeps the stored attachments as they are until the worker goes away (an extension reload). */
export function freeze() {
  frozen = true
}

let persisting: Promise<void> | undefined
let persistDirty = false

/**
 * Stores the attached tabs from the in-memory URL map, coalescing concurrent bursts into at most one in-flight
 * write plus one trailing write so navigation storms never trigger O(attached) `chrome.tabs.get` queues.
 */
function persist() {
  persistDirty = true
  if (persisting) return persisting
  persisting = (async () => {
    while (persistDirty) {
      persistDirty = false
      if (frozen) return
      const tabs = attachedTabs().map((tabId) => ({ tabId, url: attachedUrls.get(tabId) }))
      if (!frozen) await chrome.storage.local.set({ [RELAY_KEY]: tabs })
    }
  })()
    .catch(() => undefined)
    .finally(() => {
      persisting = undefined
      if (persistDirty) void persist()
    })
  return persisting
}

// Tab ids don't survive a browser restart.
chrome.runtime.onStartup.addListener(() => void chrome.storage.local.remove(RELAY_KEY))
// The stored URL identifies the page on re-attach, so keep it current without querying every other attached tab.
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.url && attached.has(tabId)) {
    attachedUrls.set(tabId, change.url)
    void persist()
  }
})

/** Chrome's attached flag includes DevTools and other extensions; a command only succeeds for ours. */
async function ownedByUs(tabId: number) {
  return chrome.debugger.sendCommand({ tabId }, "Target.getTargetInfo").then(
    () => true,
    () => false,
  )
}

/** Confirms the renderer answers (not wedged behind an unanswered dialog or paused child) without running JS. */
async function rendererAlive(tabId: number, timeoutMs: number) {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    return await Promise.race([
      chrome.debugger.sendCommand({ tabId }, "Page.getLayoutMetrics").then(
        () => true,
        () => false,
      ),
      new Promise<boolean>((resolve) => {
        timer = setTimeout(() => resolve(false), timeoutMs)
      }),
    ])
  } finally {
    if (timer !== undefined) clearTimeout(timer)
  }
}

function message(error: unknown) {
  return error instanceof Error ? error.message : String(error)
}
