// A per-tab network-quiet signal for the relay's settle step (`net.quiet`). Observe-only chrome.webRequest listeners,
// scoped twice: they exist only for agent tabs, and only for ARM_MS after a main-frame commit (settling only applies to
// young documents). Always-on listeners measured +37% on a 20-tab request burst and tripled worker round trips.
// No polling and no unsolicited messages: a query answers at once when the tab is already quiet, else it keeps one
// timer, moved only when a request finishes.

/** How long after a main-frame commit a tab's requests are watched. */
export const ARM_MS = 5_000
/** Requests in flight longer than this (long polls, streams, beacons) no longer keep a tab busy. */
export const STALE_MS = 1_000
/** What a page waits on before it shows content; images, styles, fonts and media don't hold it. */
export const NET_QUIET_TYPES = ["main_frame", "sub_frame", "script", "xmlhttprequest", "other"] as chrome.webRequest.ResourceType[]

export type NetQuietAnswer =
  | { armed: false }
  | { armed: true; quiet: boolean; inflight: number; sinceLastMs: number }

export type NetQuietDisarm = false | "idle" | "always"

export type NetQuietClock = {
  now(): number
  setTimeout(run: () => void, ms: number): unknown
  clearTimeout(handle: unknown): void
}

type Waiter = { quietMs: number; deadline: number; timer: unknown; resolve: (answer: NetQuietAnswer) => void }

type Armed = {
  /** Request id -> when it started. */
  readonly inflight: Map<string, number>
  /** When a request last started or finished, or the document committed. */
  last: number
  expiry: unknown
  readonly waiters: Set<Waiter>
  /** Observe-only: never answers with a BlockingResponse. */
  readonly started: (details: { requestId: string }) => undefined
  readonly finished: (details: { requestId: string }) => void
}

const realClock: NetQuietClock = {
  now: () => performance.now(),
  setTimeout: (run, ms) => setTimeout(run, ms),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
}

export function createNetQuiet(input: { isAgentTab: (tabId: number) => boolean; clock?: NetQuietClock }) {
  const clock = input.clock ?? realClock
  const tabs = new Map<number, Armed>()
  const webRequest = (globalThis as { chrome?: typeof chrome }).chrome?.webRequest

  const status = (state: Armed, quietMs: number) => {
    const now = clock.now()
    let inflight = 0
    let youngest = -Infinity
    for (const at of state.inflight.values())
      if (now - at < STALE_MS) {
        inflight++
        youngest = Math.max(youngest, at)
      }
    const sinceLastMs = Math.max(0, now - state.last)
    const answer: NetQuietAnswer = {
      armed: true,
      quiet: inflight === 0 && sinceLastMs >= quietMs,
      inflight,
      sinceLastMs: Math.round(sinceLastMs),
    }
    // The earliest the tab can be quiet if nothing else happens: its young requests stale and the window passed.
    const next = Math.max(state.last + quietMs, inflight ? youngest + STALE_MS : -Infinity)
    return { now, answer, next }
  }

  const settle = (state: Armed, waiter: Waiter, result: NetQuietAnswer) => {
    clock.clearTimeout(waiter.timer)
    state.waiters.delete(waiter)
    waiter.resolve(result)
  }

  /** Answers `waiter` if the tab is quiet or its time is up, else (re)sets its one timer for the earliest chance. */
  const check = (state: Armed, waiter: Waiter) => {
    const { now, answer, next } = status(state, waiter.quietMs)
    if (answer.armed && (answer.quiet || now >= waiter.deadline)) return settle(state, waiter, answer)
    clock.clearTimeout(waiter.timer)
    waiter.timer = clock.setTimeout(() => check(state, waiter), Math.max(0, Math.min(next, waiter.deadline) - now))
  }

  const listen = (state: Armed, tabId: number) => {
    if (!webRequest) return
    const filter = { urls: ["<all_urls>"], tabId, types: NET_QUIET_TYPES }
    webRequest.onBeforeRequest.addListener(state.started, filter)
    webRequest.onCompleted.addListener(state.finished, filter)
    webRequest.onErrorOccurred.addListener(state.finished, filter)
  }

  const unlisten = (state: Armed) => {
    if (!webRequest) return
    webRequest.onBeforeRequest.removeListener(state.started)
    webRequest.onCompleted.removeListener(state.finished)
    webRequest.onErrorOccurred.removeListener(state.finished)
  }

  /** Stops watching `tabId`. Waiters get `{armed: false}` when it closed or detached, else the tab as it stands. */
  const disarm = (tabId: number, gone: boolean) => {
    const state = tabs.get(tabId)
    if (!state) return
    tabs.delete(tabId)
    clock.clearTimeout(state.expiry)
    unlisten(state)
    for (const waiter of [...state.waiters]) settle(state, waiter, gone ? { armed: false } : status(state, waiter.quietMs).answer)
  }

  /** A main-frame commit in an agent tab: watch its requests for the next ARM_MS. */
  const arm = (tabId: number) => {
    if (!webRequest || !input.isAgentTab(tabId)) return
    const existing = tabs.get(tabId)
    if (existing) {
      // A new document: the old one's requests no longer count, and its waiters now wait on the new one.
      existing.inflight.clear()
      existing.last = clock.now()
      clock.clearTimeout(existing.expiry)
      existing.expiry = clock.setTimeout(() => disarm(tabId, false), ARM_MS)
      for (const waiter of [...existing.waiters]) check(existing, waiter)
      return
    }
    const state: Armed = {
      inflight: new Map(),
      last: clock.now(),
      expiry: undefined,
      waiters: new Set(),
      started: ({ requestId }) => {
        const at = clock.now()
        state.inflight.set(requestId, at)
        state.last = at
        return undefined
      },
      // A start can only make quiet later, so only a finish moves the waiters' timers.
      finished: ({ requestId }) => {
        state.inflight.delete(requestId)
        state.last = clock.now()
        for (const waiter of [...state.waiters]) check(state, waiter)
      },
    }
    state.expiry = clock.setTimeout(() => disarm(tabId, false), ARM_MS)
    tabs.set(tabId, state)
    listen(state, tabId)
  }

  /** Whether `tabId` is quiet: no request younger than STALE_MS in flight, none started or finished for `quietMs`.
   * `disarmMode`: stop watching the tab once it answers (`"idle"` only when none are in flight, `"always"` either way). */
  const query = (tabId: number, quietMs: number, maxMs: number, disarmMode: NetQuietDisarm = false): Promise<NetQuietAnswer> => {
    const state = tabs.get(tabId)
    if (!state) return Promise.resolve({ armed: false })
    return new Promise((resolve) => {
      const waiter: Waiter = {
        quietMs: Math.max(0, quietMs),
        deadline: clock.now() + Math.max(0, maxMs),
        timer: undefined,
        resolve: (answer) => {
          if (disarmMode && answer.armed && (disarmMode === "always" || answer.inflight === 0) && tabs.get(tabId) === state)
            disarm(tabId, false)
          resolve(answer)
        },
      }
      state.waiters.add(waiter)
      check(state, waiter)
    })
  }

  const onCommitted = (details: { tabId: number; frameId: number; documentLifecycle?: string }) => {
    if (details.frameId !== 0 || details.documentLifecycle === "prerender") return
    arm(details.tabId)
  }
  if (webRequest) chrome.webNavigation.onCommitted.addListener(onCommitted)

  return {
    query,
    /** The tab closed or the relay let it go. */
    forget: (tabId: number) => disarm(tabId, true),
    armed: (tabId: number) => tabs.has(tabId),
  }
}

export type NetQuiet = ReturnType<typeof createNetQuiet>