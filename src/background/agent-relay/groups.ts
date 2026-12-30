export * as AgentGroups from "./groups"
import {
  AGENT_GROUPING_KEY,
  AGENT_GROUP_COLLAPSE_KEY,
  LABS_GROUPS_AT_END_KEY,
  agentGroupCollapse,
  agentGrouping,
  labToggle,
  type AgentGroupCollapse,
  type AgentGrouping,
} from "../../shared/protocol"
import { reconcileGroups, type ObservedTab } from "../reconcile"
import { serialQueue } from "../serial"

// Agent tab groups stay out of the way: at the start of the tab strip, right after pinned tabs (the top of a
// vertical strip), or at its end with the Labs feature "Agent tab groups at the end" on, and
// collapsed from the moment they exist, expanded only when the user needs
// them. Chrome expands a group by itself when one of its tabs becomes active (the agent focuses a tab, or the
// user picks it), and collapsing a group that holds the active tab would switch the user to another tab, so a
// group collapses as soon as its window's active tab is elsewhere. `expandTab` opens one when an agent hands a step
// to the user or wakes a frozen tab to evict foreign frames.
//
// Which groups agents get is the status page's "Grouping" setting (`mode`): one shared group for every agent's tabs
// (the default), one per agent session, or none. agent-relay.ts makes and names the groups; this module only keeps
// them out of the way.
//
// The status page's "Collapse agent groups" setting (`collapseMode`) turns the folding off: with "off" browse never
// collapses or re-expands a group by itself, and each group keeps whatever collapsed state the user gave it. A handoff
// (or eviction hold) still opens the group holding its tab; afterwards the group stays as it is. Placement,
// titles, colours and membership don't change.

/** chrome.storage.session: owned group ids for the current browser boot (group ids don't survive a restart). */
const STORAGE_KEY = "agentGroups"
const groups = new Set<number>()
let restored: Promise<void> | undefined
let generation = 0
const writeSerially = serialQueue()
/** Per-group collapse/expand transition chains so concurrent applyGroup calls cannot interleave. */
const transitions = new Map<number, Promise<void>>()
/** Tabs that keep their group open, for example while a handoff waits for the user or eviction runs. */
const keepers: ((tabId: number) => boolean)[] = []

/** The setting: "shared" (one group for every agent, the default), "session" (one per agent session) or "none". */
export async function mode(): Promise<AgentGrouping> {
  return agentGrouping((await chrome.storage.local.get(AGENT_GROUPING_KEY))[AGENT_GROUPING_KEY])
}

/** The setting: "auto" (browse folds groups away, the default) or "off" (leave each group as the user set it). */
async function collapseMode(): Promise<AgentGroupCollapse> {
  return agentGroupCollapse((await chrome.storage.local.get(AGENT_GROUP_COLLAPSE_KEY))[AGENT_GROUP_COLLAPSE_KEY])
}

export function keepOpenWhile(check: (tabId: number) => boolean) {
  keepers.push(check)
}

/** Registers a group an agent owns, moves it into place in the strip, and collapses it unless the user is on one of its tabs. */
export async function adopt(groupId: number) {
  await restore()
  if (!groups.has(groupId)) {
    groups.add(groupId)
    save()
  }
  const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
  if (group) await keepPlaced(group.windowId)
  await applyGroup(groupId)
}

/** Whether browse Labs puts agent groups at the end of the tab strip. */
async function atEnd(): Promise<boolean> {
  return labToggle((await chrome.storage.local.get(LABS_GROUPS_AT_END_KEY))[LABS_GROUPS_AT_END_KEY]) === "on"
}

/**
 * Moves a window's agent groups to the start of the tab strip, right after pinned tabs (the top of a vertical
 * strip), or to its end when the Labs feature is on, keeping their order among themselves.
 */
async function keepPlaced(windowId: number) {
  const end = await atEnd()
  const tabs = await chrome.tabs.query({ windowId }).catch(() => [] as chrome.tabs.Tab[])
  const pinned = tabs.filter((tab) => tab.pinned).length
  const order: number[] = []
  for (const tab of tabs) if (groups.has(tab.groupId) && !order.includes(tab.groupId)) order.push(tab.groupId)
  if (!order.length) return
  // Already in place: right after the pinned tabs (or last in the strip) come exactly these groups' tabs.
  const agentTabs = tabs.filter((tab) => groups.has(tab.groupId)).length
  const start = end ? tabs.length - agentTabs : pinned
  if (tabs.slice(start, start + agentTabs).every((tab) => groups.has(tab.groupId))) return
  if (end) {
    // Each goes last in turn, so they end up in the order they had.
    for (const groupId of order) await chrome.tabGroups.move(groupId, { index: -1 }).catch(() => undefined)
    return
  }
  let index = pinned
  for (const groupId of order) {
    await chrome.tabGroups.move(groupId, { index }).catch(() => undefined)
    index += tabs.filter((tab) => tab.groupId === groupId).length
  }
}

// A tab opened or moved into the window may land on the wrong side of the agent groups; put them back in place.
const pending = new Map<number, ReturnType<typeof setTimeout>>()
function scheduleKeepPlaced(windowId: number) {
  clearTimeout(pending.get(windowId))
  pending.set(
    windowId,
    setTimeout(() => {
      pending.delete(windowId)
      void restore().then(() => keepPlaced(windowId))
    }, 150),
  )
}

/** Expands the agent group holding a tab, if any (even when collapse mode is "off"). */
export async function expandTab(tabId: number) {
  await restore()
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE && groups.has(tab.groupId))
    await applyGroup(tab.groupId, undefined, tabId)
}

/** Folds the agent group holding a tab back up once it's no longer needed (unless the user is on it). */
export async function settleTab(tabId: number) {
  await restore()
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE && groups.has(tab.groupId))
    await applyGroup(tab.groupId)
}

function applyGroup(groupId: number, collapse?: AgentGroupCollapse, extraHold?: number): Promise<void> {
  const run = (transitions.get(groupId) ?? Promise.resolve()).then(() => applyGroupNow(groupId, collapse, extraHold))
  const settled = run.catch(() => undefined)
  transitions.set(groupId, settled)
  void settled.then(() => {
    if (transitions.get(groupId) === settled) transitions.delete(groupId)
  })
  return run
}

async function applyGroupNow(groupId: number, collapse?: AgentGroupCollapse, extraHold?: number) {
  // Read settings and Chrome state BEFORE snapshotting holds so no await sits between checking keepers and updating.
  const setting = collapse ?? (await collapseMode())
  const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
  if (!group) {
    forget(groupId)
    return
  }
  const tabs = await chrome.tabs.query({ groupId }).catch(() => undefined)
  if (!tabs) {
    // A failed query is not an empty group: never collapse, though an explicit expand hold may still open it.
    if (extraHold !== undefined && group.collapsed)
      await chrome.tabGroups.update(group.id, { collapsed: false }).catch(() => undefined)
    return
  }
  const holdOpen = new Set<number>(extraHold === undefined ? [] : [extraHold])
  const observed: ObservedTab[] = []
  for (const tab of tabs) {
    if (tab.id === undefined) continue
    if (keepers.some((check) => check(tab.id!))) holdOpen.add(tab.id)
    observed.push({ id: tab.id, active: tab.active, pinned: tab.pinned, groupId: tab.groupId })
  }
  for (const effect of reconcileGroups({ collapse: setting, holdOpen }, { groups: [{ id: group.id, collapsed: group.collapsed }], tabs: observed })) {
    if (effect.kind === "setCollapsed")
      await chrome.tabGroups.update(effect.groupId, { collapsed: effect.collapsed }).catch(() => undefined)
  }
}

function forget(groupId: number) {
  if (groups.delete(groupId)) save()
}

function restore() {
  const mine = generation
  restored ??= chrome.storage.session
    .get(STORAGE_KEY)
    .then((stored) => {
      if (mine !== generation) return
      const saved = stored[STORAGE_KEY]
      if (Array.isArray(saved)) for (const id of saved) if (typeof id === "number") groups.add(id)
    })
    .catch(() => undefined)
  return restored
}

function save() {
  const mine = generation
  void writeSerially(async () => {
    await restore()
    if (mine !== generation) return
    await chrome.storage.session.set({ [STORAGE_KEY]: Array.from(groups) })
  }).catch(() => undefined)
}

// The user moved to another tab: fold away every agent group in that window that doesn't hold it. With collapsing
// off, nothing changes: the groups stay however the user left them.
chrome.tabs.onActivated.addListener(({ tabId, windowId }) => {
  void restore().then(async () => {
    const collapse = await collapseMode()
    if (collapse === "off") return
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    for (const groupId of Array.from(groups)) {
      if (tab?.groupId === groupId) continue
      const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
      if (!group) forget(groupId)
      else if (group.windowId === windowId) await applyGroup(groupId)
    }
  })
})
chrome.tabGroups.onRemoved.addListener((group) => forget(group.id))
// Group ids don't survive a browser restart.
chrome.runtime.onStartup.addListener(() => {
  generation += 1
  groups.clear()
  void writeSerially(() => chrome.storage.session.remove(STORAGE_KEY)).catch(() => undefined)
})
chrome.tabs.onCreated.addListener((tab) => {
  if (groups.size && tab.windowId !== undefined) scheduleKeepPlaced(tab.windowId)
})
chrome.tabs.onAttached.addListener((_tabId, info) => {
  if (groups.size) scheduleKeepPlaced(info.newWindowId)
})
// The Labs feature was turned on or off: move the groups that are already open.
chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== "local" || !(LABS_GROUPS_AT_END_KEY in changes)) return
  void restore().then(async () => {
    for (const groupId of Array.from(groups)) {
      const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
      if (group) scheduleKeepPlaced(group.windowId)
    }
  })
})
void restore()
