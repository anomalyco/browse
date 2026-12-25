export * as TabCleanup from "./tab-cleanup"
import { DEFAULT_IDLE_MINUTES, IDLE_MINUTES_KEY, idleMinutesSetting } from "../shared/protocol"
import { classifyChromeTabError, ownedGroup, text, TIMED_OUT, withTimeout } from "./agent-relay/wire"
import { isOrphanCreateCandidate, reconcileCreateWal, type CreateMarker, type ObservedTab } from "./reconcile"
import { serialQueue } from "./serial"

// Closes tabs agents opened once nobody has touched them for a while, so agent work doesn't leave a trail of
// tabs behind. Only tabs an agent created are tracked (the relay's
// tabs.create); tabs the user shared are never closed. A tab is "touched" when an agent sends it a
// command, the user switches to it or away from it, or a cleanup finds it in front of the user. A tab the user claims (pins, or drags out of the agent's group) is
// forgotten; an ungroup the relay starts itself keeps it tracked. `cleanup()` runs every few minutes from an alarm
// and on demand (relay `tabs.cleanup`).

type Tracked = { touched: number; keepOpen?: boolean }

const STORAGE_KEY = "tabCleanup"
const SESSION_KEY = "tabCleanupSession"
const STARTED_KEY = "tabCleanupBrowserStarted"
const ALARM = "opencode-browser-tab-cleanup"

const tracked = new Map<number, Tracked>()
/** Tabs a close is ungrouping; their group-change event must not drop idle tracking. */
const closing = new Set<number>()
/** Tabs the relay is ungrouping itself (not closing); their group-change event must not drop idle tracking either. */
const relayUngrouping = new Set<number>()
let restored: Promise<void> | undefined
let saveTimer: ReturnType<typeof setTimeout> | undefined
let writes: Promise<unknown> = Promise.resolve()
/** Bumped when the browser starts; a restore already reading the old list must not apply it. */
let generation = 0
type BootSession = { readonly id: string; readonly same: boolean }
let bootSession: Promise<BootSession> | undefined
/** Create-WAL markers belonging to a tabs.create currently running in this worker. */
const inFlightCreates = new Set<string>()
/** Tab ids already returned by chrome.tabs.create for an in-flight marker in this worker. */
const inFlightTabIds = new Map<string, number>()
/** Tabs explicitly claimed/lent back to the user via forget(); never closed as WAL orphans in this boot. */
const claimedTabs = new Set<number>()

function isMissingTab(error: unknown): boolean {
  return classifyChromeTabError(text(error))?.code === "missing_tab"
}

/** Reads a tab, returning undefined only when Chrome confirms the tab is gone; transient errors rethrow. */
async function getTabStrict(tabId: number): Promise<chrome.tabs.Tab | undefined> {
  try {
    return await chrome.tabs.get(tabId)
  } catch (error) {
    if (isMissingTab(error)) return undefined
    throw error
  }
}

/** Reads a tab group strictly; errors rethrow so transient failures are never mistaken for foreign ownership. */
async function getGroupStrict(groupId: number): Promise<chrome.tabGroups.TabGroup> {
  const group = await chrome.tabGroups.get(groupId)
  if (!group) throw new Error(`Tab group ${groupId} unavailable`)
  return group
}

function isInFlightTab(tabId: number): boolean {
  for (const id of inFlightTabIds.values()) if (id === tabId) return true
  return false
}
/** The browser started and the relay hasn't taken back the tabs it restored yet (takeBrowserStart). */
let browserStarted = false
/** Touches are written at most this often; which tabs are tracked is written at once. */
const TOUCH_SAVE_MS = 2_000
/** How long restore() waits for the tab and group lists; Dia's tab-group API can never settle. */
const RESTORE_QUERY_MS = 2_000
/** A close makes several Chrome calls, any of which can hang; fail it rather than wedge every later close. */
const CLOSE_TIMEOUT_MS = RESTORE_QUERY_MS * 5
/** Tabs that must stay open whatever their age, for example while a handoff waits for the user or a recording runs. */
const guards: ((tabId: number) => boolean)[] = []

export type Closed = { tabId: number; title: string; idleMinutes: number }

function setTracked(tabId: number, options: { keepOpen?: boolean }): Tracked {
  const prev = tracked.get(tabId)
  const keepOpen = options.keepOpen !== undefined ? options.keepOpen || undefined : prev?.keepOpen
  const next: Tracked = { touched: Date.now(), ...(keepOpen ? { keepOpen: true } : {}) }
  tracked.set(tabId, next)
  return next
}

export function track(tabId: number, options: { keepOpen?: boolean } = {}) {
  claimedTabs.delete(tabId)
  setTracked(tabId, options)
  save()
}

/** Keeps a tab out of idle cleanup (or lets it back in): `tabs new` with `keepOpen`, for a tab the agent already has. */
export function keepOpen(tabId: number, keep: boolean) {
  const entry = tracked.get(tabId)
  if (!entry) return
  entry.keepOpen = keep || undefined
  save()
}

/** Bumps a tracked agent tab's idle clock and flushes it to storage (e.g. when intentionally detached/released). */
export async function touchAndFlush(tabId: number) {
  await restore()
  const entry = tracked.get(tabId)
  if (!entry) return
  entry.touched = Date.now()
  save()
  await flushed()
}

export function touch(tabId: number) {
  const entry = tracked.get(tabId)
  if (!entry) return
  entry.touched = Date.now()
  save({ soon: true })
}

/**
 * CDP commands the relay sends by itself only to read a tab, such as a tab list refreshing every tab's url and title.
 * They are not use: counting them let any tab list restart the idle clock of every agent tab, so idle tabs stayed
 * open long past the setting.
 */
const LOOKUPS = new Set(["Target.getTargetInfo"])

/** A CDP command for a tab: anything but a lookup counts as an agent using it. */
export function touchForCommand(tabId: number, method: unknown) {
  if (typeof method === "string" && LOOKUPS.has(method)) return
  touch(tabId)
}

/**
 * A tab the user took back, or an agent gave back: idle cleanup no longer has it, and the sound browse muted it with
 * comes back. A mute the user set stays theirs.
 */
export function forget(tabId: number) {
  claimedTabs.add(tabId)
  void updateCreating((list) =>
    list.some((entry) => entry.tabId === tabId) ? list.filter((entry) => entry.tabId !== tabId) : list,
  )
  if (tracked.delete(tabId)) save()
  // tabs.create mutes before tracking commits, so a claim preceding tracking must still undo browse's mute.
  void unmuteIfOurs(tabId)
}

/** Whether browse's own mute is what keeps this tab quiet; a mute the user set is theirs. */
function mutedByUs(tab: chrome.tabs.Tab) {
  const mute = tab.mutedInfo
  return mute?.muted === true && mute.reason === "extension" && mute.extensionId === chrome.runtime.id
}

/** Unmutes a tab only if browse muted it. */
async function unmuteIfOurs(tabId: number) {
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && mutedByUs(tab)) await chrome.tabs.update(tabId, { muted: false }).catch(() => undefined)
}

/**
 * Runs an ungroup the relay starts itself (undoing a group it made, or letting go of a tab while it reloads). A tab
 * the relay still tracks keeps idle tracking when the group change lands: this is not the user dragging the tab out.
 * The mark is dropped once the ungroup settles if no group change consumed it, so it never swallows a real one.
 */
export async function relayUngroup<T>(tabId: number, ungroup: () => Promise<T>): Promise<T> {
  await restore()
  if (!tracked.has(tabId)) return ungroup()
  relayUngrouping.add(tabId)
  try {
    return await ungroup()
  } finally {
    // Let a group-change event queued by the ungroup consume the mark first.
    setTimeout(() => relayUngrouping.delete(tabId), 0)
  }
}

/**
 * A tab the browser restored into one of browse's groups when it started. Tab ids don't survive a restart, so the
 * stored list can't say which tab it was or whether it was opened with keepOpen; it is taken back as an agent's tab
 * and kept open (as before the restart for a keepOpen tab) until an agent or the user closes it, rather than being
 * ungrouped and left behind as a loose tab.
 */
export async function adoptRestored(tabId: number) {
  await restore()
  if (tracked.has(tabId)) return
  tracked.set(tabId, { touched: Date.now(), keepOpen: true })
  save()
}

/**
 * True once after the browser starts: the first relay connection since then takes back the tabs the browser restored
 * into browse's groups (adoptRestored). Kept in session storage too, so a worker that stopped before the relay
 * connected still knows; session storage is cleared by a browser restart and an extension reload, neither of which
 * leaves the flag behind.
 */
export async function takeBrowserStart(): Promise<boolean> {
  const pending = browserStarted
  browserStarted = false
  const stored = (await chrome.storage.session.get(STARTED_KEY).catch(() => ({}))) as Record<string, unknown>
  if (!pending && stored[STARTED_KEY] !== true) return false
  await chrome.storage.session.remove(STARTED_KEY).catch(() => undefined)
  return true
}

/** Whether this tab was explicitly handed back or lent to the user via forget() in this boot. */
export function isClaimed(tabId: number) {
  return claimedTabs.has(tabId)
}

const isProtectedTab = (tabId: number, attached: (id: number) => boolean) =>
  attached(tabId) || claimedTabs.has(tabId) || guards.some((check) => check(tabId))

const isLiveOrphan = (tab: chrome.tabs.Tab, url: string, attached: (id: number) => boolean) =>
  tab.id !== undefined &&
  isOrphanCreateCandidate(toObservedTab(tab), url, { tracked, isProtected: (id) => isProtectedTab(id, attached) })

/** Whether an agent opened this tab (and it hasn't been handed to the user). */
export async function isTracked(tabId: number) {
  await restore()
  return tracked.has(tabId)
}

/** A mute toggle waits for each tab's Chrome calls, but not forever: one hung call must not hold the toggles behind it. */
const MUTE_TIMEOUT_MS = 2_000
/** Mute toggles run one at a time: an on followed at once by an off must end unmuted, not half applied. */
const muteSerially = serialQueue()

/** Mutes every tab agents opened (the mute agent tabs setting turned on), or unmutes the ones browse muted. */
export function setMuted(muted: boolean): Promise<void> {
  return muteSerially(async () => {
    await restore()
    for (const tabId of tracked.keys()) await withTimeout(setTabMuted(tabId, muted), MUTE_TIMEOUT_MS)
  })
}

/** Mutes a tab, or unmutes it only if browse muted it. */
async function setTabMuted(tabId: number, muted: boolean) {
  if (!muted) {
    await unmuteIfOurs(tabId)
    return
  }
  // A tab the user already muted keeps their mute, so turning the setting off again leaves it quiet.
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (tab && tab.mutedInfo?.muted !== true) await chrome.tabs.update(tabId, { muted: true }).catch(() => undefined)
}

/** Registers a check that keeps a tab open while it returns true. */
export function guard(check: (tabId: number) => boolean) {
  guards.push(check)
}

/** The setting: minutes before an untouched agent tab closes, 0 for never. */
export async function idleMinutes() {
  return idleMinutesSetting((await chrome.storage.local.get(IDLE_MINUTES_KEY))[IDLE_MINUTES_KEY])
}

/** Agent tabs close one at a time: two closes must not each see the other's tab and leave their window empty. */
const closeSerially = serialQueue()

/**
 * Closes an agent's tab. The last tab of the last window leaves a plain tab (or a normal window, when its own is a
 * popup) behind first, on every platform: closing it would close the window, and with it the browser on Windows and
 * Linux, while on macOS the browser stays running with no window and the extension loses its link to the relay, which
 * it doesn't get back by itself. It does that before ungrouping, so a failed replacement leaves the tab and its group
 * alone. A tab in an agent group is ungrouped before closing: Chrome keeps a saved group when its last tab is the
 * window's last tab (closing the window keeps its groups saved), while emptying a group by ungrouping always deletes
 * it.
 */
type CloseOutcome = "closed" | "skipped" | "gone"

function runClose<T>(tabId: number, run: (isActive: () => boolean) => Promise<T>): Promise<T> {
  return closeSerially(async () => {
    let cancelled = false
    const work = run(() => !cancelled)
    // The timeout may win; don't leave a late rejection from the work it gave up on unhandled.
    void work.catch(() => undefined)
    const result = await withTimeout(work, CLOSE_TIMEOUT_MS)
    if (result === TIMED_OUT) {
      // Invalidate synchronously before throwing so callers release their fence only after late work is disarmed.
      cancelled = true
      throw new Error(`closing tab ${tabId} timed out`)
    }
    return result
  })
}

export function closeAgentTab(tabId: number): Promise<void> {
  return runClose(tabId, (isActive) => closeAgentTabNow(tabId, isActive))
}

/**
 * Closes an agent tab inside the serialized close queue, re-reading the tab and calling `shouldClose` synchronously
 * immediately before ungrouping and immediately before `chrome.tabs.remove` (no await in between). Fails closed if
 * the tab moved into a non-owned/unreadable group or if a Chrome read fails transiently (rethrows).
 */
function closeAgentTabIf(tabId: number, shouldClose: (tab: chrome.tabs.Tab) => boolean): Promise<CloseOutcome> {
  return runClose(tabId, (isActive) => closeAgentTabIfNow(tabId, (tab) => isActive() && shouldClose(tab), isActive))
}

async function closeAgentTabIfNow(
  tabId: number,
  shouldClose: (tab: chrome.tabs.Tab) => boolean,
  isActive: () => boolean,
): Promise<CloseOutcome> {
  const initial = await getTabStrict(tabId)
  if (!initial) return "gone"
  if (!shouldClose(initial)) return "skipped"
  let groupId: number | undefined
  let ungrouped = false
  try {
    if (!isActive()) return "skipped"
    await leaveLastWindowOpen(initial, isActive)
    if (!isActive()) return "skipped"
    const fresh = await getTabStrict(tabId)
    if (!fresh) return "gone"
    if (!shouldClose(fresh)) return "skipped"
    if (fresh.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE) {
      const group = await getGroupStrict(fresh.groupId)
      if (!isActive() || !ownedGroup(group.title)) return "skipped"
      const beforeUngroup = await getTabStrict(tabId)
      if (!beforeUngroup) return "gone"
      if (!shouldClose(beforeUngroup)) return "skipped"
      if (beforeUngroup.groupId !== fresh.groupId) {
        if (beforeUngroup.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE) {
          const moved = await getGroupStrict(beforeUngroup.groupId)
          if (!ownedGroup(moved.title)) return "skipped"
        }
        throw new Error(`tab ${tabId} changed group before ungroup`)
      }
      if (!isActive()) return "skipped"
      groupId = fresh.groupId
      closing.add(tabId)
      await chrome.tabs.ungroup(tabId)
      ungrouped = true
      if (!isActive()) {
        closing.delete(tabId)
        return "skipped"
      }
      const latest = await getTabStrict(tabId)
      if (!latest) {
        closing.delete(tabId)
        return "gone"
      }
      if (latest.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE) {
        // Never remove or pull back a tab that stayed grouped or moved into another (possibly user) group.
        ungrouped = false
        if (latest.groupId !== groupId) {
          const moved = await getGroupStrict(latest.groupId)
          if (!ownedGroup(moved.title)) {
            closing.delete(tabId)
            return "skipped"
          }
        }
        throw new Error(`tab ${tabId} remained grouped after ungroup`)
      }
      if (!shouldClose(latest)) {
        if (isActive()) await chrome.tabs.group({ tabIds: [tabId], groupId }).catch(() => undefined)
        closing.delete(tabId)
        return "skipped"
      }
    }
    if (!isActive()) {
      if (groupId !== undefined) closing.delete(tabId)
      return "skipped"
    }
    await chrome.tabs.remove(tabId)
    return "closed"
  } catch (error) {
    if (groupId !== undefined) {
      if (ungrouped && isActive() && !isMissingTab(error)) {
        const current = await chrome.tabs.get(tabId).catch(() => undefined)
        if (isActive() && current && current.groupId === chrome.tabGroups.TAB_GROUP_ID_NONE) {
          await chrome.tabs.group({ tabIds: [tabId], groupId }).catch(() => undefined)
        }
      }
      closing.delete(tabId)
    }
    if (isMissingTab(error)) return "gone"
    throw error
  }
}

async function closeAgentTabNow(tabId: number, isActive: () => boolean): Promise<void> {
  const tab = await chrome.tabs.get(tabId).catch(() => undefined)
  if (!isActive()) return
  let groupId: number | undefined
  try {
    if (tab) await leaveLastWindowOpen(tab, isActive)
    if (!isActive()) return
    if (tab && tab.groupId !== chrome.tabGroups.TAB_GROUP_ID_NONE) {
      const group = await chrome.tabGroups.get(tab.groupId).catch(() => undefined)
      if (!isActive()) return
      if (group && ownedGroup(group.title)) {
        groupId = tab.groupId
        closing.add(tabId)
        await chrome.tabs.ungroup(tabId).catch(() => undefined)
      }
    }
    if (!isActive()) {
      if (groupId !== undefined) closing.delete(tabId)
      return
    }
    await chrome.tabs.remove(tabId)
  } catch (error) {
    if (groupId !== undefined) {
      if (isActive()) await chrome.tabs.group({ tabIds: [tabId], groupId }).catch(() => undefined)
      closing.delete(tabId)
    }
    throw error
  }
}

/** What closing a last tab needs to keep the browser open: nothing, a plain tab, or a normal window. */
type LastTab = "none" | "tab" | "window"

/**
 * Leaves the browser something open if closing `tab` would empty the last window: a plain tab in that window, or a
 * new normal window when its own is a popup, where Chrome doesn't reliably open a tab. Every platform needs it: macOS
 * keeps running without a window, but the extension then loses its link to the relay.
 */
async function leaveLastWindowOpen(tab: chrome.tabs.Tab, isActive: () => boolean = () => true): Promise<void> {
  const replacement = await lastTabReplacement(tab)
  if (!isActive() || replacement === "none") return
  if (replacement === "tab") await chrome.tabs.create({ windowId: tab.windowId })
  else await chrome.windows.create({ focused: false, type: "normal" })
}

/**
 * Whether closing `tab` would empty the last window, and what to leave behind. An uncertain Chrome call counts as
 * last: a spare tab or window is better than a browser that quits.
 */
async function lastTabReplacement(tab: chrome.tabs.Tab): Promise<LastTab> {
  if (tab.id === undefined) return "none"
  const tabs = await withTimeout(chrome.tabs.query({ windowId: tab.windowId }), RESTORE_QUERY_MS)
    .catch((): typeof TIMED_OUT => TIMED_OUT)
  if (tabs !== TIMED_OUT && (tabs.length !== 1 || tabs[0]?.id !== tab.id)) return "none"
  const windows = await withTimeout(
    chrome.windows.getAll({ windowTypes: ["normal"] }),
    RESTORE_QUERY_MS,
  ).catch((): typeof TIMED_OUT => TIMED_OUT)
  if (windows !== TIMED_OUT) {
    if (windows.some((window) => window.id !== undefined && window.id !== tab.windowId)) return "none"
    return windows.some((window) => window.id === tab.windowId) ? "tab" : "window"
  }
  const own = await withTimeout(chrome.windows.get(tab.windowId), RESTORE_QUERY_MS).catch((): typeof TIMED_OUT => TIMED_OUT)
  return own === TIMED_OUT || own.type === "normal" ? "tab" : "window"
}

/**
 * Closes tracked tabs idle for at least `minutes` (the setting by default; with the setting at never, an explicit
 * cleanup without a time still closes only tabs idle for the default 10 minutes). The active tab of the focused window
 * counts as used now and stays; so does a tab playing audio or guarded. `minutes: 0` closes every unguarded tracked tab.
 */
export async function cleanup(options: { minutes?: number } = {}) {
  await restore()
  const minutes = options.minutes ?? ((await idleMinutes()) || DEFAULT_IDLE_MINUTES)
  const now = Date.now()
  const focused = await chrome.windows.getLastFocused().catch(() => undefined)
  const mine = generation
  // The tab in front of the user is in use, however long ago it was switched to: restart its clock so it doesn't
  // close as soon as the user leaves it.
  const front = focused?.focused && focused.id !== undefined
    ? await chrome.tabs.query({ active: true, windowId: focused.id }).catch(() => [])
    : []
  if (mine !== generation) return []
  for (const tab of front) {
    const entry = tab.id === undefined ? undefined : tracked.get(tab.id)
    if (entry) entry.touched = now
  }
  const threshold = minutes * 60_000
  const closed: Closed[] = []
  for (const [tabId, entry] of Array.from(tracked)) {
    if (mine !== generation) break
    const idle = now - entry.touched
    if (idle < threshold) continue
    let tab: chrome.tabs.Tab | undefined
    try {
      tab = await getTabStrict(tabId)
    } catch {
      continue
    }
    if (!tab) {
      tracked.delete(tabId)
      continue
    }
    if (tab.pinned) {
      // Pinning takes the tab back: it is the user's now, sound included.
      forget(tabId)
      continue
    }
    let becamePinned = false
    const eligible = (live: chrome.tabs.Tab) => {
      if (mine !== generation || claimedTabs.has(tabId)) return false
      const current = tracked.get(tabId)
      if (!current || current.keepOpen) return false
      if (Date.now() - current.touched < threshold) return false
      if (live.pinned) {
        becamePinned = true
        return false
      }
      if (live.active && live.windowId === focused?.id && focused?.focused) return false
      if (live.audible || guards.some((check) => check(tabId))) return false
      return true
    }
    if (!eligible(tab)) continue
    const outcome = await closeAgentTabIf(tabId, eligible).catch(() => "failed" as const)
    if (becamePinned) {
      forget(tabId)
      continue
    }
    if (outcome === "gone") {
      tracked.delete(tabId)
      continue
    }
    // Keep a tab that failed to close (or was skipped), so a later cleanup retries it if still eligible.
    if (outcome !== "closed") continue
    tracked.delete(tabId)
    closed.push({ tabId, title: tab.title || tab.url || "Untitled", idleMinutes: Math.round(idle / 60_000) })
  }
  save()
  return closed
}

/**
 * Returns the current browser boot's id and whether it was already present in session storage. Session storage is
 * cleared by both a browser restart and an extension reload, while surviving service-worker restarts within one boot.
 * A browser start is handled by onStartup below, which clears the list; without one, a missing boot id means a reload
 * or update, which keeps tab ids, so restore() may trust stored tabs that remain in browse's groups.
 */
function currentBoot(): Promise<BootSession> {
  bootSession ??= (async () => {
    const stored = (await chrome.storage.session.get(SESSION_KEY).catch(() => ({}))) as Record<string, unknown>
    const existing = stored[SESSION_KEY]
    if (typeof existing === "string" && existing) return { id: existing, same: true }
    const id = crypto.randomUUID()
    await chrome.storage.session.set({ [SESSION_KEY]: id }).catch(() => undefined)
    return { id, same: false }
  })()
  return bootSession
}

const bootId = async () => (await currentBoot()).id

function toObservedTab(tab: chrome.tabs.Tab): ObservedTab {
  return {
    id: tab.id!,
    url: tab.url,
    pendingUrl: tab.pendingUrl,
    active: tab.active,
    pinned: tab.pinned,
    openerTabId: tab.openerTabId,
    groupId: tab.groupId,
  }
}

/** Loads the stored list once. A browser start clears it; without one, a reload trusts only ids still in a browse group. */
function restore() {
  const mine = generation
  restored ??= (async () => {
    const boot = await currentBoot()
    const sameSession = boot.same
    const stored = await chrome.storage.local.get(STORAGE_KEY)
    // A startup may have cleared the list while this read was in flight.
    if (mine !== generation) return
    const saved = (stored[STORAGE_KEY] ?? {}) as Record<string, Tracked>
    if (sameSession) {
      for (const [tabId, entry] of Object.entries(saved))
        if (!tracked.has(Number(tabId))) tracked.set(Number(tabId), entry)
      return
    }
    const [queriedTabs, queriedGroups] = await Promise.all([
      withTimeout(chrome.tabs.query({}).catch(() => [] as chrome.tabs.Tab[]), RESTORE_QUERY_MS),
      withTimeout(chrome.tabGroups.query({}).catch(() => [] as chrome.tabGroups.TabGroup[]), RESTORE_QUERY_MS),
    ])
    // A query that timed out counts as none, like a failed one: without its groups the stored list isn't trusted, and
    // without its tabs none of them are known to be open.
    const tabs = queriedTabs === TIMED_OUT ? [] : queriedTabs
    const groups = queriedGroups === TIMED_OUT ? [] : queriedGroups
    const open = new Map(tabs.filter((tab) => tab.id !== undefined).map((tab) => [tab.id!, tab]))
    const ownedGroups = new Set(groups.filter((group) => ownedGroup(group.title)).map((group) => group.id))
    const kept: Record<string, Tracked> = {}
    /** Stored tabs that are still open but no longer tracked: the sound browse muted them with comes back. */
    const dropped: number[] = []
    for (const [tabId, entry] of Object.entries(saved)) {
      const tab = open.get(Number(tabId))
      if (!tab || tab.pinned || !ownedGroups.has(tab.groupId)) {
        // A closed tab needs nothing.
        if (tab) dropped.push(Number(tabId))
        continue
      }
      kept[tabId] = entry
    }
    if (mine !== generation) return
    await updateCreating((list) => list.filter((entry) => entry.bootId === boot.id))
    if (mine !== generation) return
    await chrome.storage.local.set({ [STORAGE_KEY]: kept }).catch(() => undefined)
    if (mine !== generation) {
      await chrome.storage.local.remove(STORAGE_KEY).catch(() => undefined)
      return
    }
    for (const [tabId, entry] of Object.entries(kept))
      if (!tracked.has(Number(tabId))) tracked.set(Number(tabId), entry)
    for (const tabId of dropped) void unmuteIfOurs(tabId)
  })()
  return restored
}

/**
 * Writes the tracked tabs to storage, so a service worker restart (or an extension reload) still knows which tabs
 * agents opened. Tracking a tab or forgetting one is written at once; a touch within a couple of seconds. (A
 * debounce that every touch pushed back never wrote while agents kept sending commands, so a worker restart then
 * forgot nearly every agent tab, and idle cleanup never closed them.) Writes run in order, after the stored list was
 * read back, so an early write can't replace tabs the worker hasn't restored yet.
 */
function save(options: { soon?: boolean } = {}) {
  if (options.soon) {
    saveTimer ??= setTimeout(flush, TOUCH_SAVE_MS)
    return
  }
  flush()
}

function flush(): Promise<boolean> {
  clearTimeout(saveTimer)
  saveTimer = undefined
  const mine = generation
  const next = writes
    .then(() => restore())
    .then(async () => {
      // The browser started while this write was queued: the startup handler removed the old list.
      if (mine !== generation) return false
      await chrome.storage.local.set({ [STORAGE_KEY]: Object.fromEntries(tracked) })
      return mine === generation
    })
    .catch(() => false)
  writes = next
  return next
}

/** Resolves once every pending write has reached storage. */
async function flushed() {
  if (saveTimer !== undefined) flush()
  await writes
}

const CREATING_KEY = "tabCleanupCreating"
const CLEANUP_TIMEOUT_MS = 1_500
const creatingSerially = serialQueue()

export type CreateSession = {
  /** Binds the exact tab id returned by `chrome.tabs.create` and writes its single WAL marker. */
  bind(tabId: number): Promise<void>
  /** Sets `autoDiscardable: false` and optional initial mute without blocking; undoes a late mute if claimed. */
  configure(muted: boolean): void
  /** Durably commits tracking (or removes the WAL marker if already user-claimed) before replying to the relay. */
  commit(): Promise<boolean>
  /** Removes the WAL marker (if bound) and releases the in-flight fence. */
  finish(): Promise<void>
  /** Aborts an unreported create: untracks, closes if still an orphan, restores sound if kept, or retains WAL on failure. */
  abort(): Promise<void>
}

/**
 * Starts an in-memory fence for a tab an agent is about to open. Nothing is written to storage until `bind(tabId)`
 * records the exact same-boot id returned by `chrome.tabs.create`; `reconcileCreates` only closes markers with a
 * recorded same-boot `tabId`, and cannot close a tab if the worker dies before `chrome.tabs.create` returns (it fails
 * closed so a user's `about:blank` is never deleted).
 */
export function startCreate(
  url: string,
  options: { keepOpen?: boolean; isAttached?: (tabId: number) => boolean } = {},
): CreateSession {
  const id = crypto.randomUUID()
  const mine = generation
  const keepOpen = options.keepOpen === true
  const isAttached = options.isAttached ?? (() => false)
  inFlightCreates.add(id)
  let boundTabId: number | undefined
  let finished = false
  let aborted = false
  let muted = false
  let mutePending: Promise<unknown> | undefined
  /** The exact tracking entry inserted by this session's `commit()`, if any; `abort()` rolls back only this entry. */
  let ownedEntry: Tracked | undefined

  const removeMarker = () =>
    updateCreating((list) => (list.some((entry) => entry.id === id) ? list.filter((entry) => entry.id !== id) : list))

  const persist = (tabId: number): Promise<void> =>
    updateCreating(async (list) => {
      const boot = await bootId()
      if (finished || mine !== generation || claimedTabs.has(tabId))
        return list.some((entry) => entry.id === id) ? list.filter((entry) => entry.id !== id) : list
      if (list.some((entry) => entry.id === id && entry.tabId === tabId)) return list
      return [...list.filter((entry) => entry.id !== id), { id, bootId: boot, tabId, url }]
    }).then(() => undefined)

  const releaseFence = () => {
    inFlightCreates.delete(id)
    inFlightTabIds.delete(id)
  }

  const finish = async () => {
    finished = true
    try {
      if (boundTabId === undefined) return
      await flushed()
      await removeMarker()
    } finally {
      releaseFence()
    }
  }

  return {
    bind(tabId) {
      boundTabId = tabId
      if (inFlightCreates.has(id)) inFlightTabIds.set(id, tabId)
      return persist(tabId)
    },
    configure(muteSetting) {
      if (boundTabId === undefined) return
      const tabId = boundTabId
      // A discarded tab loses the debugger and the agent's page, and the mute agent tabs setting mutes it. Not
      // awaited: a Chrome call that hangs must not hold the answer. Skip muting if already claimed by the user.
      const shouldMute = muteSetting && !claimedTabs.has(tabId)
      muted = shouldMute
      const updated = chrome.tabs
        .update(tabId, { autoDiscardable: false, ...(shouldMute ? { muted: true } : {}) })
        .catch(() => undefined)
      if (shouldMute) {
        mutePending = updated
        void updated.then(() => {
          if (claimedTabs.has(tabId)) void unmuteIfOurs(tabId)
        })
      }
    },
    async commit() {
      if (boundTabId === undefined || aborted || finished || mine !== generation) return false
      const tabId = boundTabId
      if (claimedTabs.has(tabId)) return removeMarker()
      const existing = tracked.get(tabId)
      if (!existing || existing === ownedEntry) ownedEntry = setTracked(tabId, { keepOpen })
      const saved = await flush()
      if (aborted || mine !== generation) return false
      if (claimedTabs.has(tabId)) return removeMarker()
      return saved && tracked.has(tabId)
    },
    finish,
    async abort() {
      aborted = true
      if (boundTabId === undefined) return finish()
      if (mine !== generation) {
        releaseFence()
        return
      }
      const tabId = boundTabId
      const restoreDelayedSound = () => {
        // If the unawaited initial mute is still in flight, undo it once it settles (never blocking on a hang).
        if (mutePending) void mutePending.then(() => unmuteIfOurs(tabId)).catch(() => undefined)
      }
      const restoreSound = async () => {
        if (!muted) return
        restoreDelayedSound()
        await withTimeout(unmuteIfOurs(tabId), CLEANUP_TIMEOUT_MS)
      }
      // Roll back only tracking owned by this session, without marking user-claimed so a failed close can still be
      // retried by reconcileCreates. Independently tracked tabs stay tracked and are never closed as orphans.
      if (ownedEntry && tracked.get(tabId) === ownedEntry) {
        tracked.delete(tabId)
        ownedEntry = undefined
        save()
      }
      if (claimedTabs.has(tabId)) {
        await restoreSound()
        await withTimeout(finish(), CLEANUP_TIMEOUT_MS)
        return
      }
      if (tracked.has(tabId)) {
        await withTimeout(finish(), CLEANUP_TIMEOUT_MS)
        return
      }
      const outcome = await closeAgentTabIf(tabId, (live) => isLiveOrphan(live, url, isAttached)).catch(
        () => "failed" as const,
      )
      if (outcome === "failed" && !claimedTabs.has(tabId) && !tracked.has(tabId)) {
        // Register before releasing the in-flight fence so a late mute cannot survive WAL pruning of an adopted tab.
        restoreDelayedSound()
        const abandon = Promise.all([flushed(), persist(tabId)]).finally(releaseFence)
        await withTimeout(abandon, CLEANUP_TIMEOUT_MS)
        return
      }
      if ((outcome === "skipped" || outcome === "failed") && !tracked.has(tabId)) await restoreSound()
      await withTimeout(finish(), CLEANUP_TIMEOUT_MS)
    },
  }
}

/**
 * Closes tabs a previous worker created for an agent (or a late aborted create left behind) in this browser boot
 * without tracking them, requiring a recorded same-boot `tabId` (written once `chrome.tabs.create` returns). Prior-boot
 * and legacy/unconfirmed markers lacking `tabId` or `bootId` are pruned without closing any tab; a failed tab query
 * returns without closing or pruning anything.
 */
export async function reconcileCreates(
  attached: (tabId: number) => boolean,
  options: { isCurrent?: () => boolean } = {},
): Promise<Closed[]> {
  const isCurrent = options.isCurrent ?? (() => true)
  const mine = generation
  const valid = () => mine === generation && isCurrent()
  if (!valid()) return []
  await restore()
  if (!valid()) return []
  const stored = await chrome.storage.local.get(CREATING_KEY).catch(() => undefined)
  if (!stored || !valid()) return []
  const { markers: pending, malformed } = parseMarkers(stored[CREATING_KEY])
  if (!pending.length) {
    if (malformed && mine === generation) await updateCreating((list) => list)
    return []
  }
  const [boot, raw, rawGroups] = await Promise.all([
    bootId(),
    chrome.tabs.query({}).catch(() => undefined),
    chrome.tabGroups.query({}).catch(() => undefined),
  ])
  // A failed query is not an empty inventory: keep every retry marker intact (and defer grouped tabs if groups fail).
  if (!raw || !valid()) return []
  const ownedGroupIds = rawGroups
    ? new Set(rawGroups.filter((group) => ownedGroup(group.title)).map((group) => group.id))
    : undefined
  const byId = new Map<number, chrome.tabs.Tab>()
  const observedTabs: ObservedTab[] = []
  const protectedIds = new Set<number>()
  for (const tab of raw) {
    if (tab.id === undefined) continue
    byId.set(tab.id, tab)
    observedTabs.push(toObservedTab(tab))
    if (isProtectedTab(tab.id, attached)) protectedIds.add(tab.id)
  }
  const markerById = new Map(pending.map((marker) => [marker.id, marker]))
  const effects = reconcileCreateWal(
    {
      bootId: boot,
      tabs: observedTabs,
      tracked,
      attached: protectedIds,
      inFlightCreates,
      inFlightTabIds: new Set(inFlightTabIds.values()),
      ownedGroupIds,
    },
    pending,
  )
  const closed: Closed[] = []
  const done = new Set<string>()
  const closingIds = new Set(effects.flatMap((effect) => (effect.kind === "closeOrphanCreate" ? [effect.tabId] : [])))
  for (const effect of effects) {
    if (!valid()) break
    if (effect.kind === "pruneWal") {
      for (const id of effect.ids) {
        done.add(id)
        const marker = markerById.get(id)
        if (
          marker &&
          marker.bootId === boot &&
          byId.has(marker.tabId) &&
          !tracked.has(marker.tabId) &&
          !isInFlightTab(marker.tabId) &&
          !closingIds.has(marker.tabId)
        ) {
          void unmuteIfOurs(marker.tabId)
        }
      }
      continue
    }
    if (effect.kind !== "closeOrphanCreate") continue
    const marker = markerById.get(effect.markerId)
    if (!marker) continue
    const snapshot = byId.get(effect.tabId)
    let invalidated = false
    let stillInFlight = false
    const outcome = await closeAgentTabIf(effect.tabId, (live) => {
      if (!valid()) {
        invalidated = true
        return false
      }
      if (inFlightCreates.has(marker.id) || isInFlightTab(effect.tabId)) {
        stillInFlight = true
        return false
      }
      return isLiveOrphan(live, marker.url, attached)
    }).catch(() => "failed" as const)
    if (outcome === "failed") continue
    if (outcome === "skipped") {
      if (invalidated) break
      if (stillInFlight) continue
      // The tab was claimed, activated, pinned, tracked, attached, lent, navigated, or moved to a user group.
      if (!tracked.has(effect.tabId)) void unmuteIfOurs(effect.tabId)
      done.add(effect.markerId)
      continue
    }
    done.add(effect.markerId)
    if (outcome === "closed")
      closed.push({ tabId: effect.tabId, title: snapshot?.title || snapshot?.url || "Untitled", idleMinutes: 0 })
  }
  if ((done.size || malformed) && mine === generation)
    await updateCreating((list) => list.filter((entry) => !done.has(entry.id)))
  return closed
}

/**
 * Parses stored create-WAL markers, flagging legacy or contradictory entries (missing `tabId` or `bootId`,
 * or a legacy `after` watermark with `tabId <= after`) for pruning.
 */
function parseMarkers(raw: unknown): { markers: CreateMarker[]; malformed: boolean } {
  if (!Array.isArray(raw)) return { markers: [], malformed: raw !== undefined }
  const markers: CreateMarker[] = []
  let malformed = false
  for (const entry of raw) {
    if (
      entry &&
      typeof entry === "object" &&
      typeof entry.id === "string" &&
      typeof entry.bootId === "string" &&
      entry.bootId.length > 0 &&
      typeof entry.tabId === "number" &&
      Number.isFinite(entry.tabId) &&
      typeof entry.url === "string" &&
      (entry.after === undefined ||
        (typeof entry.after === "number" && Number.isFinite(entry.after) && entry.tabId > entry.after))
    ) {
      markers.push({ id: entry.id, bootId: entry.bootId, tabId: entry.tabId, url: entry.url })
    } else {
      malformed = true
    }
  }
  return { markers, malformed }
}

function updateCreating(change: (list: CreateMarker[]) => CreateMarker[] | Promise<CreateMarker[]>): Promise<boolean> {
  return creatingSerially(async () => {
    const { markers, malformed } = parseMarkers((await chrome.storage.local.get(CREATING_KEY))[CREATING_KEY])
    const next = await change(markers)
    if (next === markers && !malformed) return true
    if (next.length) await chrome.storage.local.set({ [CREATING_KEY]: next })
    else await chrome.storage.local.remove(CREATING_KEY)
    return true
  }).catch(() => false)
}

// The user switching to a tab counts as using it; a tab the user moves out of the agent's group is theirs now.
// Kept in local storage so a service worker restart or an extension reload doesn't forget which tabs agents opened.
// A browser start clears it instead: tab ids can be reused across a restart, so the stored ids aren't trusted then;
// the relay's first connection afterwards takes back the tabs the browser restored into browse's groups.
chrome.runtime.onStartup.addListener(() => {
  generation += 1
  tracked.clear()
  closing.clear()
  relayUngrouping.clear()
  inFlightCreates.clear()
  inFlightTabIds.clear()
  claimedTabs.clear()
  const nextBoot = crypto.randomUUID()
  bootSession = Promise.resolve({ id: nextBoot, same: false })
  browserStarted = true
  void chrome.storage.session.set({ [SESSION_KEY]: nextBoot, [STARTED_KEY]: true }).catch(() => undefined)
  void chrome.storage.local.remove([STORAGE_KEY, CREATING_KEY])
})
/** Each window's active tab as last seen, so switching away from a tab counts as its last use. */
const activeByWindow = new Map<number, number>()
chrome.tabs.onActivated.addListener(({ tabId, windowId }) => {
  const left = activeByWindow.get(windowId)
  activeByWindow.set(windowId, tabId)
  if (left !== undefined && left !== tabId) touch(left)
  touch(tabId)
})
chrome.windows.onRemoved.addListener((windowId) => activeByWindow.delete(windowId))
chrome.tabs.onRemoved.addListener((tabId) => {
  closing.delete(tabId)
  relayUngrouping.delete(tabId)
  claimedTabs.delete(tabId)
  // The tab is gone: dropping it here skips the unmute forget() makes for a tab the user took back.
  if (tracked.delete(tabId)) save()
})
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.pinned) forget(tabId)
  if (change.groupId === chrome.tabGroups.TAB_GROUP_ID_NONE) {
    // The relay's own ungroups keep tracking (it may be about to close the tab or keep using it); a tab the user
    // moves out of the agent group is theirs now.
    const byRelay = relayUngrouping.delete(tabId)
    if (!byRelay && tracked.has(tabId) && !closing.has(tabId)) forget(tabId)
  }
})
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name !== ALARM) return
  // Never (0) leaves agent tabs open until their agent or the user closes them.
  void idleMinutes().then((minutes) => {
    if (minutes > 0) return cleanup({ minutes })
  })
})
void chrome.alarms.create(ALARM, { periodInMinutes: 1 })
void restore()
