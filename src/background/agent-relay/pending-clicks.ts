import { extensionCapabilityToolbarIntent, isJsonObject } from "../../agent-relay/protocol"
import type { AgentRelayStatus } from "../../shared/protocol"
import { serialQueue } from "../serial"
import { ToolbarNotice } from "../toolbar-notice"
import type { RelayContext } from "./context"
import { classifyChromeTabError, STORAGE_TIMEOUT_MS, text, TIMED_OUT, withTimeout, type AgentBadge } from "./wire"

/**
 * chrome.storage.session: the toolbar clicks waiting for a relay, as `{ tabId, lending }`. A worker stop would
 * otherwise lose them; a browser restart or an extension reload clears session storage.
 *
 * Delivery semantics (protocol v3): `flush()` uses at-most-once durable dispatch — each entry is durably removed
 * from session storage before `ctx.send`, and restored only on a synchronous pre-wire failure (closed socket or `send`
 * returning false / throwing), so worker termination right after `send` never replays a toggle on an older relay.
 * Relays advertising `toolbar-intent` receive explicit `lending` so a queued take-back can never lend (and a queued
 * lend can never toggle off). Offline take-backs are already detached locally, so an older relay without
 * `toolbar-intent` is not sent a bare `toolbar.clicked` toggle (which would re-lend the tab).
 */
const PENDING_KEY = "agentRelayPendingClicks"
/**
 * chrome.storage.session: tabs taken back while offline, persisted independently of PENDING_KEY so a worker stop
 * after dequeue (or against an older v3 relay where no release is sent) keeps refusing stale Away reconnects until
 * the user explicitly re-lends the tab or closes it.
 */
const REVOKED_KEY = "agentRelayRevokedTabs"
type PendingClick = { tabId: number; lending: boolean }
const isTabId = (value: unknown): value is number => typeof value === "number" && Number.isInteger(value)
const pendingClick = (value: unknown): value is PendingClick =>
  isJsonObject(value) && typeof value.tabId === "number" && typeof value.lending === "boolean"

/** Relays in these states send every toolbar click to the setup page, so a queued one could never be taken back. */
export const isUnusableRelay = (state: AgentRelayStatus) =>
  state === "unpaired" || state === "untrusted" || state === "incompatible"

/** The badge for a queued lend: the ellipsis says browse has the tab and hasn't handed it to the relay yet. */
const WAITING_BADGE: AgentBadge = {
  text: "…",
  title: "browse is waiting for the relay, which starts when an agent next uses browse. Click again to cancel.",
}

export function createPendingClicks(ctx: RelayContext) {
  /** Tabs clicked while the relay was not connected; the value says the click was a lend. Announced once it is. */
  const pendingAttach = new Map<number, boolean>()
  /** The single click currently being durably dequeued before `ctx.send`, so a concurrent click/close can cancel it. */
  let inFlight: { tabId: number; lending: boolean; cancelled: boolean } | undefined
  /** Tabs closed while the stored queue loaded; a `tabs.get` answer that came first must not queue them. */
  let closedWhileRestoring: Set<number> | undefined
  /** True once session storage was read successfully; prevents overwriting unread revocations/clicks on failure. */
  let restoreOk = false
  /** Writes run in order and each carries the queue as it is when it runs, so an older list can't land last. */
  const writeSerially = serialQueue()
  const flushSerially = serialQueue()

  const save = (): Promise<boolean> =>
    writeSerially(async () => {
      if (!restoreOk) return false
      if (!pendingAttach.size) await chrome.storage.session.remove(PENDING_KEY)
      else {
        const list = Array.from(pendingAttach, ([tabId, lending]) => ({ tabId, lending }))
        await chrome.storage.session.set({ [PENDING_KEY]: list })
      }
      return true
    }).catch(() => false)

  const saveRevoked = (): Promise<boolean> =>
    writeSerially(async () => {
      if (!restoreOk) return false
      if (!ctx.revokedTabs.size) await chrome.storage.session.remove(REVOKED_KEY)
      else await chrome.storage.session.set({ [REVOKED_KEY]: Array.from(ctx.revokedTabs) })
      return true
    }).catch(() => false)

  const revoke = (tabId: number): Promise<boolean> => {
    ctx.revocationGen.set(tabId, (ctx.revocationGen.get(tabId) ?? 0) + 1)
    ctx.revokedTabs.add(tabId)
    return saveRevoked()
  }

  const restoreFront = (tabId: number, lending: boolean) => {
    if (pendingAttach.has(tabId)) return
    const rest = Array.from(pendingAttach)
    pendingAttach.clear()
    pendingAttach.set(tabId, lending)
    for (const [id, isLend] of rest) pendingAttach.set(id, isLend)
  }

  /** Takes a queued click back: the tab goes back to what it was, badge and storage included. */
  const cancel = (tabId: number) => {
    if (inFlight?.tabId === tabId && !inFlight.cancelled) {
      inFlight.cancelled = true
      ctx.badgesChanged()
      return true
    }
    if (!pendingAttach.delete(tabId)) return false
    void save()
    ctx.badgesChanged()
    return true
  }

  /** Empties the queue: its badges go, and the next click opens the setup page rather than queueing again. */
  const dropNow = (reason: AgentRelayStatus) => {
    const hadInFlight = inFlight !== undefined && !inFlight.cancelled
    if (inFlight) inFlight.cancelled = true
    const tabs = pendingAttach.size + (hadInFlight ? 1 : 0)
    if (!tabs) return
    pendingAttach.clear()
    void save()
    ctx.badgesChanged()
    ctx.log.add("attach.dropped", { reason, tabs })
  }

  const lookupTab = async (tabId: number): Promise<"present" | "missing" | "unknown"> => {
    try {
      const tab = await withTimeout(chrome.tabs.get(tabId), STORAGE_TIMEOUT_MS)
      if (tab === TIMED_OUT) return "unknown"
      return tab ? "present" : "missing"
    } catch (error: unknown) {
      return classifyChromeTabError(text(error))?.code === "missing_tab" ? "missing" : "unknown"
    }
  }

  let restoreRun: Promise<void> | undefined

  /**
   * Reads the queue and revocations a previous worker left. Rejects if session storage cannot be read in time so
   * callers fail closed instead of treating unread revocations as empty; non-missing tab lookup failures keep entries.
   * A failed attempt leaves `restoreOk` false (so writes never clobber unread state) and can be retried by calling
   * `restore()` again on a subsequent reconnect.
   */
  const restore = (): Promise<void> => {
    if (restoreRun) return restoreRun
    if (restoreOk) return Promise.resolve()
    const closing = (closedWhileRestoring ??= new Set<number>())
    const run = (async () => {
      const read = await withTimeout(chrome.storage.session.get([PENDING_KEY, REVOKED_KEY]), STORAGE_TIMEOUT_MS)
      if (read === TIMED_OUT) throw new Error("pending-release restore timed out")
      const stored = read as Record<string, unknown>
      const revokedList = Array.isArray(stored[REVOKED_KEY]) ? stored[REVOKED_KEY].filter(isTabId) : []
      const list = Array.isArray(stored[PENDING_KEY]) ? stored[PENDING_KEY].filter(pendingClick) : []
      const ids = Array.from(new Set([...revokedList, ...list.map((entry) => entry.tabId)]))
      const states = new Map(await Promise.all(ids.map(async (tabId) => [tabId, await lookupTab(tabId)] as const)))
      const storedRevoked = new Set(revokedList)
      let revokedDirty = Array.from(ctx.revokedTabs).some((tabId) => !storedRevoked.has(tabId))
      for (const tabId of revokedList) {
        if (states.get(tabId) === "missing" || closing.has(tabId)) {
          revokedDirty = true
          continue
        }
        ctx.revokedTabs.add(tabId)
      }
      const hadLocalPending = pendingAttach.size > 0
      let dropped = 0
      for (const { tabId, lending } of list) {
        // Only a confirmed-missing tab (or one closed while restoring) is dropped; failed lookups fail closed.
        if (states.get(tabId) === "missing" || closing.has(tabId)) {
          dropped++
          continue
        }
        if (!pendingAttach.has(tabId)) pendingAttach.set(tabId, lending)
        if (!lending && !ctx.revokedTabs.has(tabId)) {
          ctx.revokedTabs.add(tabId)
          revokedDirty = true
        }
      }
      restoreOk = true
      closedWhileRestoring = undefined
      if (revokedDirty) await withTimeout(saveRevoked(), STORAGE_TIMEOUT_MS)
      if (dropped || hadLocalPending) void save()
      if (list.length) ctx.log.add("attach.restored", { queued: pendingAttach.size, ...(dropped ? { dropped } : {}) })
      // A relay that refused this browser, or speaks another version, was found while the queue loaded: drop it.
      if (isUnusableRelay(ctx.status)) dropNow(ctx.status)
      else if (pendingAttach.size) ctx.badgesChanged()
    })().finally(() => {
      if (restoreRun === run) restoreRun = undefined
    })
    restoreRun = run
    // Callers observe rejection explicitly; prevent an unhandled rejection before the first await.
    void run.catch(() => undefined)
    return run
  }
  void restore()

  /** Waits for the queue a previous worker left, then drops it if the relay still can't take it. */
  const dropIfUnusable = async () => {
    await restoreRun?.catch(() => undefined)
    if (restoreOk && isUnusableRelay(ctx.status)) dropNow(ctx.status)
  }

  /** Sends the clicks that waited for the relay; one made meanwhile waits for the next connection. */
  const flush = () =>
    flushSerially(async () => {
      if (restoreRun) await restoreRun.catch(() => undefined)
      if (!restoreOk) return
      // Only a relay that is connected right now gets them.
      if (!ctx.open() || ctx.status !== "connected" || !pendingAttach.size) return
      const queued = Array.from(pendingAttach)
      let sent = 0
      for (const [tabId, lending] of queued) {
        if (!ctx.open() || ctx.status !== "connected") break
        if (pendingAttach.get(tabId) !== lending) continue
        // Persist the revocation before removing the queued release so a worker stop before delivery (or on an older
        // v3 relay where no release is sent) still blocks an outstanding Away reconnect after restart.
        if (!lending) {
          ctx.revokedTabs.add(tabId)
          if (!(await saveRevoked())) break
          if (!ctx.open() || ctx.status !== "connected") break
          if (pendingAttach.get(tabId) !== false) continue
        }
        // Durably dequeue before sending so a worker crash right after send cannot replay a toggle.
        pendingAttach.delete(tabId)
        const item = { tabId, lending, cancelled: false }
        inFlight = item
        const persisted = await save()
        inFlight = undefined
        if (item.cancelled) continue
        if (!persisted || !ctx.open() || ctx.status !== "connected") {
          if (!isUnusableRelay(ctx.status)) {
            restoreFront(tabId, lending)
            await save()
          }
          ctx.badgesChanged()
          break
        }
        const socket = ctx.open()
        const supportsIntent = socket !== undefined && ctx.relayCapabilities.get(socket)?.has(extensionCapabilityToolbarIntent) === true
        // An offline take-back is already detached locally and omitted from debugger.attached; an older v3 relay
        // treats toolbar.clicked as a bare toggle and would re-lend it. ctx.revokedTabs blocks any reconnect attach.
        if (!lending && !supportsIntent) {
          ctx.badgesChanged()
          continue
        }
        const wasRevoked = lending && ctx.revokedTabs.delete(tabId)
        if (lending) ToolbarNotice.expect(tabId)
        let ok = false
        try {
          ok = ctx.send({ method: "toolbar.clicked", params: supportsIntent ? { tabId, lending } : { tabId } })
        } catch {
          ok = false
        }
        if (!ok) {
          if (wasRevoked) ctx.revokedTabs.add(tabId)
          if (lending) ToolbarNotice.take(tabId)
          if (!isUnusableRelay(ctx.status)) {
            restoreFront(tabId, lending)
            await save()
          }
          ctx.badgesChanged()
          break
        }
        if (wasRevoked) void saveRevoked()
        sent++
        ctx.badgesChanged()
      }
      if (sent) ctx.log.add("attach.flush", { tabs: sent })
    })

  const get = (tabId: number): boolean | undefined =>
    pendingAttach.get(tabId) ?? (inFlight?.tabId === tabId && !inFlight.cancelled ? inFlight.lending : undefined)

  return {
    restore,
    get,
    has: (tabId: number) => get(tabId) !== undefined,
    // Offline take-backs detach immediately and clear the badge; only a queued lend shows "…".
    badge: (tabId: number): AgentBadge | undefined => (get(tabId) === true ? WAITING_BADGE : undefined),
    queue(tabId: number, lending: boolean) {
      if (inFlight?.tabId === tabId && !inFlight.cancelled) inFlight.cancelled = true
      pendingAttach.set(tabId, lending)
      void save()
      ctx.badgesChanged()
    },
    revoke,
    persistRevoked: () => void saveRevoked(),
    releases: () => Array.from(pendingAttach).filter(([, lending]) => !lending).map(([tabId]) => tabId),
    cancel,
    dropIfUnusable,
    flush,
    onTabClosed(tabId: number) {
      closedWhileRestoring?.add(tabId)
      cancel(tabId)
      if (ctx.revokedTabs.delete(tabId)) void saveRevoked()
      if (!ctx.attachingTabs.has(tabId)) ctx.revocationGen.delete(tabId)
    },
  }
}
