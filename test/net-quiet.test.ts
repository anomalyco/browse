import { beforeEach, describe, expect, test } from "bun:test"
import { installChrome, StubEvent } from "./chrome-stub"
import { ARM_MS, createNetQuiet, NET_QUIET_TYPES, STALE_MS, type NetQuietAnswer, type NetQuietClock } from "../src/background/agent-relay/net-quiet"

// The extension's network-quiet signal (net-quiet.ts): armed for 5 s after an agent tab's main-frame commit, answers
// net.quiet at once or with one timer, ignores requests in flight over 1 s, and disarms on expiry, close and detach.

installChrome()

/** A manual clock: timers run only when a test advances time. */
function manualClock() {
  let now = 1_000
  let nextId = 1
  const timers = new Map<number, { at: number; run: () => void }>()
  const clock: NetQuietClock & { advance(ms: number): void; pending(): number } = {
    now: () => now,
    setTimeout: (run, ms) => {
      const id = nextId++
      timers.set(id, { at: now + ms, run })
      return id
    },
    clearTimeout: (handle) => {
      timers.delete(handle as number)
    },
    advance(ms) {
      const until = now + ms
      for (;;) {
        const due = [...timers.entries()].filter(([, t]) => t.at <= until).sort((a, b) => a[1].at - b[1].at)[0]
        if (!due) break
        timers.delete(due[0])
        now = due[1].at
        due[1].run()
      }
      now = until
    },
    pending: () => timers.size,
  }
  return clock
}

const webRequest = chrome.webRequest as unknown as Record<"onBeforeRequest" | "onCompleted" | "onErrorOccurred", StubEvent>
const committed = chrome.webNavigation.onCommitted as unknown as StubEvent

/** Fires a webRequest event the way Chrome does: only to listeners whose filter names the request's tab. */
function fire(event: StubEvent, details: { tabId: number; requestId: string }) {
  for (const listener of [...event.listeners]) {
    const filter = event.filters.get(listener) as { tabId?: number } | undefined
    if (filter?.tabId === undefined || filter.tabId === details.tabId) listener(details)
  }
}
const start = (tabId: number, requestId: string) => fire(webRequest.onBeforeRequest, { tabId, requestId })
const finish = (tabId: number, requestId: string) => fire(webRequest.onCompleted, { tabId, requestId })
const fail = (tabId: number, requestId: string) => fire(webRequest.onErrorOccurred, { tabId, requestId })
const commit = (tabId: number, frameId = 0) => committed.emit({ tabId, frameId, url: "https://example.com/" })
const listenerCount = () => webRequest.onBeforeRequest.listeners.length + webRequest.onCompleted.listeners.length + webRequest.onErrorOccurred.listeners.length

const AGENT = 7
const OTHER = 8
let clock: ReturnType<typeof manualClock>
let net: ReturnType<typeof createNetQuiet>

/** Collects a query's answer without awaiting, so a test can advance the clock first. */
function ask(tabId: number, quietMs: number, maxMs: number) {
  const box: { answer?: NetQuietAnswer } = {}
  void net.query(tabId, quietMs, maxMs).then((answer) => (box.answer = answer))
  return box
}
const flush = () => new Promise((resolve) => setTimeout(resolve, 0))

beforeEach(() => {
  for (const event of [...Object.values(webRequest), committed]) {
    event.listeners.length = 0
    event.filters.clear()
  }
  clock = manualClock()
  net = createNetQuiet({ isAgentTab: (tabId) => tabId === AGENT, clock })
})

describe("net-quiet arming", () => {
  test("arms on an agent tab's main-frame commit with a tab- and type-scoped filter", () => {
    expect(net.armed(AGENT)).toBe(false)
    commit(AGENT, 3)
    commit(OTHER)
    expect(net.armed(AGENT) || net.armed(OTHER)).toBe(false)
    expect(listenerCount()).toBe(0)
    commit(AGENT)
    expect(net.armed(AGENT)).toBe(true)
    expect(listenerCount()).toBe(3)
    const filter = webRequest.onBeforeRequest.filters.get(webRequest.onBeforeRequest.listeners[0]!)
    expect(filter).toEqual({ urls: ["<all_urls>"], tabId: AGENT, types: NET_QUIET_TYPES })
    expect(NET_QUIET_TYPES).toEqual(["main_frame", "sub_frame", "script", "xmlhttprequest", "other"] as typeof NET_QUIET_TYPES)
  })

  test("ignores prerendered documents", () => {
    committed.emit({ tabId: AGENT, frameId: 0, documentLifecycle: "prerender" })
    expect(net.armed(AGENT)).toBe(false)
  })

  test("disarms 5 s after the commit and removes its listeners; a new commit re-arms", async () => {
    commit(AGENT)
    clock.advance(ARM_MS - 1)
    expect(net.armed(AGENT)).toBe(true)
    clock.advance(1)
    expect(net.armed(AGENT)).toBe(false)
    expect(listenerCount()).toBe(0)
    expect(clock.pending()).toBe(0)
    expect(await net.query(AGENT, 100, 1_000)).toEqual({ armed: false })
    commit(AGENT)
    clock.advance(3_000)
    commit(AGENT)
    clock.advance(3_000)
    expect(net.armed(AGENT)).toBe(true)
    expect(listenerCount()).toBe(3)
  })

  test("an unwatched tab answers armed: false at once", async () => {
    expect(await net.query(OTHER, 100, 1_000)).toEqual({ armed: false })
  })
})

describe("net.quiet", () => {
  test("answers at once when the tab is already quiet", async () => {
    commit(AGENT)
    start(AGENT, "a")
    finish(AGENT, "a")
    clock.advance(200)
    const box = ask(AGENT, 120, 1_000)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 200 })
    expect(clock.pending()).toBe(1) // only the arm expiry
  })

  test("waits the quiet window after the commit itself", async () => {
    commit(AGENT)
    const box = ask(AGENT, 120, 1_000)
    clock.advance(119)
    await flush()
    expect(box.answer).toBeUndefined()
    clock.advance(1)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 120 })
  })

  test("a waiter wakes when the last request finishes and answers one quiet window later", async () => {
    commit(AGENT)
    start(AGENT, "a")
    start(AGENT, "b")
    const box = ask(AGENT, 120, 2_000)
    clock.advance(300)
    finish(AGENT, "a")
    clock.advance(200)
    await flush()
    expect(box.answer).toBeUndefined()
    fail(AGENT, "b")
    // Its one timer moved to the end of the quiet window after the finish, not the 1 s stale mark.
    expect(clock.pending()).toBe(2)
    clock.advance(119)
    await flush()
    expect(box.answer).toBeUndefined()
    clock.advance(1)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 120 })
    expect(clock.pending()).toBe(1)
  })

  test("requests in flight longer than 1 s no longer hold the tab", async () => {
    commit(AGENT)
    start(AGENT, "long-poll")
    clock.advance(STALE_MS - 1)
    expect((await net.query(AGENT, 120, 0)) as unknown).toEqual({ armed: true, quiet: false, inflight: 1, sinceLastMs: 999 })
    const box = ask(AGENT, 120, 3_000)
    clock.advance(1)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: STALE_MS })
  })

  test("gives up at maxMs with what is still in flight", async () => {
    commit(AGENT)
    start(AGENT, "first")
    const box = ask(AGENT, 120, 400)
    for (let i = 0; i < 4; i++) {
      clock.advance(90)
      start(AGENT, `r${i}`)
    }
    clock.advance(40)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: false, inflight: 5, sinceLastMs: 40 })
  })

  test("requests in other tabs don't count", async () => {
    commit(AGENT)
    clock.advance(200)
    start(OTHER, "x")
    expect(await net.query(AGENT, 120, 0)).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 200 })
  })

  test("a new document drops the old one's requests and restarts the window", async () => {
    commit(AGENT)
    start(AGENT, "old")
    clock.advance(100)
    const box = ask(AGENT, 120, 2_000)
    commit(AGENT)
    clock.advance(120)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 120 })
  })

  test("closing or detaching the tab disarms it and answers its waiters armed: false", async () => {
    commit(AGENT)
    start(AGENT, "a")
    const box = ask(AGENT, 120, 2_000)
    net.forget(AGENT)
    await flush()
    expect(box.answer).toEqual({ armed: false })
    expect(net.armed(AGENT)).toBe(false)
    expect(listenerCount()).toBe(0)
    expect(clock.pending()).toBe(0)
  })

  test("disarm 'idle' stops watching once the tab answers idle, and keeps watching while it is busy", async () => {
    commit(AGENT)
    start(AGENT, "a")
    expect(await net.query(AGENT, 0, 0, "idle")).toEqual({ armed: true, quiet: false, inflight: 1, sinceLastMs: 0 })
    expect(net.armed(AGENT)).toBe(true)
    finish(AGENT, "a")
    expect(await net.query(AGENT, 0, 0, "idle")).toEqual({ armed: true, quiet: true, inflight: 0, sinceLastMs: 0 })
    expect(net.armed(AGENT)).toBe(false)
    expect(listenerCount()).toBe(0)
    expect(clock.pending()).toBe(0)
  })

  test("disarm 'always' stops watching even while requests are still in flight", async () => {
    commit(AGENT)
    start(AGENT, "a")
    expect(await net.query(AGENT, 0, 0, "always")).toEqual({ armed: true, quiet: false, inflight: 1, sinceLastMs: 0 })
    expect(net.armed(AGENT)).toBe(false)
    expect(listenerCount()).toBe(0)
    expect(clock.pending()).toBe(0)
  })

  test("expiry answers its waiters with the tab as it stands", async () => {
    commit(AGENT)
    clock.advance(ARM_MS - 100)
    start(AGENT, "late")
    const box = ask(AGENT, 120, 2_000)
    clock.advance(100)
    await flush()
    expect(box.answer).toEqual({ armed: true, quiet: false, inflight: 1, sinceLastMs: 100 })
    expect(clock.pending()).toBe(0)
  })
})
