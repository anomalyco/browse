import { describe, expect, test } from "bun:test"
import type { AgentGroupCollapse } from "../src/shared/protocol"
import {
  isOrphanCreateCandidate,
  reconcileCreateWal,
  reconcileGroups,
  type CreateMarker,
  type CreateWalState,
  type ObservedGroup,
  type ObservedTab,
  type ReconcileEffect,
} from "../src/background/reconcile"

const BOOT = "boot-1"

const tab = (id: number, overrides: Partial<ObservedTab> = {}): ObservedTab => ({
  id,
  url: "about:blank",
  active: false,
  pinned: false,
  groupId: -1,
  ...overrides,
})

const marker = (id: string, tabId: number, overrides: Partial<CreateMarker> = {}): CreateMarker => ({
  id,
  bootId: BOOT,
  tabId,
  url: "about:blank",
  ...overrides,
})

const walState = (overrides: Partial<CreateWalState> = {}): CreateWalState => ({
  bootId: BOOT,
  tabs: [],
  tracked: new Map(),
  attached: new Set<number>(),
  inFlightCreates: new Set<string>(),
  ...overrides,
})

/** Applies emitted effects assuming every close succeeds (so matched WAL markers are pruned too). */
function apply(
  state: CreateWalState,
  groups: readonly ObservedGroup[],
  creates: readonly CreateMarker[],
  effects: readonly ReconcileEffect[],
): { state: CreateWalState; groups: ObservedGroup[]; creates: CreateMarker[] } {
  let tabs = [...state.tabs]
  let nextGroups = groups.map((g) => ({ ...g }))
  const pruned = new Set<string>()
  for (const effect of effects) {
    switch (effect.kind) {
      case "closeOrphanCreate":
        tabs = tabs.filter((t) => t.id !== effect.tabId)
        pruned.add(effect.markerId)
        break
      case "pruneWal":
        for (const id of effect.ids) pruned.add(id)
        break
      case "setCollapsed":
        nextGroups = nextGroups.map((g) => (g.id === effect.groupId ? { ...g, collapsed: effect.collapsed } : g))
        break
    }
  }
  return {
    state: { ...state, tabs },
    groups: nextGroups,
    creates: creates.filter((m) => !pruned.has(m.id)),
  }
}

describe("reconcileCreateWal", () => {
  test("prunes prior-boot markers without closing any tab", () => {
    const effects = reconcileCreateWal(walState({ tabs: [tab(10), tab(11)] }), [
      marker("old", 10, { bootId: "boot-0" }),
      marker("other", 11, { bootId: "" }),
    ])
    expect(effects).toEqual([{ kind: "pruneWal", ids: ["old", "other"] }])
  })

  test("matches exact recorded same-boot tabId only", () => {
    const effects = reconcileCreateWal(walState({ tabs: [tab(9), tab(10), tab(11)] }), [marker("m1", 10)])
    expect(effects).toEqual([{ kind: "closeOrphanCreate", tabId: 10, markerId: "m1" }])
  })

  test("matches about:blank when url is empty or undefined and pendingUrl is missing", () => {
    const effects = reconcileCreateWal(
      walState({
        tabs: [
          tab(10, { url: "", pendingUrl: undefined }),
          tab(11, { url: undefined, pendingUrl: undefined }),
          tab(12, { url: "", pendingUrl: "https://user.example/" }),
        ],
      }),
      [marker("m1", 10), marker("m2", 11), marker("m3", 12)],
    )
    expect(effects).toEqual([
      { kind: "closeOrphanCreate", tabId: 10, markerId: "m1" },
      { kind: "closeOrphanCreate", tabId: 11, markerId: "m2" },
      { kind: "pruneWal", ids: ["m3"] },
    ])
  })

  test("closes untracked markers while sparing tracked tabs (including keepOpen)", () => {
    const effects = reconcileCreateWal(
      walState({
        tracked: new Map([[10, { touched: 1, keepOpen: true }]]),
        tabs: [tab(10), tab(11)],
      }),
      [marker("m1", 11), marker("m2", 10)],
    )
    expect(effects).toEqual([
      { kind: "closeOrphanCreate", tabId: 11, markerId: "m1" },
      { kind: "pruneWal", ids: ["m2"] },
    ])
  })

  test("never closes active, pinned, opener-spawned, foreign-grouped, attached, or navigated tabs", () => {
    const effects = reconcileCreateWal(
      walState({
        tabs: [
          tab(11, { active: true }),
          tab(12, { pinned: true }),
          tab(13, { openerTabId: 1 }),
          tab(14), // attached
          tab(16, { url: "https://other.example/" }),
          tab(17, { groupId: 99 }), // user's group
          tab(18, { groupId: 100 }), // owned group
        ],
        attached: new Set([14]),
        ownedGroupIds: new Set([100]),
      }),
      [
        marker("m11", 11),
        marker("m12", 12),
        marker("m13", 13),
        marker("m14", 14),
        marker("m16", 16),
        marker("m17", 17),
        marker("m18", 18),
      ],
    )
    expect(effects).toEqual([
      { kind: "closeOrphanCreate", tabId: 18, markerId: "m18" },
      { kind: "pruneWal", ids: ["m11", "m12", "m13", "m14", "m16", "m17"] },
    ])
  })

  test("defers grouped WAL markers when ownedGroupIds is undefined and spares tabs with a foreign pendingUrl", () => {
    const effects = reconcileCreateWal(
      walState({
        tabs: [
          tab(10, { groupId: 100 }), // unknown group ownership -> defer
          tab(11, { groupId: -1 }), // ungrouped -> safe to close
          tab(12, { url: "about:blank", pendingUrl: "https://user.example/" }), // navigating away -> prune
        ],
        ownedGroupIds: undefined,
      }),
      [marker("m10", 10), marker("m11", 11), marker("m12", 12)],
    )
    expect(effects).toEqual([
      { kind: "closeOrphanCreate", tabId: 11, markerId: "m11" },
      { kind: "pruneWal", ids: ["m12"] },
    ])
  })

  test("never lets a settled marker claim an in-flight marker's tab or claim a tab twice", () => {
    const effects = reconcileCreateWal(
      walState({
        tabs: [tab(12), tab(13), tab(14)],
        inFlightCreates: new Set(["live"]),
        inFlightTabIds: new Set([13]),
      }),
      [
        marker("live", 12),
        marker("steal-live", 12),
        marker("steal-reserved", 13),
        marker("dup-1", 14),
        marker("dup-2", 14),
      ],
    )
    // "live" is neither matched nor pruned while in flight; neither 12 nor 13 is closed; 14 is closed once.
    expect(effects).toEqual([
      { kind: "closeOrphanCreate", tabId: 14, markerId: "dup-1" },
      { kind: "pruneWal", ids: ["steal-live", "steal-reserved", "dup-2"] },
    ])
  })

  test("isOrphanCreateCandidate rejects tracked and protected tabs and accepts matching untracked ones", () => {
    const ctx = { tracked: new Map([[1, {}]]), isProtected: (id: number) => id === 2 }
    expect(isOrphanCreateCandidate(tab(1), "about:blank", ctx)).toBe(false)
    expect(isOrphanCreateCandidate(tab(2), "about:blank", ctx)).toBe(false)
    expect(isOrphanCreateCandidate(tab(3), "about:blank", ctx)).toBe(true)
    expect(isOrphanCreateCandidate(tab(3, { active: true }), "about:blank", ctx)).toBe(false)
  })
})

describe("reconcileGroups", () => {
  test("holdOpen expands a collapsed group in both auto and off modes, and prevents collapsing", () => {
    for (const collapse of ["auto", "off"] as const) {
      const expand = reconcileGroups(
        { collapse, holdOpen: new Set([10]) },
        { tabs: [tab(10, { groupId: 50 })], groups: [{ id: 50, collapsed: true }] },
      )
      expect(expand).toEqual([{ kind: "setCollapsed", groupId: 50, collapsed: false }])

      const stayOpen = reconcileGroups(
        { collapse, holdOpen: new Set([10]) },
        { tabs: [tab(10, { groupId: 50 })], groups: [{ id: 50, collapsed: false }] },
      )
      expect(stayOpen).toEqual([])
    }
  })

  test("auto collapses once holdOpen clears and no tab is active; off never auto-collapses", () => {
    const auto = reconcileGroups(
      { collapse: "auto", holdOpen: new Set() },
      {
        tabs: [tab(10, { groupId: 50 }), tab(11, { groupId: 51, active: true })],
        groups: [
          { id: 50, collapsed: false },
          { id: 51, collapsed: false },
          { id: 52, collapsed: true },
        ],
      },
    )
    expect(auto).toEqual([{ kind: "setCollapsed", groupId: 50, collapsed: true }])

    const off = reconcileGroups(
      { collapse: "off", holdOpen: new Set() },
      { tabs: [tab(10, { groupId: 50 })], groups: [{ id: 50, collapsed: false }] },
    )
    expect(off).toEqual([])
  })
})

describe("reconcile: idempotence", () => {
  test("re-running reconcileCreateWal and reconcileGroups after applying effects yields []", () => {
    const cases: {
      state: CreateWalState
      groups: ObservedGroup[]
      creates: CreateMarker[]
      collapse: AgentGroupCollapse
      holdOpen: Set<number>
    }[] = [
      {
        state: walState({
          tracked: new Map([
            [1, { touched: 1 }],
            [2, { touched: 1, keepOpen: true }],
          ]),
          tabs: [
            tab(1, { groupId: 100 }),
            tab(2, { groupId: 101 }),
            tab(3, { url: "", groupId: -1 }),
            tab(4, { groupId: 102 }),
          ],
          inFlightCreates: new Set(["live"]),
          ownedGroupIds: new Set([100, 101, 102]),
        }),
        groups: [
          { id: 100, collapsed: false },
          { id: 101, collapsed: true },
          { id: 102, collapsed: false },
        ],
        creates: [
          marker("stale-boot", 4, { bootId: "boot-old" }),
          marker("orphan", 3),
          marker("unmatched", 99),
          marker("live", 4),
        ],
        collapse: "auto",
        holdOpen: new Set([2]),
      },
      {
        state: walState({
          tracked: new Map([[1, { touched: 0 }]]),
          tabs: [tab(1, { groupId: 10 })],
        }),
        groups: [{ id: 10, collapsed: true }],
        creates: [],
        collapse: "off",
        holdOpen: new Set([1]),
      },
    ]
    for (const c of cases) {
      const run = (s: CreateWalState, g: readonly ObservedGroup[], w: readonly CreateMarker[]) => [
        ...reconcileCreateWal(s, w),
        ...reconcileGroups({ collapse: c.collapse, holdOpen: c.holdOpen }, { groups: g, tabs: s.tabs }),
      ]
      const first = run(c.state, c.groups, c.creates)
      expect(first.length).toBeGreaterThan(0)
      const next = apply(c.state, c.groups, c.creates, first)
      expect(run(next.state, next.groups, next.creates)).toEqual([])
    }
  })
})
