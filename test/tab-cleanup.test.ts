import { afterAll, beforeEach, describe, expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "./chrome-stub"

// The status page's "Close tabs agents haven't touched for" setting (tab-cleanup.ts): 10 minutes by default, 30, 60,
// or never (0). The periodic alarm closes idle agent tabs by it; guarded tabs (a script running, a handoff waiting, a
// recording) stay open whatever the setting.

const stub = installChrome()
const { TabCleanup } = await import("../src/background/tab-cleanup")

const realNow = Date.now
let now = realNow()
Date.now = () => now
afterAll(() => {
  Date.now = realNow
})

const ALARM = "opencode-browser-tab-cleanup"
const MARKER = "\u2063"
const alarm = () => (chrome.alarms.onAlarm as unknown as StubEvent).emit({ name: ALARM })
const guarded = new Set<number>()
TabCleanup.guard((tabId) => guarded.has(tabId))

let window = 0
/** An agent tab in the background of the user's window, touched `minutesAgo`. */
async function agentTab(minutesAgo: number) {
  const tab = await stub.chrome.tabs.create({ windowId: window, url: "https://example.com/", active: false })
  now -= minutesAgo * 60_000
  TabCleanup.track(tab.id)
  now += minutesAgo * 60_000
  return tab.id
}
const open = (tabId: number) => stub.state.tabs.has(tabId)
async function runAlarm() {
  alarm()
  for (let i = 0; i < 20; i++) await settle()
}

beforeEach(async () => {
  stub.state.tabs.clear()
  stub.state.windows.clear()
  stub.state.groups.clear()
  stub.state.calls.length = 0
  guarded.clear()
  await stub.chrome.storage.local.remove("tabCleanupCreating")
  window = (await stub.chrome.windows.create({ url: "https://user.example/", focused: true })).id
  await stub.chrome.storage.local.remove("tabCleanupIdleMinutes")
})

describe("idle tab cleanup", () => {
  test("by default closes agent tabs untouched for 10 minutes", async () => {
    const stale = await agentTab(11)
    const fresh = await agentTab(5)
    expect(await TabCleanup.idleMinutes()).toBe(10)
    await runAlarm()
    expect(open(stale)).toBe(false)
    expect(open(fresh)).toBe(true)
  })

  test("set to 30 minutes, a tab idle for 15 stays and one idle for 31 closes", async () => {
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: 30 })
    const fifteen = await agentTab(15)
    const thirtyOne = await agentTab(31)
    await runAlarm()
    expect(open(fifteen)).toBe(true)
    expect(open(thirtyOne)).toBe(false)
  })

  test("a tab list's url and title lookups don't restart the idle clock; an agent's command does", async () => {
    const listed = await agentTab(11)
    const used = await agentTab(11)
    TabCleanup.touchForCommand(listed, "Target.getTargetInfo")
    TabCleanup.touchForCommand(used, "Runtime.evaluate")
    await runAlarm()
    expect(open(listed)).toBe(false)
    expect(open(used)).toBe(true)
  })

  test("set to never, the alarm closes nothing, however long a tab sat", async () => {
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: 0 })
    const day = await agentTab(24 * 60)
    await runAlarm()
    expect(open(day)).toBe(true)
  })

  test("set to never, an agent's cleanup without a time closes only tabs idle for 10 minutes", async () => {
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: 0 })
    const stale = await agentTab(11)
    const fresh = await agentTab(2)
    const closed = await TabCleanup.cleanup()
    expect(closed.map((tab) => tab.tabId)).toEqual([stale])
    expect(open(fresh)).toBe(true)
  })

  test("a guarded tab (running, waiting or recording) stays open past the time", async () => {
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: 10 })
    const busy = await agentTab(60)
    guarded.add(busy)
    await runAlarm()
    expect(open(busy)).toBe(true)
    guarded.delete(busy)
    await runAlarm()
    expect(open(busy)).toBe(false)
  })

  test("an invalid stored value reads as the default", async () => {
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: "soon" })
    expect(await TabCleanup.idleMinutes()).toBe(10)
    await stub.chrome.storage.local.set({ tabCleanupIdleMinutes: -5 })
    expect(await TabCleanup.idleMinutes()).toBe(10)
  })

  test("a tab the user works in longer than the time doesn't close as soon as they leave it", async () => {
    const worked = await agentTab(0)
    await stub.chrome.tabs.update(worked, { active: true })
    ;(chrome.tabs.onActivated as unknown as StubEvent).emit({ tabId: worked, windowId: window })
    for (let minute = 0; minute < 11; minute++) {
      now += 60_000
      await runAlarm()
    }
    expect(open(worked)).toBe(true)
    const other = await stub.chrome.tabs.create({ windowId: window, url: "https://user.example/2", active: true })
    ;(chrome.tabs.onActivated as unknown as StubEvent).emit({ tabId: other.id, windowId: window })
    now += 9 * 60_000
    await runAlarm()
    expect(open(worked)).toBe(true)
    now += 2 * 60_000
    await runAlarm()
    expect(open(worked)).toBe(false)
  })

  test("keepOpen keeps a tab past the time (and turns off again); a normal tab still closes", async () => {
    const kept = await agentTab(60)
    const normal = await agentTab(60)
    TabCleanup.keepOpen(kept, true)
    expect((await TabCleanup.cleanup({ minutes: 0 })).map((tab) => tab.tabId)).toEqual([normal])
    expect(open(kept)).toBe(true)
    TabCleanup.keepOpen(kept, false)
    expect((await TabCleanup.cleanup({ minutes: 0 })).map((tab) => tab.tabId)).toEqual([kept])
  })
})

describe("closing a tab in an agent group", () => {
  test("ungroups it before removing it, even when other tabs are in the group", async () => {
    const first = await agentTab(0)
    const second = await agentTab(0)
    const groupId = await stub.chrome.tabs.group({ tabIds: [first, second] })
    await stub.chrome.tabGroups.update(groupId, { title: `github${MARKER}` })
    stub.state.calls.length = 0
    const closed = await TabCleanup.cleanup({ minutes: 0 })
    expect(closed.map((tab) => tab.tabId)).toEqual([first, second])
    expect(stub.state.calls).toEqual([
      `ungroup:${first}`,
      `remove:${first}`,
      `ungroup:${second}`,
      `remove:${second}`,
    ])
    expect(stub.state.groups.has(groupId)).toBe(false)
  })
})

describe("closing the last tab of the last window", () => {
  /** `count` agent tabs left as their window's only tabs. */
  async function onlyTabsInWindow(count: number, windowId = window) {
    const tabIds: number[] = []
    for (let i = 0; i < count; i++) {
      const tab = await stub.chrome.tabs.create({ windowId, url: "https://example.com/", active: false })
      TabCleanup.track(tab.id)
      tabIds.push(tab.id)
    }
    for (const tab of await stub.chrome.tabs.query({ windowId }))
      if (!tabIds.includes(tab.id!)) await stub.chrome.tabs.remove(tab.id!)
    return tabIds
  }

  test("opens a plain new tab in the window before closing it", async () => {
    const [tabId] = await onlyTabsInWindow(1)
    const created: Array<{ windowId?: number; url?: string }> = []
    const order: string[] = []
    const create = stub.chrome.tabs.create
    const remove = stub.chrome.tabs.remove
    stub.chrome.tabs.create = async (options) => {
      order.push("create")
      created.push(options)
      return create(options)
    }
    stub.chrome.tabs.remove = async (ids) => {
      order.push("remove")
      return remove(ids)
    }
    try {
      await TabCleanup.cleanup({ minutes: 0 })
      expect(order).toEqual(["create", "remove"])
      // No url: the browser's new-tab page, not another agent page.
      expect(created).toEqual([{ windowId: window }])
      expect(open(tabId)).toBe(false)
      const [replacement] = await stub.chrome.tabs.query({ windowId: window })
      expect(replacement!.groupId).toBe(-1)
      expect(await TabCleanup.isTracked(replacement!.id!)).toBe(false)
    } finally {
      stub.chrome.tabs.create = create
      stub.chrome.tabs.remove = remove
    }
  })

  test("with another normal window open, closes it without a new tab", async () => {
    const [tabId] = await onlyTabsInWindow(1)
    await stub.chrome.windows.create({ url: "https://other.example/", focused: true })
    const created: Array<{ windowId?: number; url?: string }> = []
    const create = stub.chrome.tabs.create
    stub.chrome.tabs.create = async (options) => {
      created.push(options)
      return create(options)
    }
    try {
      await TabCleanup.cleanup({ minutes: 0 })
      expect(created).toEqual([])
      expect(open(tabId)).toBe(false)
      expect(await stub.chrome.tabs.query({ windowId: window })).toEqual([])
    } finally {
      stub.chrome.tabs.create = create
    }
  })

  test("two closes at once leave one plain new tab", async () => {
    const [first, second] = await onlyTabsInWindow(2)
    const created: Array<{ windowId?: number; url?: string }> = []
    const create = stub.chrome.tabs.create
    stub.chrome.tabs.create = async (options) => {
      created.push(options)
      return create(options)
    }
    try {
      await Promise.all([TabCleanup.closeAgentTab(first), TabCleanup.closeAgentTab(second)])
      expect(created).toEqual([{ windowId: window }])
      expect(open(first)).toBe(false)
      expect(open(second)).toBe(false)
      const remaining = await stub.chrome.tabs.query({ windowId: window })
      expect(remaining).toHaveLength(1)
      expect(remaining[0]!.groupId).toBe(-1)
      expect(await TabCleanup.isTracked(remaining[0]!.id!)).toBe(false)
    } finally {
      stub.chrome.tabs.create = create
    }
  })

  test("a replacement that can't be created keeps the tab, its group and its tracking", async () => {
    const [tabId] = await onlyTabsInWindow(1)
    const groupId = await stub.chrome.tabs.group({ tabIds: [tabId] })
    await stub.chrome.tabGroups.update(groupId, { title: `github${MARKER}` })
    const create = stub.chrome.tabs.create
    stub.chrome.tabs.create = async () => {
      throw new Error("cannot create a tab")
    }
    try {
      await expect(TabCleanup.closeAgentTab(tabId)).rejects.toThrow("cannot create a tab")
      expect(open(tabId)).toBe(true)
      expect(stub.state.tabs.get(tabId)!.groupId).toBe(groupId)
      expect(stub.state.groups.get(groupId)?.title).toBe(`github${MARKER}`)
      expect(await TabCleanup.isTracked(tabId)).toBe(true)
    } finally {
      stub.chrome.tabs.create = create
    }
  })

  test("a hung Chrome call fails its close and the queue moves on", async () => {
    const [hung, other] = await onlyTabsInWindow(2)
    const get = stub.chrome.tabs.get
    stub.chrome.tabs.get = async (id) => {
      if (id === hung) return new Promise<never>(() => {})
      return get(id)
    }
    try {
      const first = TabCleanup.closeAgentTab(hung)
      const second = TabCleanup.closeAgentTab(other)
      await expect(first).rejects.toThrow(`closing tab ${hung} timed out`)
      await second
      expect(open(hung)).toBe(true)
      expect(open(other)).toBe(false)
    } finally {
      stub.chrome.tabs.get = get
    }
  }, 20_000)

  test("a window lookup that hangs counts as the last window, so a new tab is created", async () => {
    const [tabId] = await onlyTabsInWindow(1)
    stub.state.getAllHangs = true
    const created: Array<{ windowId?: number }> = []
    const create = stub.chrome.tabs.create
    stub.chrome.tabs.create = async (options) => {
      created.push(options)
      return create(options)
    }
    try {
      await TabCleanup.closeAgentTab(tabId)
      expect(created).toEqual([{ windowId: window }])
      expect(open(tabId)).toBe(false)
    } finally {
      stub.chrome.tabs.create = create
      stub.state.getAllHangs = false
    }
  }, 10_000)

  test("a popup as the last window gets a normal window instead of a tab in the popup", async () => {
    const popup = (await stub.chrome.windows.create({ type: "popup", url: "https://popup.example/", focused: false })).id
    const [tabId] = await onlyTabsInWindow(1, popup)
    await stub.chrome.windows.remove(window)
    const tabsCreated: unknown[] = []
    const windowsCreated: Array<{ focused?: boolean; type?: string; url?: string }> = []
    let replacementWindow: number | undefined
    const createTab = stub.chrome.tabs.create
    const createWindow = stub.chrome.windows.create
    stub.chrome.tabs.create = async (options) => {
      tabsCreated.push(options)
      return createTab(options)
    }
    stub.chrome.windows.create = async (options) => {
      windowsCreated.push(options ?? {})
      const created = await createWindow(options)
      replacementWindow = created.id
      return created
    }
    try {
      await TabCleanup.closeAgentTab(tabId)
      expect(tabsCreated).toEqual([])
      expect(windowsCreated).toEqual([{ focused: false, type: "normal" }])
      expect(open(tabId)).toBe(false)
      expect(replacementWindow).not.toBeUndefined()
      expect(replacementWindow).not.toBe(popup)
      const replacement = await stub.chrome.tabs.query({ windowId: replacementWindow! })
      expect(replacement).toHaveLength(1)
      expect(replacement[0]!.groupId).toBe(-1)
      expect(await TabCleanup.isTracked(replacement[0]!.id!)).toBe(false)
      // Not the agent window: only AgentWindow.openTab records that.
      expect(await stub.chrome.storage.session.get("agentWindowId")).toEqual({})
    } finally {
      stub.chrome.tabs.create = createTab
      stub.chrome.windows.create = createWindow
    }
  })

  test("closing the last tab directly also leaves a plain tab first", async () => {
    const [tabId] = await onlyTabsInWindow(1)
    const created: Array<{ windowId?: number; url?: string }> = []
    const order: string[] = []
    const create = stub.chrome.tabs.create
    const remove = stub.chrome.tabs.remove
    stub.chrome.tabs.create = async (options) => {
      order.push("create")
      created.push(options)
      return create(options)
    }
    stub.chrome.tabs.remove = async (ids) => {
      order.push("remove")
      return remove(ids)
    }
    try {
      await TabCleanup.closeAgentTab(tabId)
      expect(order).toEqual(["create", "remove"])
      // No url: the browser's new-tab page, not another agent page.
      expect(created).toEqual([{ windowId: window }])
      expect(open(tabId)).toBe(false)
      const [replacement] = await stub.chrome.tabs.query({ windowId: window })
      expect(replacement!.groupId).toBe(-1)
      expect(await TabCleanup.isTracked(replacement!.id!)).toBe(false)
    } finally {
      stub.chrome.tabs.create = create
      stub.chrome.tabs.remove = remove
    }
  })
})

describe("a tab the relay ungroups itself", () => {
  test("keeps idle tracking, unlike a tab the user drags out of the agent group", async () => {
    const byRelay = await agentTab(0)
    const byUser = await agentTab(0)
    await stub.chrome.tabs.group({ tabIds: [byRelay, byUser] })
    await TabCleanup.relayUngroup(byRelay, () => stub.chrome.tabs.ungroup(byRelay))
    await stub.chrome.tabs.ungroup(byUser)
    expect(await TabCleanup.isTracked(byRelay)).toBe(true)
    expect(await TabCleanup.isTracked(byUser)).toBe(false)
  })

  test("does not keep a mark when no group change arrives, so a later user drag-out still forgets", async () => {
    const tabId = await agentTab(0)
    await stub.chrome.tabs.group({ tabIds: [tabId] })
    // The ungroup failed or the tab was already ungrouped: settle without a group-change event.
    await TabCleanup.relayUngroup(tabId, async () => undefined)
    await settle()
    await stub.chrome.tabs.ungroup(tabId)
    expect(await TabCleanup.isTracked(tabId)).toBe(false)
  })
})

describe("a tab the user takes back", () => {
  test("comes back with its sound when browse muted it, and keeps a mute the user set", async () => {
    const ours = await agentTab(0)
    const theirs = await agentTab(0)
    await stub.chrome.tabs.group({ tabIds: [ours, theirs] })
    for (const tabId of [ours, theirs]) await stub.chrome.tabs.update(tabId, { muted: true })
    // The user muted this one themselves: that mute stays after the tab is theirs again.
    stub.state.tabs.get(theirs)!.mutedInfo = { muted: true, reason: "user" }
    // Dragging both out of the agent group hands them to the user.
    await stub.chrome.tabs.ungroup(ours)
    await stub.chrome.tabs.ungroup(theirs)
    for (let i = 0; i < 20; i++) await settle()
    expect(await TabCleanup.isTracked(ours)).toBe(false)
    expect(await TabCleanup.isTracked(theirs)).toBe(false)
    expect(stub.state.tabs.get(ours)!.muted).toBe(false)
    expect(stub.state.tabs.get(theirs)!.muted).toBe(true)
  })

  test("restores sound when claimed via forget() before tracking commits, keeping a user-set mute", async () => {
    const ours = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const theirs = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await stub.chrome.tabs.update(ours, { muted: true })
    await stub.chrome.tabs.update(theirs, { muted: true })
    stub.state.tabs.get(theirs)!.mutedInfo = { muted: true, reason: "user" }
    expect(await TabCleanup.isTracked(ours)).toBe(false)
    TabCleanup.forget(ours)
    TabCleanup.forget(theirs)
    for (let i = 0; i < 20; i++) await settle()
    expect(stub.state.tabs.get(ours)!.muted).toBe(false)
    expect(stub.state.tabs.get(theirs)!.muted).toBe(true)
  })
})

describe("a tab that fails to close", () => {
  test("is put back in its group, stays tracked and is retried by the next cleanup", async () => {
    const tabId = await agentTab(60)
    const other = await stub.chrome.tabs.create({ windowId: window, url: "https://user.example/2", active: false })
    const groupId = await stub.chrome.tabs.group({ tabIds: [tabId, other.id] })
    await stub.chrome.tabGroups.update(groupId, { title: `github${MARKER}` })
    const remove = stub.chrome.tabs.remove
    let failed = false
    stub.chrome.tabs.remove = async (ids) => {
      const list = Array.isArray(ids) ? ids : [ids]
      if (!failed && list.includes(tabId)) {
        failed = true
        throw new Error("Tabs cannot be edited right now (user may be dragging a tab).")
      }
      return remove(ids)
    }
    try {
      expect(await TabCleanup.cleanup({ minutes: 0 })).toEqual([])
      expect(open(tabId)).toBe(true)
      expect(stub.state.tabs.get(tabId)!.groupId).toBe(groupId)
      expect(await TabCleanup.isTracked(tabId)).toBe(true)
      const closed = await TabCleanup.cleanup({ minutes: 0 })
      expect(closed.map((tab) => tab.tabId)).toEqual([tabId])
      expect(open(tabId)).toBe(false)
      expect(await TabCleanup.isTracked(tabId)).toBe(false)
    } finally {
      stub.chrome.tabs.remove = remove
    }
  })
})

describe("a tab the worker was opening when it stopped", () => {
  /** Binds a create marker and simulates a transient abort-close failure so the marker stays for reconcileCreates. */
  async function abandonCreate(tabId: number, url = "about:blank") {
    const session = TabCleanup.startCreate(url)
    await session.bind(tabId)
    const get = stub.chrome.tabs.get
    stub.chrome.tabs.get = async () => {
      throw new Error("transient read failure")
    }
    try {
      await session.abort()
    } finally {
      stub.chrome.tabs.get = get
    }
  }

  test("is spared while in flight, and closed on the next worker start once tabId is recorded; user tabs stay", async () => {
    const before = await agentTab(0)
    const session = TabCleanup.startCreate("about:blank")
    // A user background about:blank opened right after startCreate must never be mistaken for the orphan.
    const userBg = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const lost = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await session.bind(lost)
    const user = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: true })).id
    // A concurrent reconcile in the live worker must not kill its own in-flight create.
    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    expect(open(lost)).toBe(true)
    // A fresh worker in the same browser boot (same session-storage bootId) closes only the recorded orphan.
    const restarted = (await import(`../src/background/tab-cleanup?orphan=${Date.now()}-${Math.random()}`)) as typeof TabCleanup
    const closed = await restarted.reconcileCreates(() => false)
    expect(closed.map((tab) => tab.tabId)).toEqual([lost])
    expect(open(before)).toBe(true)
    expect(open(userBg)).toBe(true)
    expect(open(user)).toBe(true)
    // Nothing is pending any more.
    expect(await restarted.reconcileCreates(() => false)).toEqual([])
    await session.finish()
  })

  test("writes no WAL marker before bind, and prunes legacy markers lacking tabId or bootId without closing tabs", async () => {
    const session = TabCleanup.startCreate("about:blank")
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
    // Chrome never returned a tabId to the dead worker; a later ordinary background about:blank must survive.
    const userBg = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const legacyTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await stub.chrome.storage.local.set({
      tabCleanupCreating: [
        { id: "legacy-no-tab", bootId: "any", url: "about:blank", after: 0, at: Date.now() },
        { id: "legacy-no-boot", tabId: legacyTab, url: "about:blank", at: Date.now() },
      ],
    })
    const restarted = (await import(`../src/background/tab-cleanup?unconfirmed=${Date.now()}-${Math.random()}`)) as typeof TabCleanup
    expect(await restarted.reconcileCreates(() => false)).toEqual([])
    expect(open(userBg)).toBe(true)
    expect(open(legacyTab)).toBe(true)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
    await session.finish()
  })

  test("prunes same-boot legacy markers with contradictory after watermarks without closing their tabs", async () => {
    // Ensure the current bootId is initialized in session storage.
    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    const bootId = (await stub.chrome.storage.session.get("tabCleanupSession")).tabCleanupSession as string
    expect(typeof bootId).toBe("string")

    const equalTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const olderTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const badAfterTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await stub.chrome.storage.local.set({
      tabCleanupCreating: [
        { id: "legacy-after-eq", bootId, tabId: equalTab, after: equalTab, url: "about:blank" },
        { id: "legacy-after-gt", bootId, tabId: olderTab, after: olderTab + 1, url: "about:blank" },
        { id: "legacy-after-bad", bootId, tabId: badAfterTab, after: "0", url: "about:blank" },
      ],
    })
    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    expect(open(equalTab)).toBe(true)
    expect(open(olderTab)).toBe(true)
    expect(open(badAfterTab)).toBe(true)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()

    // A consistent legacy marker (tabId > after) still closes its orphan alongside pruning a contradictory sibling.
    const newerTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await stub.chrome.storage.local.set({
      tabCleanupCreating: [
        { id: "legacy-after-eq-2", bootId, tabId: equalTab, after: equalTab, url: "about:blank" },
        { id: "legacy-after-ok", bootId, tabId: newerTab, after: newerTab - 1, url: "about:blank" },
      ],
    })
    expect((await TabCleanup.reconcileCreates(() => false)).map((t) => t.tabId)).toEqual([newerTab])
    expect(open(equalTab)).toBe(true)
    expect(open(newerTab)).toBe(false)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })

  test("does not prune markers when reconcile's tab query fails", async () => {
    const lost = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await abandonCreate(lost)

    const query = stub.chrome.tabs.query
    stub.chrome.tabs.query = async () => {
      throw new Error("transient query error")
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(lost)).toBe(true)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabs.query = query
    }

    expect((await TabCleanup.reconcileCreates(() => false)).map((t) => t.tabId)).toEqual([lost])
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })

  test("closes untracked keepOpen and unset-URL about:blank orphans, spares tracked keepOpen and user tabs, and prunes prior-boot markers", async () => {
    const trackedKeep = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    TabCleanup.track(trackedKeep, { keepOpen: true })
    const s1 = TabCleanup.startCreate("about:blank", { keepOpen: true })
    const s2 = TabCleanup.startCreate("about:blank", { keepOpen: false })
    const keepOrphan = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const unsetOrphan = (await stub.chrome.tabs.create({ windowId: window, url: "", active: false })).id
    await s1.bind(keepOrphan)
    await s2.bind(unsetOrphan)
    const userPinned = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await stub.chrome.tabs.update(userPinned, { pinned: true })
    const userActive = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: true })).id
    const priorBootTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const existing = ((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating ?? []) as unknown[]
    await stub.chrome.storage.local.set({
      tabCleanupCreating: [
        ...existing,
        { id: "prior-boot", bootId: "other-boot", url: "about:blank", tabId: priorBootTab },
      ],
    })
    for (let i = 0; i < 5; i++) await settle()

    const restarted = (await import(`../src/background/tab-cleanup?keepopen=${Date.now()}-${Math.random()}`)) as typeof TabCleanup
    const closed = await restarted.reconcileCreates(() => false)
    expect(closed.map((tab) => tab.tabId)).toEqual([keepOrphan, unsetOrphan])
    expect(open(trackedKeep)).toBe(true)
    expect(open(userPinned)).toBe(true)
    expect(open(userActive)).toBe(true)
    expect(open(priorBootTab)).toBe(true)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
    await s1.finish()
    await s2.finish()
  })

  test("retains a create marker when closing the orphan fails transiently", async () => {
    const lost = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await abandonCreate(lost)
    const remove = stub.chrome.tabs.remove
    stub.chrome.tabs.remove = async () => {
      throw new Error("Tabs cannot be edited right now")
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(lost)).toBe(true)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabs.remove = remove
    }
    expect((await TabCleanup.reconcileCreates(() => false)).map((tab) => tab.tabId)).toEqual([lost])
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })

  test("rechecks live state and isCurrent before removing each WAL orphan after a slow preceding close", async () => {
    const makeOrphan = async () => {
      const id = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
      await abandonCreate(id)
      return id
    }
    const first = await makeOrphan()
    const activated = await makeOrphan()
    const lent = await makeOrphan()
    const attachedLate = await makeOrphan()
    const afterDisconnect = await makeOrphan()
    const attached = new Set<number>()
    let current = true
    const remove = stub.chrome.tabs.remove
    stub.chrome.tabs.remove = async (ids) => {
      const list = Array.isArray(ids) ? ids : [ids]
      if (list.includes(first)) {
        await stub.chrome.tabs.update(activated, { active: true })
        TabCleanup.forget(lent)
        attached.add(attachedLate)
      }
      return remove(ids)
    }
    try {
      const closed = await TabCleanup.reconcileCreates((id) => attached.has(id), {
        isCurrent: () => current,
      })
      expect(closed.map((t) => t.tabId)).toEqual([first, afterDisconnect])
      expect(open(activated)).toBe(true)
      expect(open(lent)).toBe(true)
      expect(open(attachedLate)).toBe(true)
    } finally {
      stub.chrome.tabs.remove = remove
    }

    // Disconnecting mid-reconcile keeps remaining markers for retry without closing their tabs.
    const a = await makeOrphan()
    const b = await makeOrphan()
    stub.chrome.tabs.remove = async (ids) => {
      const list = Array.isArray(ids) ? ids : [ids]
      if (list.includes(a)) current = false
      return remove(ids)
    }
    try {
      const closed = await TabCleanup.reconcileCreates(() => false, { isCurrent: () => current })
      expect(closed.map((t) => t.tabId)).toEqual([a])
      expect(open(b)).toBe(true)
      expect(((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as { tabId: number }[]).map((m) => m.tabId)).toEqual([b])
    } finally {
      stub.chrome.tabs.remove = remove
    }
  })

  test("retains grouped WAL markers when tabGroups.query or tabGroups.get fails transiently", async () => {
    const lost = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const groupId = await stub.chrome.tabs.group({ tabIds: [lost] })
    await stub.chrome.tabGroups.update(groupId, { title: "opencode\u2063" })
    await abandonCreate(lost)

    const realQuery = stub.chrome.tabGroups.query
    stub.chrome.tabGroups.query = async () => {
      throw new Error("tabGroups.query unavailable")
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(lost)).toBe(true)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabGroups.query = realQuery
    }

    const realGet = stub.chrome.tabGroups.get
    stub.chrome.tabGroups.get = async () => {
      throw new Error("tabGroups.get unavailable")
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(lost)).toBe(true)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabGroups.get = realGet
    }

    expect((await TabCleanup.reconcileCreates(() => false)).map((t) => t.tabId)).toEqual([lost])
    expect(open(lost)).toBe(false)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })

  test("does not close a grouped tab when ungroup fails or when it moves into a user group during ungroup", async () => {
    const userAnchor = (await stub.chrome.tabs.create({ windowId: window, url: "https://user.example/", active: false })).id
    const userGroup = await stub.chrome.tabs.group({ tabIds: [userAnchor] })
    await stub.chrome.tabGroups.update(userGroup, { title: "Work" })

    const makeGroupedOrphan = async () => {
      const id = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
      const gid = await stub.chrome.tabs.group({ tabIds: [id] })
      await stub.chrome.tabGroups.update(gid, { title: "opencode\u2063" })
      await abandonCreate(id)
      return { id, gid }
    }

    // 1. Ungroup throws: tab stays open and WAL marker is retained for retry (without yanking out of a user group).
    const failTab = await makeGroupedOrphan()
    const realUngroup = stub.chrome.tabs.ungroup
    stub.chrome.tabs.ungroup = async () => {
      throw new Error("Tabs cannot be edited right now")
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(failTab.id)).toBe(true)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabs.ungroup = realUngroup
    }

    // 2. Concurrent move into a user group during ungroup: tab stays open in the user's group and WAL marker is pruned.
    stub.chrome.tabs.ungroup = async (ids) => {
      await realUngroup(ids)
      await stub.chrome.tabs.group({ tabIds: [failTab.id], groupId: userGroup })
    }
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(failTab.id)).toBe(true)
      expect(stub.state.tabs.get(failTab.id)!.groupId).toBe(userGroup)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
    } finally {
      stub.chrome.tabs.ungroup = realUngroup
    }

    // 3. Ungroup silently leaves the tab in the owned group: tab is not removed and WAL marker is retained.
    const stuck = await makeGroupedOrphan()
    stub.chrome.tabs.ungroup = async () => {}
    try {
      expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
      expect(open(stuck.id)).toBe(true)
      expect(stub.state.tabs.get(stuck.id)!.groupId).toBe(stuck.gid)
      expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating as unknown[]).toHaveLength(1)
    } finally {
      stub.chrome.tabs.ungroup = realUngroup
    }
    expect((await TabCleanup.reconcileCreates(() => false)).map((t) => t.tabId)).toEqual([stuck.id])
  })

  test("restores sound on same-boot WAL tabs adopted by the user, keeping a user-set mute", async () => {
    const makeAdopted = async () => {
      const id = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
      await stub.chrome.tabs.update(id, { muted: true })
      await abandonCreate(id)
      return id
    }
    const activated = await makeAdopted()
    const navigated = await makeAdopted()
    const userMuted = await makeAdopted()
    await stub.chrome.tabs.update(activated, { active: true })
    stub.state.tabs.get(navigated)!.url = "https://user-navigated.example/"
    stub.state.tabs.get(userMuted)!.url = "https://user-muted.example/"
    stub.state.tabs.get(userMuted)!.mutedInfo = { muted: true, reason: "user" }

    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    for (let i = 0; i < 20; i++) await settle()
    expect(stub.state.tabs.get(activated)!.muted).toBe(false)
    expect(stub.state.tabs.get(navigated)!.muted).toBe(false)
    expect(stub.state.tabs.get(userMuted)!.muted).toBe(true)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })

  test("a creation that finished leaves nothing to reconcile, and touchAndFlush persists the updated clock", async () => {
    const session = TabCleanup.startCreate("about:blank")
    const tab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    await session.bind(tab)
    expect(await session.commit()).toBe(true)
    await session.finish()
    expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
    expect(open(tab)).toBe(true)

    const before = Date.now()
    await TabCleanup.touchAndFlush(tab)
    const saved = (await stub.chrome.storage.local.get("tabCleanup")).tabCleanup as Record<string, { touched: number }>
    expect(saved[String(tab)]!.touched).toBeGreaterThanOrEqual(before)
  })

  test("abort rolls back only tracking owned by that create session and spares independently tracked tabs", async () => {
    // 1. Uncommitted session must not untrack or close an independently tracked tab.
    const uncommittedTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    TabCleanup.track(uncommittedTab, { keepOpen: true })
    const uncommitted = TabCleanup.startCreate("about:blank")
    await uncommitted.bind(uncommittedTab)
    await uncommitted.abort()
    expect(open(uncommittedTab)).toBe(true)
    expect(await TabCleanup.isTracked(uncommittedTab)).toBe(true)

    // 2. Session committing over an already-tracked tab must not claim ownership, overwrite keepOpen, or delete it on abort.
    const preTrackedTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    TabCleanup.track(preTrackedTab, { keepOpen: true })
    const overlapping = TabCleanup.startCreate("about:blank", { keepOpen: false })
    await overlapping.bind(preTrackedTab)
    expect(await overlapping.commit()).toBe(true)
    await overlapping.abort()
    expect(open(preTrackedTab)).toBe(true)
    expect(await TabCleanup.isTracked(preTrackedTab)).toBe(true)
    const savedAfterOverlap = (await stub.chrome.storage.local.get("tabCleanup")).tabCleanup as Record<string, { keepOpen?: boolean }>
    expect(savedAfterOverlap[String(preTrackedTab)]?.keepOpen).toBe(true)

    // 3. Independent track() replacing a session's committed entry keeps the tab tracked and open on abort.
    const replacedTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const replaced = TabCleanup.startCreate("about:blank")
    await replaced.bind(replacedTab)
    expect(await replaced.commit()).toBe(true)
    TabCleanup.track(replacedTab)
    await replaced.abort()
    expect(open(replacedTab)).toBe(true)
    expect(await TabCleanup.isTracked(replacedTab)).toBe(true)

    // 4. Session aborting its own committed entry still rolls back tracking and closes the orphan.
    const ownedTab = (await stub.chrome.tabs.create({ windowId: window, url: "about:blank", active: false })).id
    const owned = TabCleanup.startCreate("about:blank")
    await owned.bind(ownedTab)
    expect(await owned.commit()).toBe(true)
    await owned.abort()
    expect(open(ownedTab)).toBe(false)
    expect(await TabCleanup.isTracked(ownedTab)).toBe(false)
    expect((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating).toBeUndefined()
  })
})
