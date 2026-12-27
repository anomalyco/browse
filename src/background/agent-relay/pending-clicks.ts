import { isJsonObject } from "../../agent-relay/protocol"
import type { AgentRelayStatus } from "../../shared/protocol"
import { serialQueue } from "../serial"
import { ToolbarNotice } from "../toolbar-notice"
import type { RelayContext } from "./context"
import type { AgentBadge } from "./wire"

/**
 * chrome.storage.session: the toolbar clicks waiting for a relay, as `{ tabId, lending }`. A worker stop would
 * otherwise lose them; a browser restart or an extension reload clears session storage.
 *
 * Delivery semantics (protocol v3): `toolbar.clicked` is a non-idempotent toggle with no relay acknowledgement or
 * deduplication key, so exactly-once delivery across a worker crash or mid-flight TCP drop is impossible without a
 * protocol change. `flush()` therefore uses at-most-once durable dispatch: each entry is durably removed from session
 * storage before `ctx.send`, and restored only on a synchronous pre-wire failure (closed socket or `send` returning
 * false / throwing), so worker termination right after `send` never replays a toggle.
 */
const PENDING_KEY = "agentRelayPendingClicks"
type PendingClick = { tabId: number; lending: boolean }
const pendingClick = (value: unknown): value is PendingClick =>
  isJsonObject(value) && typeof value.tabId === "number" && typeof value.lending === "boolean"

/** Relays in these states send every toolbar click to the setup page, so a queued one could never be taken back. */
export const isUnusableRelay = (state: AgentRelayStatus) =>
  state === "unpaired" || state === "untrusted" || state === "incompatible"

/** The badge for a queued click: the ellipsis says browse has the tab and hasn't handed it to the relay yet. */
const queuedBadge = (lending: boolean): AgentBadge => ({
  text: "…",
  title: lending
    ? "browse is waiting for the relay, which starts when an agent next uses browse. Click again to cancel."
    : "browse will take this tab back when the relay connects, which happens when an agent next uses browse. Click again to cancel.",
})

export function createPendingClicks(ctx: RelayContext) {
  /** Tabs clicked while the relay was not connected; the value says the click was a lend. Announced once it is. */
  const pendingAttach = new Map<number, boolean>()
  /** The single click currently being durably dequeued before `ctx.send`, so a concurrent click/close can cancel it. */
  let inFlight: { tabId: number; lending: boolean; cancelled: boolean } | undefined
  /** Tabs closed while the stored queue loaded; a `tabs.get` answer that came first must not queue them. */
  let closedWhileRestoring: Set<number> | undefined
  /** Writes run in order and each carries the queue as it is when it runs, so an older list can't land last. */
  const writeSerially = serialQueue()
  const flushSerially = serialQueue()

  const save = (): Promise<boolean> =>
    writeSerially(async () => {
      if (!pendingAttach.size) await chrome.storage.session.remove(PENDING_KEY)
      else {
        const list = Array.from(pendingAttach, ([tabId, lending]) => ({ tabId, lending }))
        await chrome.storage.session.set({ [PENDING_KEY]: list })
      }
      return true
    }).catch(() => false)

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

  /** The queue a previous worker left. attachTab and flush wait for it, so neither acts on half a queue. */
  const restored = (async () => {
    const closing = (closedWhileRestoring = new Set<number>())
    const stored = (await chrome.storage.session.get(PENDING_KEY).catch(() => ({}))) as Record<string, unknown>
    const list = Array.isArray(stored[PENDING_KEY]) ? stored[PENDING_KEY].filter(pendingClick) : []
    let dropped = 0
    for (const { tabId, lending } of list) {
      const tab = await chrome.tabs.get(tabId).catch(() => undefined)
      // A tab closed while no worker ran isn't handed over; nor is one whose close landed while Chrome answered.
      if (!tab || closing.has(tabId)) {
        dropped++
        continue
      }
      pendingAttach.set(tabId, lending)
    }
    closedWhileRestoring = undefined
    if (dropped) void save()
    if (list.length) ctx.log.add("attach.restored", { queued: pendingAttach.size, ...(dropped ? { dropped } : {}) })
    // A relay that refused this browser, or speaks another version, was found while the queue loaded: drop it.
    if (isUnusableRelay(ctx.status)) dropNow(ctx.status)
    else if (pendingAttach.size) ctx.badgesChanged()
  })()

  /** Waits for the queue a previous worker left, then drops it if the relay still can't take it. */
  const dropIfUnusable = async () => {
    await restored
    if (isUnusableRelay(ctx.status)) dropNow(ctx.status)
  }

  /** Sends the clicks that waited for the relay; one made meanwhile waits for the next connection. */
  const flush = () =>
    flushSerially(async () => {
      await restored
      // Only a relay that is connected right now gets them.
      if (!ctx.open() || ctx.status !== "connected" || !pendingAttach.size) return
      const queued = Array.from(pendingAttach)
      let sent = 0
      for (const [tabId, lending] of queued) {
        if (!ctx.open() || ctx.status !== "connected") break
        if (!pendingAttach.has(tabId)) continue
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
        if (lending) ToolbarNotice.expect(tabId)
        let ok = false
        try {
          ok = ctx.send({ method: "toolbar.clicked", params: { tabId } })
        } catch {
          ok = false
        }
        if (!ok) {
          if (lending) ToolbarNotice.take(tabId)
          if (!isUnusableRelay(ctx.status)) {
            restoreFront(tabId, lending)
            await save()
          }
          ctx.badgesChanged()
          break
        }
        sent++
        ctx.badgesChanged()
      }
      if (sent) ctx.log.add("attach.flush", { tabs: sent })
    })

  return {
    restored,
    has: (tabId: number) => pendingAttach.has(tabId) || (inFlight?.tabId === tabId && !inFlight.cancelled),
    badge: (tabId: number): AgentBadge | undefined => {
      const queued = pendingAttach.get(tabId) ?? (inFlight?.tabId === tabId && !inFlight.cancelled ? inFlight.lending : undefined)
      return queued === undefined ? undefined : queuedBadge(queued)
    },
    queue(tabId: number, lending: boolean) {
      pendingAttach.set(tabId, lending)
      void save()
      ctx.badgesChanged()
    },
    cancel,
    dropIfUnusable,
    flush,
    onTabClosed(tabId: number) {
      closedWhileRestoring?.add(tabId)
      cancel(tabId)
    },
  }
}
