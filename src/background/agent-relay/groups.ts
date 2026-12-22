export * as AgentGroups from "./groups"
import { AGENT_GROUPING_KEY, AGENT_GROUP_COLLAPSE_KEY, agentGroupCollapse, agentGrouping, type AgentGrouping } from "../../shared/protocol"

// Agent tab groups stay out of the way: at the start of the tab strip, right after pinned tabs (the top of a
// vertical strip), and
// collapsed from the moment they exist, expanded only when the user needs
// them. Chrome expands a group by itself when one of its tabs becomes active (the agent focuses a tab, or the
// user picks it), and collapsing a group that holds the active tab would switch the user to another tab, so a
// group collapses as soon as its window's active tab is elsewhere. `expand` opens one when an agent hands a step
// to the user.
//
// Which groups agents get is the status page's "Grouping" setting (`mode`): one shared group for every agent's tabs
// (the default), one per agent session, or none. agent-relay.ts makes and names the groups; this module only keeps
// them out of the way.
//
// The status page's "Collapse agent groups" setting (`collapseMode`) turns the folding off: with "off" browse never
// collapses or re-expands a group by itself, and each group keeps whatever collapsed state the user gave it. A handoff
// still opens the group holding its tab so the user can find it; afterwards the group stays as it is. Placement,
// titles, colours and membership don't change.

const STORAGE_KEY = "agentGroups"
const groups = new Set<number>()
let restored: Promise<void> | undefined
/** Tabs that keep their group open, for example while a handoff waits for the user. */
const keepers: ((tabId: number) => boolean)[] = []

/** The setting: "shared" (one group for every agent, the default), "session" (one per agent session) or "none". */
export async function mode(): Promise<AgentGrouping> {
  return agentGrouping((await chrome.storage.local.get(AGENT_GROUPING_KEY))[AGENT_GROUPING_KEY])
}

/** The setting: "auto" (browse folds groups away, the default) or "off" (leave each group as the user set it). */
async function collapseMode() {
  return agentGroupCollapse((await chrome.storage.local.get(AGENT_GROUP_COLLAPSE_KEY))[AGENT_GROUP_COLLAPSE_KEY])
}

export function keepOpenWhile(check: (tabId: number) => boolean) {
  keepers.push(check)
}

async function needed(groupId: number) {
  if (!keepers.length) return false
  const tabs = await chrome.tabs.query({ groupId }).catch(() => [])
  return tabs.some((tab) => tab.id !== undefined && keepers.some((check) => check(tab.id!)))
}

/** Registers a group an agent owns, moves it to the start of the strip, and collapses it unless the user is on one of its tabs. */
export async function adopt(groupId: number) {
  await restore()
  if (!groups.has(groupId)) {
    groups.add(groupId)
    save()
  }
  const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
  if (group) await keepFirst(group.windowId)
  await collapseUnlessActive(groupId)
}

/**
 * Moves a window's agent groups to the start of the tab strip, right after pinned tabs (the top of a vertical
 * strip), keeping their order among themselves.
 */
async function keepFirst(windowId: number) {
  const tabs = await chrome.tabs.query({ windowId }).catch(() => [] as chrome.tabs.Tab[])
  const pinned = tabs.filter((tab) => tab.pinned).length
  const order: number[] = []
  for (const tab of tabs) if (groups.has(tab.groupId) && !order.includes(tab.groupId)) order.push(tab.groupId)
  if (!order.length) return
  // Already in place: right after the pinned tabs come exactly these groups' tabs.
  const agentTabs = tabs.filter((tab) => groups.has(tab.groupId)).length
  if (tabs.slice(pinned, pinned + agentTabs).every((tab) => groups.has(tab.groupId))) return
  let index = pinned
  for (const groupId of order) {
    await chrome.tabGroups.move(groupId, { index }).catch(() => undefined)
    index += tabs.filter((tab) => tab.groupId === groupId).length
  }
}

// A tab opened or moved into the window may land before the agent groups; put them back first.
const pending = new Map<number, ReturnType<typeof setTimeout>>()
function scheduleKeepFirst(windowId: number) {
  clearTimeout(pending.get(windowId))
  pending.set(
    windowId,
    setTimeout(() => {
      pending.delete(windowId)
      void restore().then(() => keepFirst(windowId))
    }, 150),
  )
}

/** Opens a group so the user sees its tabs, for example when an agent waits for them on one. The Collapse agent
 * groups setting doesn't turn this off: a handoff has to show the tab it needs the user on. */
async function expand(groupId: number) {
  await chrome.tabGroups.update(groupId, { collapsed: false }).catch(() => undefined)
}

/** Expands the agent group holding a tab, if any. */
export async function expandTab(tabId: number) {
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE && groups.has(tab.groupId)) await expand(tab.groupId)
}

/** Folds the agent group holding a tab back up once it's no longer needed (unless the user is on it). */
export async function settleTab(tabId: number) {
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE && groups.has(tab.groupId)) await collapseUnlessActive(tab.groupId)
}

/**
 * Runs `work` with the collapsed group holding a tab opened, then folds the group back unless the user is on one of
 * its tabs now. Chrome freezes the tabs of a collapsed group a few seconds in; debugger commands wake them, but none
 * gets through while another extension's popup holds the tab, and a frozen page never handles the message that
 * removes that popup. Any collapsed group, not only an agent's: a tab the user lent can sit in one of their own.
 */
export async function openWhile<T>(tabId: number, work: () => Promise<T>): Promise<T> {
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  const group =
    tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE ? await chrome.tabGroups.get(tab.groupId).catch(() => undefined) : undefined
  if (!group?.collapsed) return work()
  await expand(group.id)
  try {
    return await work()
  } finally {
    const now = await chrome.tabGroups.get(group.id).catch(() => undefined)
    const [active] = await chrome.tabs.query({ active: true, windowId: group.windowId }).catch(() => [])
    if (now && !now.collapsed && active?.groupId !== group.id && !(await needed(group.id)))
      await chrome.tabGroups.update(group.id, { collapsed: true }).catch(() => undefined)
  }
}

async function collapseUnlessActive(groupId: number) {
  // "off": the user decides when a group is folded, and browse doesn't touch it.
  if ((await collapseMode()) === "off") return
  const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
  if (!group) {
    forget(groupId)
    return
  }
  if (group.collapsed) return
  const [active] = await chrome.tabs.query({ active: true, windowId: group.windowId })
  if (active?.groupId === groupId || (await needed(groupId))) return
  await chrome.tabGroups.update(groupId, { collapsed: true }).catch(() => undefined)
}

function forget(groupId: number) {
  if (groups.delete(groupId)) save()
}

function restore() {
  restored ??= chrome.storage.local.get(STORAGE_KEY).then((stored) => {
    for (const id of (stored[STORAGE_KEY] ?? []) as number[]) groups.add(id)
  })
  return restored
}

function save() {
  void chrome.storage.local.set({ [STORAGE_KEY]: Array.from(groups) }).catch(() => undefined)
}

// The user moved to another tab: fold away every agent group in that window that doesn't hold it. With collapsing
// off, nothing changes: the groups stay however the user left them.
chrome.tabs.onActivated.addListener(({ tabId, windowId }) => {
  void restore().then(async () => {
    if ((await collapseMode()) === "off") return
    const tab = await chrome.tabs.get(tabId).catch(() => undefined)
    for (const groupId of groups) {
      if (tab?.groupId === groupId) continue
      const group = await chrome.tabGroups.get(groupId).catch(() => undefined)
      if (!group) forget(groupId)
      else if (group.windowId === windowId && !group.collapsed && !(await needed(groupId)))
        await chrome.tabGroups.update(groupId, { collapsed: true }).catch(() => undefined)
    }
  })
})
chrome.tabGroups.onRemoved.addListener((group) => forget(group.id))
// Group ids don't survive a browser restart.
chrome.runtime.onStartup.addListener(() => {
  groups.clear()
  void chrome.storage.local.remove(STORAGE_KEY)
})
chrome.tabs.onCreated.addListener((tab) => {
  if (groups.size && tab.windowId !== undefined) scheduleKeepFirst(tab.windowId)
})
chrome.tabs.onAttached.addListener((_tabId, info) => {
  if (groups.size) scheduleKeepFirst(info.newWindowId)
})
void restore()
