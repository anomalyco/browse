export * as DebuggerHub from "./debugger-hub"

import { taggedError, wireErrorOf } from "../shared/wire"
import { classifyChromeDebuggerError } from "./agent-relay/wire"
import { serialQueue } from "./serial"

// The chrome.debugger attachments this extension holds, one per tab, for everything in it that drives tabs: today
// only the browse relay's agents. Chrome allows a single attachment per extension per tab, so a tab is either
// attached or not.

const attached = new Set<number>()
const pending = new Map<number, Promise<void>>()
/** Counts each tab's detaches, so an attach that was still settling when one happened doesn't mark the tab attached. */
const detaches = new Map<number, number>()
const RELAY_KEY = "agentRelayAttached"
/** Chrome can leave an attach (or the probe after one) unanswered while another extension's UI takes the tab over. */
const ATTACH_TIMEOUT = 4_000

/**
 * Attaches the debugger to the tab; a tab this worker already attached, and still holds, is left as it is. An attach
 * Chrome leaves unanswered fails after `timeoutMs`, so later attaches to the tab don't wait on it forever.
 */
export async function attach(tabId: number, timeoutMs = ATTACH_TIMEOUT) {
  if (attached.has(tabId)) {
    // The set can outlive the attachment without onDetach saying so; trusting it made every later attach a no-op.
    if (await ownedByUs(tabId, timeoutMs)) return
    attached.delete(tabId)
  }
  const inflight = pending.get(tabId)
  if (inflight) return inflight
  const generation = detaches.get(tabId) ?? 0
  const attaching = bounded(chrome.debugger.attach({ tabId }, "1.3"), timeoutMs, "attaching timed out")
    .catch(async (error: unknown) => {
      const raw = message(error)
      const alreadyAttached = /^(?:another debugger is )?already attached\b/i.test(raw)
      // After a service worker restart this extension's earlier attachment survives; probing proves it.
      if (!alreadyAttached || !(await ownedByUs(tabId, timeoutMs)))
        throw alreadyAttached
          ? taggedError(
              "Another debugger (DevTools or another extension) is attached to this tab. Ask the user to close it, then retry.",
              { code: "foreign_debugger" },
            )
          : taggedError(`Could not attach to this tab: ${raw}`, wireErrorOf(error) ?? classifyChromeDebuggerError(raw))
    })
    .then(() => {
      // Detached while this attach settled: the tab isn't ours anymore.
      if ((detaches.get(tabId) ?? 0) === generation) attached.add(tabId)
    })
    .finally(() => pending.delete(tabId))
  pending.set(tabId, attaching)
  await attaching
  void persist()
}

/** Detaches the debugger from the tab; the tab's debugger does not need to be attached by this call. */
export async function detach(tabId: number, timeoutMs = ATTACH_TIMEOUT) {
  attached.delete(tabId)
  detaches.set(tabId, (detaches.get(tabId) ?? 0) + 1)
  void persist()
  // Let an attach in flight land first, so Chrome's detach comes after it instead of leaving it attached.
  await pending.get(tabId)?.catch(() => undefined)
  await bounded(chrome.debugger.detach({ tabId }), timeoutMs, "detaching timed out").catch(() => undefined)
}

/** The tabs this worker holds a debugger attachment on. */
export function attachedTabs() {
  return Array.from(attached)
}

/** Whether a debugger.attach call is currently in flight for this tab. */
export function isAttaching(tabId: number) {
  return pending.has(tabId)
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
export async function restore(probeTimeoutMs = 1500, timeoutMs = ATTACH_TIMEOUT) {
  // Let a failed or timed-out read reject instead of treating it as empty and overwriting stored attachments below.
  const record = await bounded(chrome.storage.local.get(RELAY_KEY), timeoutMs, "restore read timed out")
  const stored = (Array.isArray(record[RELAY_KEY]) ? record[RELAY_KEY] : []) as unknown[]
  await Promise.all(
    stored.map(async (item) => {
      // Earlier versions stored bare tab ids.
      const { tabId, url } = typeof item === "number" ? { tabId: item, url: undefined } : (item as { tabId: number; url?: string })
      const tab = await bounded(chrome.tabs.get(tabId), timeoutMs, "tab lookup timed out").catch(() => undefined)
      if (!tab) return
      if (await ownedByUs(tabId, timeoutMs)) {
        // Target.getTargetInfo is answered by the browser even when the renderer is wedged behind an unanswered
        // dialog or paused child target; probe the renderer with a timeout before adopting.
        if (await rendererAlive(tabId, probeTimeoutMs)) {
          attached.add(tabId)
          return
        }
        const detached = await bounded(chrome.debugger.detach({ tabId }), timeoutMs, "detaching timed out").then(
          () => true,
          (error: unknown) => wireErrorOf(error)?.code !== "timeout",
        )
        // A timed-out detach leaves the old attachment in place; attach() would accept "already attached" via
        // browser-only Target.getTargetInfo and re-adopt the frozen renderer.
        if (!detached) return
      } else if (!url || tab.url !== url) {
        // Tab ids restart with the browser; only re-attach the same page, never a stranger that reused the id.
        return
      }
      const reattached = await attach(tabId, timeoutMs).then(
        () => true,
        () => false,
      )
      if (reattached && !(await rendererAlive(tabId, probeTimeoutMs))) {
        attached.delete(tabId)
        void bounded(chrome.debugger.detach({ tabId }), timeoutMs, "detaching timed out").catch(() => undefined)
      }
    }),
  )
  void persist()
}

chrome.debugger.onDetach.addListener((source) => {
  if (source.tabId === undefined) return
  attached.delete(source.tabId)
  void persist()
})

/** Set while the extension reloads itself: the detaches that follow mustn't erase the tabs it re-attaches. */
let frozen = false

/** Keeps the stored attachments as they are until the worker goes away (an extension reload). */
export function freeze() {
  frozen = true
}

const persistQueue = serialQueue()
let persistGen = 0

/**
 * Stores the attached tabs. Writes run one at a time, each with the tabs as they are when its turn comes: side by
 * side, a slower write with an older list could land last and drop tabs attached meanwhile, which a worker restart
 * then lost. Callers never await persist(), so the storage write itself is not timed out inside the queue (doing so
 * would release the queue and let a delayed stale write land last).
 */
function persist() {
  const gen = ++persistGen
  return persistQueue(async () => {
    if (frozen || gen !== persistGen) return
    const tabs = await Promise.all(
      attachedTabs().map(async (tabId) => ({
        tabId,
        url: (await bounded(chrome.tabs.get(tabId), ATTACH_TIMEOUT, "tab lookup timed out").catch(() => undefined))?.url,
      })),
    )
    if (!frozen && gen === persistGen) await chrome.storage.local.set({ [RELAY_KEY]: tabs })
  }).catch(() => undefined)
}

// Tab ids don't survive a browser restart.
chrome.runtime.onStartup.addListener(() => void chrome.storage.local.remove(RELAY_KEY))
// The stored URL identifies the page on re-attach, so keep it current.
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.url && attached.has(tabId)) void persist()
})

/** Chrome's attached flag includes DevTools and other extensions; a command only succeeds for ours. */
async function ownedByUs(tabId: number, timeoutMs = ATTACH_TIMEOUT) {
  return bounded(chrome.debugger.sendCommand({ tabId }, "Target.getTargetInfo"), timeoutMs, "probe timed out").then(
    () => true,
    () => false,
  )
}

/** `work`, or a rejection with `reason` once `ms` pass without an answer. */
function bounded<T>(work: Promise<T>, ms: number, reason: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(taggedError(reason, { code: "timeout", ms })), ms)
  })
  return Promise.race([work, timeout]).finally(() => clearTimeout(timer))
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
