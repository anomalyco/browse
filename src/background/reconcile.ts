import type { AgentGroupCollapse } from "../shared/protocol"

// Pure reconciliation decisions for the background service worker (no chrome.* calls).
// Applying the returned effects to observed state and the WAL makes a second pass return [].

export type CreateMarker = {
  readonly id: string
  readonly bootId: string
  /** Exact tab id returned by chrome.tabs.create in `bootId`; required as positive ownership proof. */
  readonly tabId: number
  readonly url: string
}

export type ObservedTab = {
  readonly id: number
  readonly url?: string
  readonly pendingUrl?: string
  readonly active: boolean
  readonly pinned: boolean
  readonly openerTabId?: number
  readonly groupId: number
}

export type ObservedGroup = {
  readonly id: number
  readonly collapsed: boolean
}

export type CreateWalState = {
  readonly bootId: string
  readonly tabs: readonly ObservedTab[]
  readonly tracked: ReadonlyMap<number, unknown>
  /** Tabs currently attached, claimed by the user, or guarded; never closed as create orphans. */
  readonly attached: ReadonlySet<number>
  readonly inFlightCreates: ReadonlySet<string>
  /** Tab ids already bound to an in-flight create in this worker; never claimable by another marker. */
  readonly inFlightTabIds?: ReadonlySet<number>
  /** Tab group ids owned by browse; `undefined` means groups could not be read (grouped WAL tabs are deferred). */
  readonly ownedGroupIds?: ReadonlySet<number>
}

export type ReconcileEffect =
  | { readonly kind: "closeOrphanCreate"; readonly tabId: number; readonly markerId: string }
  | { readonly kind: "pruneWal"; readonly ids: readonly string[] }
  | { readonly kind: "setCollapsed"; readonly groupId: number; readonly collapsed: boolean }

export function matchesCreateUrl(tab: Pick<ObservedTab, "url" | "pendingUrl">, url: string): boolean {
  if (tab.pendingUrl) return tab.pendingUrl === url && (!tab.url || tab.url === url || tab.url === "about:blank")
  if (tab.url === url) return true
  // Chrome can leave both url and pendingUrl empty briefly on a freshly created about:blank tab.
  return url === "about:blank" && !tab.url
}

/** Whether a tab is still an un-adopted, unreported create orphan for `url` (group ownership is checked separately). */
export function isOrphanCreateCandidate(
  tab: Pick<ObservedTab, "id" | "url" | "pendingUrl" | "active" | "pinned" | "openerTabId">,
  url: string,
  ctx: { readonly tracked: ReadonlyMap<number, unknown>; readonly isProtected: (tabId: number) => boolean },
): boolean {
  if (tab.active || tab.pinned || tab.openerTabId !== undefined) return false
  if (ctx.tracked.has(tab.id) || ctx.isProtected(tab.id)) return false
  return matchesCreateUrl(tab, url)
}

/**
 * Matches settled create-WAL markers from the current browser boot to orphaned untracked tabs.
 * Only markers with a recorded same-boot `tabId` (written once `chrome.tabs.create` returns) can close a tab;
 * a crash before `chrome.tabs.create` returns leaves no marker and fails closed so a user's tab is never deleted.
 * Matched markers are NOT included in `pruneWal`: the caller prunes a marker only after closing its tab succeeds.
 */
export function reconcileCreateWal(state: CreateWalState, creates: readonly CreateMarker[]): ReconcileEffect[] {
  if (!creates.length) return []
  const byId = new Map(state.tabs.map((tab) => [tab.id, tab]))
  const reserved = new Set<number>(state.inFlightTabIds)
  for (const marker of creates) {
    if (state.inFlightCreates.has(marker.id)) reserved.add(marker.tabId)
  }
  const taken = new Set<number>()
  const prune: string[] = []
  const effects: ReconcileEffect[] = []
  const ctx = { tracked: state.tracked, isProtected: (tabId: number) => state.attached.has(tabId) }
  for (const marker of creates) {
    if (state.inFlightCreates.has(marker.id)) continue
    if (marker.bootId !== state.bootId || reserved.has(marker.tabId) || taken.has(marker.tabId)) {
      prune.push(marker.id)
      continue
    }
    const tab = byId.get(marker.tabId)
    if (!tab || !isOrphanCreateCandidate(tab, marker.url, ctx)) {
      prune.push(marker.id)
      continue
    }
    if (tab.groupId !== -1) {
      // Unknown group inventory is not foreign ownership: keep the marker to retry once groups are readable.
      if (state.ownedGroupIds === undefined) continue
      if (!state.ownedGroupIds.has(tab.groupId)) {
        prune.push(marker.id)
        continue
      }
    }
    taken.add(tab.id)
    effects.push({ kind: "closeOrphanCreate", tabId: tab.id, markerId: marker.id })
  }
  if (prune.length) effects.push({ kind: "pruneWal", ids: prune })
  return effects
}

/**
 * Computes collapse transitions for owned agent tab groups.
 * A held tab (handoff waiting or foreign-frame eviction) expands a collapsed group even when `collapse === "off"`.
 */
export function reconcileGroups(
  desired: { readonly collapse: AgentGroupCollapse; readonly holdOpen: ReadonlySet<number> },
  observed: { readonly groups: readonly ObservedGroup[]; readonly tabs: readonly ObservedTab[] },
): ReconcileEffect[] {
  const effects: ReconcileEffect[] = []
  for (const group of observed.groups) {
    let held = false
    let hasActive = false
    for (const tab of observed.tabs) {
      if (tab.groupId !== group.id) continue
      if (desired.holdOpen.has(tab.id)) held = true
      if (tab.active) hasActive = true
    }
    if (held && group.collapsed) effects.push({ kind: "setCollapsed", groupId: group.id, collapsed: false })
    else if (desired.collapse === "auto" && !group.collapsed && !hasActive && !held)
      effects.push({ kind: "setCollapsed", groupId: group.id, collapsed: true })
  }
  return effects
}
