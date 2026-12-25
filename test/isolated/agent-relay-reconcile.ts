import { beforeEach, describe, expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// Integration tests for #713 (late tabs.create / socket fence, startup reconcile) and #670 (eviction holdOpen,
// expandTab before restore(), and serialized session-mode grouping). Run by ../isolated.test.ts in its own process.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19912
const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 400 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}

const wal = async () =>
  ((await stub.chrome.storage.local.get("tabCleanupCreating")).tabCleanupCreating ?? []) as { id: string; bootId?: string }[]

const { TabCleanup } = await import("../../src/background/tab-cleanup")
const { AgentGroups } = await import("../../src/background/agent-relay/groups")
const { createRelayCommands } = await import("../../src/background/agent-relay/commands")
const { createRelayGrouping } = await import("../../src/background/agent-relay/grouping")
const { createAgentRelayLog } = await import("../../src/background/agent-relay/log")
const { createAgentRelay } = await import("../../src/background/agent-relay")

function makeCommandHarness(
  overrides: { evictForeignFrames?: (tabId: number) => Promise<number>; isTabClaimed?: (tabId: number) => boolean } = {},
) {
  const replies: Record<string, unknown>[] = []
  const socket = {
    readyState: 1, // WebSocket.OPEN
    send: (data: string) => {
      replies.push(JSON.parse(data) as Record<string, unknown>)
    },
  } as unknown as WebSocket & { readyState: number }
  const ctx = {
    socket: socket as WebSocket | undefined,
    log: createAgentRelayLog(),
    relayTabs: new Set<number>(),
    attachingTabs: new Map<number, number>(),
    badges: new Map(),
    pageStatuses: new Map(),
    cdp: { count: 0, errors: 0 },
    notify: () => {},
    badgesChanged: () => {},
    forget: () => {},
    send: () => true,
    reload: () => {},
  }
  const commands = createRelayCommands(ctx as never, {
    sendCommand: async () => ({}),
    evictForeignFrames: overrides.evictForeignFrames ?? (async () => 0),
    group: async () => 1,
    ungroup: async () => {},
    consumeCanceledUngroup: () => false,
    ...(overrides.isTabClaimed ? { isTabClaimed: overrides.isTabClaimed } : {}),
    netQuiet: { query: async () => ({ armed: false }) } as never,
  })
  return { ctx, socket, replies, commands }
}

beforeEach(async () => {
  stub.state.windows.clear()
  stub.state.tabs.clear()
  stub.state.groups.clear()
  stub.state.focusedWindowId = undefined
  stub.state.lastFocusedWindowId = undefined
  await stub.chrome.storage.local.remove(["tabCleanupCreating", "agentTabsGrouping", "agentTabsGroupCollapse", "agentTabsWindow"])
  await stub.chrome.storage.session.remove(["agentGroups", "agentSessionGroups", "agentWindowId"])
  await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
})

describe("tabs.create late-resolve and socket fence (#713)", () => {
  test("closes a tab resolving after CREATE_BUDGET_MS, clears its WAL marker, and replies with tagged timeout", async () => {
    const { socket, replies, commands } = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    const realNow = performance.now.bind(performance)
    let offset = 0
    let createdId: number | undefined
    performance.now = () => realNow() + offset
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      createdId = tab.id
      offset = 12_001
      return tab
    }
    try {
      await commands.handle(socket, JSON.stringify({ id: 1, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }))
    } finally {
      performance.now = realNow
      stub.chrome.tabs.create = realCreate
    }
    expect(createdId).toBeDefined()
    expect(stub.state.tabs.has(createdId!)).toBe(false)
    expect(await TabCleanup.isTracked(createdId!)).toBe(false)
    expect(await wal()).toEqual([])
    expect(replies[0]).toMatchObject({ id: 1, err: { code: "timeout", ms: 12_000 } })
  })

  test("keeps the WAL marker when closing a late tab fails, and clears it once a later reconcile closes it", async () => {
    const { socket, replies, commands } = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    const realRemove = stub.chrome.tabs.remove
    const realNow = performance.now.bind(performance)
    let offset = 0
    let createdId: number | undefined
    performance.now = () => realNow() + offset
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      createdId = tab.id
      offset = 12_001
      return tab
    }
    stub.chrome.tabs.remove = async () => {
      throw new Error("Tabs cannot be edited right now")
    }
    try {
      await commands.handle(socket, JSON.stringify({ id: 2, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }))
    } finally {
      performance.now = realNow
      stub.chrome.tabs.create = realCreate
      stub.chrome.tabs.remove = realRemove
    }
    expect(createdId).toBeDefined()
    expect(stub.state.tabs.has(createdId!)).toBe(true)
    expect(await TabCleanup.isTracked(createdId!)).toBe(false)
    expect(await wal()).toHaveLength(1)
    expect(replies[0]).toMatchObject({ id: 2, err: { code: "timeout", ms: 12_000 } })

    // The marker is no longer in flight, so reconcileCreates retries and removes both the tab and the marker.
    const closed = await TabCleanup.reconcileCreates(() => false)
    expect(closed.map((t) => t.tabId)).toEqual([createdId!])
    expect(stub.state.tabs.has(createdId!)).toBe(false)
    expect(await wal()).toEqual([])
  })

  test("clears the WAL marker when a late tab is already gone (No tab with id)", async () => {
    const { socket, replies, commands } = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    const realNow = performance.now.bind(performance)
    let offset = 0
    performance.now = () => realNow() + offset
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      stub.state.tabs.delete(tab.id)
      offset = 12_001
      return tab
    }
    try {
      await commands.handle(socket, JSON.stringify({ id: 3, method: "tabs.create", params: { url: "about:blank" } }))
    } finally {
      performance.now = realNow
      stub.chrome.tabs.create = realCreate
    }
    expect(await wal()).toEqual([])
    expect(replies[0]).toMatchObject({ id: 3, err: { code: "timeout", ms: 12_000 } })
  })

  test("closes the tab and drops the reply when ctx.socket is replaced mid-create", async () => {
    const { ctx, socket, replies, commands } = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    let createdId: number | undefined
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      createdId = tab.id
      // Simulate reconnect replacing ctx.socket while the superseded socket still reports OPEN.
      ctx.socket = { readyState: 1, send: () => {} } as unknown as WebSocket
      return tab
    }
    try {
      await commands.handle(socket, JSON.stringify({ id: 4, method: "tabs.create", params: { url: "about:blank" } }))
    } finally {
      stub.chrome.tabs.create = realCreate
    }
    expect(createdId).toBeDefined()
    expect(stub.state.tabs.has(createdId!)).toBe(false)
    expect(await TabCleanup.isTracked(createdId!)).toBe(false)
    expect(await wal()).toEqual([])
    expect(replies).toEqual([])
    const entries = await ctx.log.entries()
    expect(entries.some((e) => e.event === "tabs.create.aborted" && e.reason === "disconnected")).toBe(true)
  })

  test("closes an unreported keepOpen tab when disconnecting during waitUntilLoaded", async () => {
    const { ctx, socket, replies, commands } = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    const realGet = stub.chrome.tabs.get
    let createdId: number | undefined
    let disconnected = false
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      createdId = tab.id
      return Object.assign(tab, { status: "loading" })
    }
    stub.chrome.tabs.get = async (id) => {
      const tab = await realGet(id)
      if (id === createdId && !disconnected) {
        disconnected = true
        socket.readyState = 3 // WebSocket.CLOSED
        ctx.socket = undefined
        return Object.assign(tab, { status: "loading" })
      }
      return tab
    }
    try {
      await commands.handle(socket, JSON.stringify({ id: 5, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }))
    } finally {
      stub.chrome.tabs.create = realCreate
      stub.chrome.tabs.get = realGet
    }
    expect(createdId).toBeDefined()
    expect(stub.state.tabs.has(createdId!)).toBe(false)
    expect(await TabCleanup.isTracked(createdId!)).toBe(false)
    expect(await wal()).toEqual([])
    expect(replies).toEqual([])
  })

  test("closes an unreported keepOpen tab when disconnecting during WAL record or when reply send throws", async () => {
    // 1. Disconnect during session.bind persistence, and transient remove failure retains WAL marker with tabId.
    const h1 = makeCommandHarness()
    const realCreate = stub.chrome.tabs.create
    const realSet = stub.chrome.storage.local.set
    const realRemove = stub.chrome.tabs.remove
    let created1: number | undefined
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      created1 = tab.id
      return tab
    }
    stub.chrome.storage.local.set = async (items) => {
      const res = await realSet(items)
      if (created1 !== undefined && "tabCleanupCreating" in items) {
        h1.socket.readyState = 3
        h1.ctx.socket = undefined
      }
      return res
    }
    stub.chrome.tabs.remove = async () => {
      throw new Error("Tabs cannot be edited right now")
    }
    try {
      await h1.commands.handle(h1.socket, JSON.stringify({ id: 6, method: "tabs.create", params: { url: "https://example.com/", keepOpen: true } }))
    } finally {
      stub.chrome.tabs.create = realCreate
      stub.chrome.storage.local.set = realSet
      stub.chrome.tabs.remove = realRemove
    }
    expect(created1).toBeDefined()
    expect(await TabCleanup.isTracked(created1!)).toBe(false)
    expect(h1.replies).toEqual([])
    expect((await wal()) as { tabId?: number }[]).toMatchObject([{ tabId: created1 }])
    expect((await TabCleanup.reconcileCreates(() => false)).map((t) => t.tabId)).toEqual([created1!])
    expect(await wal()).toEqual([])

    // 2. Reply send throws synchronously after waitUntilLoaded: tab is untracked, closed, and WAL cleared.
    const h2 = makeCommandHarness()
    let created2: number | undefined
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      created2 = tab.id
      return tab
    }
    h2.socket.send = () => {
      throw new Error("socket closed")
    }
    try {
      await h2.commands.handle(h2.socket, JSON.stringify({ id: 7, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }))
    } finally {
      stub.chrome.tabs.create = realCreate
    }
    expect(created2).toBeDefined()
    expect(stub.state.tabs.has(created2!)).toBe(false)
    expect(await TabCleanup.isTracked(created2!)).toBe(false)
    expect(await wal()).toEqual([])
  })

  test("durably persists keepOpen tracking before sending tabs.create success so a crash after send cannot delete it", async () => {
    const { socket, replies, commands } = makeCommandHarness()
    const realSet = stub.chrome.storage.local.set
    let releaseSave!: () => void
    let waitingSave = false
    let snapshotAtSend: Promise<Record<string, unknown>> | undefined
    stub.chrome.storage.local.set = async (items) => {
      if ("tabCleanup" in items && !waitingSave) {
        waitingSave = true
        await new Promise<void>((resolve) => {
          releaseSave = resolve
        })
      }
      return realSet(items)
    }
    const realSend = socket.send.bind(socket)
    socket.send = (data: string) => {
      // storageArea.get clones synchronously before returning its promise, before onSent's session.finish runs.
      snapshotAtSend = stub.chrome.storage.local.get(["tabCleanup", "tabCleanupCreating"])
      realSend(data)
    }
    let handlePromise: Promise<void>
    try {
      handlePromise = commands.handle(
        socket,
        JSON.stringify({ id: 70, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }),
      )
      await until(() => waitingSave)
      // Reply must NOT be sent while tracking persistence is still in flight.
      expect(replies).toEqual([])
      releaseSave()
      await handlePromise
    } finally {
      stub.chrome.storage.local.set = realSet
    }
    const tabId = (replies[0]?.result as { tabId: number }).tabId
    expect(typeof tabId).toBe("number")
    const snapshot = await snapshotAtSend!
    expect((snapshot.tabCleanup as Record<string, { keepOpen?: boolean }>)?.[String(tabId)]?.keepOpen).toBe(true)
    expect((snapshot.tabCleanupCreating as { tabId?: number }[])?.some((m) => m.tabId === tabId)).toBe(true)

    // Simulate a worker crash right after socket.send (before session.finish cleared the WAL marker).
    await stub.chrome.storage.local.set({
      tabCleanup: snapshot.tabCleanup,
      tabCleanupCreating: snapshot.tabCleanupCreating,
    })
    const restarted = (await import(`../../src/background/tab-cleanup?crash=${Date.now()}-${Math.random()}`)) as typeof TabCleanup
    expect(await restarted.reconcileCreates(() => false)).toEqual([])
    expect(stub.state.tabs.has(tabId)).toBe(true)
    expect(await wal()).toEqual([])
  })

  test("aborts tabs.create with an error reply when tracking persistence fails, and without sending if disconnected mid-persist", async () => {
    const realCreate = stub.chrome.tabs.create
    const realSet = stub.chrome.storage.local.set

    // 1. Storage write rejects -> no success reply, tab closed, WAL cleared.
    const h1 = makeCommandHarness()
    let created1: number | undefined
    let failOnce = true
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      created1 = tab.id
      return tab
    }
    stub.chrome.storage.local.set = async (items) => {
      if ("tabCleanup" in items && failOnce) {
        failOnce = false
        throw new Error("quota exceeded")
      }
      return realSet(items)
    }
    try {
      await h1.commands.handle(
        h1.socket,
        JSON.stringify({ id: 71, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }),
      )
    } finally {
      stub.chrome.tabs.create = realCreate
      stub.chrome.storage.local.set = realSet
    }
    expect(created1).toBeDefined()
    expect(stub.state.tabs.has(created1!)).toBe(false)
    expect(await TabCleanup.isTracked(created1!)).toBe(false)
    expect(await wal()).toEqual([])
    expect(h1.replies[0]).toMatchObject({ id: 71 })
    expect(h1.replies[0]?.result).toBeUndefined()
    expect(typeof h1.replies[0]?.error).toBe("string")

    // 2. Disconnect while beforeSend persists tracking -> no reply, tab closed, untracked, WAL cleared.
    const h2 = makeCommandHarness()
    let created2: number | undefined
    let dropped = false
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      created2 = tab.id
      return tab
    }
    stub.chrome.storage.local.set = async (items) => {
      const res = await realSet(items)
      if ("tabCleanup" in items && created2 !== undefined && !dropped) {
        dropped = true
        h2.socket.readyState = 3
        h2.ctx.socket = undefined
      }
      return res
    }
    try {
      await h2.commands.handle(
        h2.socket,
        JSON.stringify({ id: 72, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }),
      )
    } finally {
      stub.chrome.tabs.create = realCreate
      stub.chrome.storage.local.set = realSet
    }
    expect(created2).toBeDefined()
    expect(stub.state.tabs.has(created2!)).toBe(false)
    expect(await TabCleanup.isTracked(created2!)).toBe(false)
    expect(await wal()).toEqual([])
    expect(h2.replies).toEqual([])
  })

  test("abortCreate spares tabs activated, navigated, or mid-lend during load, and beforeSend preserves explicit claims", async () => {
    const realCreate = stub.chrome.tabs.create
    const realGet = stub.chrome.tabs.get

    const runAbort = async (
      id: number,
      adopt: (tabId: number) => void,
      isTabClaimed?: (tabId: number) => boolean,
    ) => {
      const { ctx, socket, replies, commands } = makeCommandHarness({ isTabClaimed })
      let createdId: number | undefined
      let triggered = false
      stub.chrome.tabs.create = async (options) => {
        const tab = await realCreate(options)
        createdId = tab.id
        return Object.assign(tab, { status: "loading" })
      }
      stub.chrome.tabs.get = async (tabId) => {
        const tab = await realGet(tabId)
        if (tabId === createdId && !triggered) {
          triggered = true
          adopt(tabId)
          socket.readyState = 3
          ctx.socket = undefined
          return Object.assign(await realGet(tabId), { status: "loading" })
        }
        return tab
      }
      try {
        await commands.handle(socket, JSON.stringify({ id, method: "tabs.create", params: { url: "about:blank" } }))
      } finally {
        stub.chrome.tabs.create = realCreate
        stub.chrome.tabs.get = realGet
      }
      expect(replies).toEqual([])
      expect(stub.state.tabs.has(createdId!)).toBe(true)
      expect(await wal()).toEqual([])
      return createdId!
    }

    // Activated, navigated (url), navigating (pendingUrl), and mid-lend (isTabClaimed).
    await runAbort(73, (id) => {
      stub.state.tabs.get(id)!.active = true
    })
    await runAbort(74, (id) => {
      stub.state.tabs.get(id)!.url = "https://user-navigated.example/"
    })
    await runAbort(75, (id) => {
      stub.state.tabs.get(id)!.pendingUrl = "https://user-pending.example/"
    })
    const lending = new Set<number>()
    await runAbort(
      76,
      (id) => {
        lending.add(id)
      },
      (id) => lending.has(id),
    )

    // Explicit claim via forget() before beforeSend must not be cleared, even if socket.send then throws.
    const h = makeCommandHarness()
    let claimedId: number | undefined
    stub.chrome.tabs.create = async (options) => {
      const tab = await realCreate(options)
      claimedId = tab.id
      TabCleanup.forget(tab.id)
      return tab
    }
    h.socket.send = () => {
      throw new Error("socket closed")
    }
    try {
      await h.commands.handle(
        h.socket,
        JSON.stringify({ id: 77, method: "tabs.create", params: { url: "about:blank", keepOpen: true } }),
      )
    } finally {
      stub.chrome.tabs.create = realCreate
    }
    expect(claimedId).toBeDefined()
    expect(TabCleanup.isClaimed(claimedId!)).toBe(true)
    expect(await TabCleanup.isTracked(claimedId!)).toBe(false)
    expect(stub.state.tabs.has(claimedId!)).toBe(true)
    expect(await wal()).toEqual([])
  })

  test("with muteTabs on, adopted or pre-claimed tabs preserved during tabs.create do not stay extension-muted", async () => {
    const realCreate = stub.chrome.tabs.create
    const realGet = stub.chrome.tabs.get
    const realUpdate = stub.chrome.tabs.update
    await stub.chrome.storage.local.set({ muteTabs: "on" })

    const runAbort = async (id: number, adopt: (tabId: number) => void) => {
      const { ctx, socket, commands } = makeCommandHarness()
      let createdId: number | undefined
      let triggered = false
      stub.chrome.tabs.create = async (options) => {
        const tab = await realCreate(options)
        createdId = tab.id
        return Object.assign(tab, { status: "loading" })
      }
      stub.chrome.tabs.get = async (tabId) => {
        const tab = await realGet(tabId)
        if (tabId === createdId && !triggered) {
          triggered = true
          adopt(tabId)
          socket.readyState = 3
          ctx.socket = undefined
          return Object.assign(await realGet(tabId), { status: "loading" })
        }
        return tab
      }
      try {
        await commands.handle(socket, JSON.stringify({ id, method: "tabs.create", params: { url: "about:blank" } }))
      } finally {
        stub.chrome.tabs.create = realCreate
        stub.chrome.tabs.get = realGet
      }
      return createdId!
    }

    try {
      // Activated and navigated tabs preserved by abortCreate are unmuted.
      const activated = await runAbort(81, (id) => {
        stub.state.tabs.get(id)!.active = true
      })
      expect(stub.state.tabs.get(activated)!.muted).toBe(false)

      const navigated = await runAbort(82, (id) => {
        stub.state.tabs.get(id)!.url = "https://user-navigated.example/"
      })
      expect(stub.state.tabs.get(navigated)!.muted).toBe(false)

      // A user-set mute on an adopted tab stays theirs.
      const userMuted = await runAbort(83, (id) => {
        const tab = stub.state.tabs.get(id)!
        tab.active = true
        tab.muted = true
        tab.mutedInfo = { muted: true, reason: "user" }
      })
      expect(stub.state.tabs.get(userMuted)!.muted).toBe(true)

      // An initial mute still in flight when abortCreate preserves an adopted tab is undone once it settles.
      let releaseMute!: () => void
      let held = false
      stub.chrome.tabs.update = async (tabId, change) => {
        if (change.muted === true && !held) {
          held = true
          await new Promise<void>((resolve) => {
            releaseMute = resolve
          })
        }
        return realUpdate(tabId, change)
      }
      let delayedId: number
      try {
        delayedId = await runAbort(84, (id) => {
          stub.state.tabs.get(id)!.active = true
        })
        expect(held).toBe(true)
        releaseMute()
        await until(() => stub.state.tabs.get(delayedId)!.muted === false && stub.state.tabs.get(delayedId)!.mutedInfo?.muted === false)
      } finally {
        stub.chrome.tabs.update = realUpdate
      }

      // A failed abort close with a pending initial mute must still undo it if the user activates (even switching
      // away afterward) or navigates the tab and reconcileCreates prunes the WAL marker before the mute lands.
      const realRemove = stub.chrome.tabs.remove
      const failedAbortCases: [number, (id: number) => void, (id: number) => void][] = [
        [
          87,
          (id) => {
            stub.state.tabs.get(id)!.active = true
          },
          (id) => {
            stub.state.tabs.get(id)!.active = false
          },
        ],
        [
          88,
          (id) => {
            stub.state.tabs.get(id)!.url = "https://user-after-fail.example/"
          },
          () => {},
        ],
      ]
      for (const [reqId, adopt, afterPrune] of failedAbortCases) {
        let releaseFailedMute!: () => void
        let heldFailed = false
        let muteApplied = false
        stub.chrome.tabs.update = async (tabId, change) => {
          if (change.muted === true && !heldFailed) {
            heldFailed = true
            await new Promise<void>((resolve) => {
              releaseFailedMute = resolve
            })
            const res = await realUpdate(tabId, change)
            muteApplied = true
            return res
          }
          return realUpdate(tabId, change)
        }
        stub.chrome.tabs.remove = async () => {
          throw new Error("Tabs cannot be edited right now")
        }
        try {
          const abandonedId = await runAbort(reqId, () => {})
          expect(heldFailed).toBe(true)
          expect(stub.state.tabs.has(abandonedId)).toBe(true)
          expect((await wal()) as { tabId?: number }[]).toMatchObject([{ tabId: abandonedId }])
          adopt(abandonedId)
          expect(await TabCleanup.reconcileCreates(() => false)).toEqual([])
          expect(await wal()).toEqual([])
          expect(stub.state.tabs.get(abandonedId)!.mutedInfo).toBeUndefined()
          afterPrune(abandonedId)
          releaseFailedMute()
          await until(
            () =>
              muteApplied &&
              stub.state.tabs.get(abandonedId)!.muted === false &&
              stub.state.tabs.get(abandonedId)!.mutedInfo?.muted === false,
          )
        } finally {
          stub.chrome.tabs.update = realUpdate
          stub.chrome.tabs.remove = realRemove
        }
      }

      // Claimed via forget() before tracking commits (both before tabs.update and during load after tabs.update).
      const h1 = makeCommandHarness()
      let preClaimed: number | undefined
      stub.chrome.tabs.create = async (options) => {
        const tab = await realCreate(options)
        preClaimed = tab.id
        TabCleanup.forget(tab.id)
        return tab
      }
      try {
        await h1.commands.handle(h1.socket, JSON.stringify({ id: 85, method: "tabs.create", params: { url: "about:blank" } }))
      } finally {
        stub.chrome.tabs.create = realCreate
      }
      await settle()
      expect(stub.state.tabs.get(preClaimed!)!.muted).toBe(false)

      const h2 = makeCommandHarness()
      let midClaimed: number | undefined
      let claimedOnce = false
      stub.chrome.tabs.create = async (options) => {
        const tab = await realCreate(options)
        midClaimed = tab.id
        return Object.assign(tab, { status: "loading" })
      }
      stub.chrome.tabs.get = async (tabId) => {
        const tab = await realGet(tabId)
        if (tabId === midClaimed && !claimedOnce) {
          claimedOnce = true
          expect(tab.mutedInfo?.muted).toBe(true)
          TabCleanup.forget(tabId)
        }
        return Object.assign(tab, { status: "complete" })
      }
      try {
        await h2.commands.handle(h2.socket, JSON.stringify({ id: 86, method: "tabs.create", params: { url: "about:blank" } }))
      } finally {
        stub.chrome.tabs.create = realCreate
        stub.chrome.tabs.get = realGet
      }
      await until(() => stub.state.tabs.get(midClaimed!)!.muted === false)
    } finally {
      await stub.chrome.storage.local.remove("muteTabs")
    }
  })

  test("tracks in-flight debugger.attach in ctx.attachingTabs with reference counting until settled", async () => {
    const win = [...stub.state.windows.values()][0]!
    const agent = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/", active: false })
    const { ctx, socket, commands } = makeCommandHarness()
    const debuggerApi = (stub.chrome as unknown as { debugger: { attach: (target: unknown, version: string) => Promise<void> } }).debugger
    const realAttach = debuggerApi.attach
    let releaseAttach!: () => void
    let entered = false
    debuggerApi.attach = async () => {
      entered = true
      await new Promise<void>((resolve) => {
        releaseAttach = resolve
      })
    }
    try {
      const p1 = commands.handle(socket, JSON.stringify({ id: 8, method: "debugger.attach", params: { tabId: agent.id } }))
      const p2 = commands.handle(socket, JSON.stringify({ id: 9, method: "debugger.attach", params: { tabId: agent.id } }))
      await until(() => entered)
      expect(ctx.relayTabs.has(agent.id)).toBe(false)
      expect(ctx.attachingTabs.get(agent.id)).toBe(2)
      releaseAttach()
      await Promise.all([p1, p2])
      expect(ctx.attachingTabs.has(agent.id)).toBe(false)
      expect(ctx.relayTabs.has(agent.id)).toBe(true)
    } finally {
      debuggerApi.attach = realAttach
    }
  })

  test("does not close an unattached tracked tab on worker startup or after authenticating without a sync barrier", async () => {
    const win = [...stub.state.windows.values()][0]!
    const trackedTab = await stub.chrome.tabs.create({ windowId: win.id, url: "https://agent.example/", active: false })
    TabCleanup.track(trackedTab.id)
    await settle()

    // No relay reachable: worker starts, runs reconcileCreates, and stays offline.
    class ClosedSocket {
      static readonly CONNECTING = 0
      static readonly OPEN = 1
      static readonly CLOSING = 2
      static readonly CLOSED = 3
      readyState = 3
      onopen: (() => void) | null = null
      onmessage: (() => void) | null = null
      onclose: ((e: unknown) => void) | null = null
      constructor(readonly url: string) {
        queueMicrotask(() => this.onclose?.({ code: 1006, reason: "", wasClean: false }))
      }
      send() {}
      close() {}
    }
    globalThis.WebSocket = ClosedSocket as unknown as typeof WebSocket
    await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
    const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
    await until(async () => (await relay.diagnostics()).includes("worker.start"))
    expect(stub.state.tabs.has(trackedTab.id)).toBe(true)
    expect(await TabCleanup.isTracked(trackedTab.id)).toBe(true)

    // Authenticating must not schedule an unconditional synced:true cleanup timer in protocol v3 (no sync barrier).
    const realSetTimeout = globalThis.setTimeout
    const realClearTimeout = globalThis.clearTimeout
    const liveTimers = new Map<unknown, { fn: () => void; ms: number }>()
    globalThis.setTimeout = ((fn: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
      const handle = realSetTimeout(
        () => {
          liveTimers.delete(handle)
          fn(...args)
        },
        ms,
      )
      if (typeof ms === "number" && ms >= 5_000) liveTimers.set(handle, { fn: () => fn(...args), ms })
      return handle
    }) as typeof setTimeout
    globalThis.clearTimeout = ((handle?: ReturnType<typeof setTimeout>) => {
      liveTimers.delete(handle)
      return realClearTimeout(handle)
    }) as typeof clearTimeout
    try {
      installFakeRelaySocket({ port: PORT, token: TOKEN })
      relay.reconnect()
      await until(() => relay.state().status === "connected")
      await settle()
      // Fire any long-lived timer that stayed armed after authenticating; none may close the unattached tab.
      for (const [handle, entry] of Array.from(liveTimers)) {
        realClearTimeout(handle as ReturnType<typeof setTimeout>)
        liveTimers.delete(handle)
        entry.fn()
      }
      for (let i = 0; i < 10; i++) await settle()
    } finally {
      globalThis.setTimeout = realSetTimeout
      globalThis.clearTimeout = realClearTimeout
    }
    expect(stub.state.tabs.has(trackedTab.id)).toBe(true)
    expect(await TabCleanup.isTracked(trackedTab.id)).toBe(true)
  })
})

describe("group collapse and eviction holdOpen (#670)", () => {
  test("debugger.attach { evict: true } expands a collapsed group, holds it across onActivated, and settles after", async () => {
    const win = [...stub.state.windows.values()][0]!
    const userTab = [...stub.state.tabs.values()][0]!
    const agent = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/", active: false })
    const groupId = await stub.chrome.tabs.group({ tabIds: [agent.id] })
    await AgentGroups.adopt(groupId)
    expect(stub.state.groups.get(groupId)!.collapsed).toBe(true)

    let releaseEvict!: () => void
    let sawExpandedDuringEvict = false
    let enteredEvict = false
    const { socket, replies, commands } = makeCommandHarness({
      evictForeignFrames: async () => {
        enteredEvict = true
        sawExpandedDuringEvict = stub.state.groups.get(groupId)!.collapsed === false
        await new Promise<void>((resolve) => {
          releaseEvict = resolve
        })
        return 2
      },
    })

    const attach = commands.handle(socket, JSON.stringify({ id: 10, method: "debugger.attach", params: { tabId: agent.id, evict: true } }))
    await until(() => enteredEvict)
    expect(sawExpandedDuringEvict).toBe(true)

    // Switching to the user's tab while eviction is in flight must not fold the group back up.
    event("tabs.onActivated").emit({ tabId: userTab.id, windowId: win.id })
    for (let i = 0; i < 10; i++) await settle()
    expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)

    releaseEvict()
    await attach
    expect(replies[0]).toEqual({ id: 10, result: { evicted: 2 } })
    await until(() => stub.state.groups.get(groupId)!.collapsed === true)
  })

  test("concurrent evictions on one tab are reference-counted so the first finishing does not drop the hold", async () => {
    const win = [...stub.state.windows.values()][0]!
    const userTab = [...stub.state.tabs.values()][0]!
    const agent = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/", active: false })
    const groupId = await stub.chrome.tabs.group({ tabIds: [agent.id] })
    await AgentGroups.adopt(groupId)
    expect(stub.state.groups.get(groupId)!.collapsed).toBe(true)

    const releases: (() => void)[] = []
    const { socket, commands } = makeCommandHarness({
      evictForeignFrames: async () => {
        await new Promise<void>((resolve) => releases.push(resolve))
        return 1
      },
    })

    const first = commands.handle(socket, JSON.stringify({ id: 20, method: "debugger.attach", params: { tabId: agent.id, evict: true } }))
    const second = commands.handle(socket, JSON.stringify({ id: 21, method: "debugger.attach", params: { tabId: agent.id, evict: true } }))
    await until(() => releases.length === 2)
    expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)

    // Finish the first eviction; the second is still running so the group must stay expanded.
    releases[0]!()
    await first
    event("tabs.onActivated").emit({ tabId: userTab.id, windowId: win.id })
    for (let i = 0; i < 10; i++) await settle()
    expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)

    // Finish the second eviction; now the group settles back to collapsed.
    releases[1]!()
    await second
    await until(() => stub.state.groups.get(groupId)!.collapsed === true)
  })

  test("applyGroup does not collapse when a hold starts during settings read or when tabs.query fails", async () => {
    const win = [...stub.state.windows.values()][0]!
    const agent = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/", active: false })
    const groupId = await stub.chrome.tabs.group({ tabIds: [agent.id] })
    await AgentGroups.adopt(groupId)
    await stub.chrome.tabGroups.update(groupId, { collapsed: false })

    let held = false
    AgentGroups.keepOpenWhile((id) => id === agent.id && held)

    // 1. Hold starts while collapseMode() awaits chrome.storage.local.get.
    const realGet = stub.chrome.storage.local.get
    let releaseSetting!: () => void
    let waitingSetting = false
    stub.chrome.storage.local.get = async (keys) => {
      if (keys === "agentTabsGroupCollapse") {
        waitingSetting = true
        await new Promise<void>((resolve) => {
          releaseSetting = resolve
        })
      }
      return realGet(keys)
    }
    try {
      const settling = AgentGroups.settleTab(agent.id)
      await until(() => waitingSetting)
      held = true
      releaseSetting()
      await settling
      expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)
    } finally {
      stub.chrome.storage.local.get = realGet
      held = false
    }

    // 2. Failed tabs.query must not be treated as an empty group (must not collapse).
    const realQuery = stub.chrome.tabs.query
    stub.chrome.tabs.query = async () => {
      throw new Error("tabs.query failed")
    }
    try {
      await AgentGroups.settleTab(agent.id)
      expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)
    } finally {
      stub.chrome.tabs.query = realQuery
    }
  })

  test("expandTab waits for restore() before checking owned groups", async () => {
    const win = [...stub.state.windows.values()][0]!
    const agent = await stub.chrome.tabs.create({ windowId: win.id, url: "https://example.com/", active: false })
    const groupId = await stub.chrome.tabs.group({ tabIds: [agent.id] })
    await stub.chrome.tabGroups.update(groupId, { collapsed: true })
    await stub.chrome.storage.session.set({ agentGroups: [groupId] })

    const realGet = stub.chrome.storage.session.get
    let releaseGet!: () => void
    const gate = new Promise<void>((resolve) => {
      releaseGet = resolve
    })
    stub.chrome.storage.session.get = async (keys) => {
      if (keys === "agentGroups") await gate
      return realGet(keys)
    }
    try {
      const fresh = (await import(`../../src/background/agent-relay/groups?fresh=${Date.now()}`)) as typeof AgentGroups
      const expanding = fresh.expandTab(agent.id)
      await settle()
      expect(stub.state.groups.get(groupId)!.collapsed).toBe(true)
      releaseGet()
      await expanding
      expect(stub.state.groups.get(groupId)!.collapsed).toBe(false)
    } finally {
      stub.chrome.storage.session.get = realGet
    }
  })

  test("concurrent session-mode tabs.group calls share one group", async () => {
    await stub.chrome.storage.local.set({ agentTabsGrouping: "session" })
    const win = [...stub.state.windows.values()][0]!
    const a = await stub.chrome.tabs.create({ windowId: win.id, url: "https://a.example/", active: false })
    const b = await stub.chrome.tabs.create({ windowId: win.id, url: "https://b.example/", active: false })
    const socket = {} as WebSocket
    const grouping = createRelayGrouping({ socket, log: createAgentRelayLog(), relayTabs: new Set(), reloading: false } as never)
    const [ga, gb] = await Promise.all([grouping.group(a.id, "same", socket), grouping.group(b.id, "same", socket)])
    expect(ga).toBe(gb)
    expect(stub.state.groups.size).toBe(1)
  })
})
