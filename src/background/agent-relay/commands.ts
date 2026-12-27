import {
  isJsonObject,
  pageStatusFromJson,
  parseExtensionCommand,
  type ExtensionCommand,
  type JsonObject,
} from "../../agent-relay/protocol"
import { MUTE_TABS_KEY, muteTabs, RELAY_LABS, type RelayOverrides } from "../../shared/protocol"
import type { RelayContext } from "./context"
import { AgentGroups } from "./groups"
import type { NetQuiet } from "./net-quiet"
import { AgentWindow } from "./window"
import { DebuggerHub } from "../debugger-hub"
import { HandoffNotice } from "../handoff-notice"
import { PageScripts } from "../page-scripts"
import { TabCleanup } from "../tab-cleanup"
import { ToolbarNotice } from "../toolbar-notice"
import { UserSettings } from "../user-settings"
import {
  ATTACHED_TITLE,
  errorReply,
  MAX_MESSAGE,
  number,
  relayAutoUpdate,
  serialize,
  sessionName,
  sleep,
  SLOW_CDP,
  tagChromeTabError,
  taggedError,
  text,
  TIMED_OUT,
  withTimeout,
  type AgentRelayLog,
} from "./wire"

// The relay's tabs.create RPC waits 30 s by default (cli/src/relay/rpc.ts, OPENCODE_BROWSER_EXTENSION_TIMEOUT_MS); the
// handler answers within 12 s so the reply still has time to arrive. A Chrome call that never settles (tab groups in
// Dia) must not use that up.
// The budget includes opening the tab, so a slow open shortens the about:blank load wait.
const CREATE_BUDGET_MS = 12_000
// Vivaldi accepts a debugger attach on a tab that is still loading but then never answers its commands. The relay
// creates agent tabs at about:blank and attaches before navigating, so only a blank tab waits here. A real URL (sent
// by an older relay) must answer at once: waiting would load it before the attach and bypass the session allowlist.
const LOADING_WAIT_MS = 10_000
/** A get that never settles gets one short slice; the loop checks the deadline between them. */
const TAB_GET_SLICE_MS = 250
/** The tab's load events end the wait; this poll only backs them up (an event Chrome never sends, or a stalled read). */
const LOAD_POLL_MS = 250
async function waitUntilLoaded(tabId: number, log: AgentRelayLog, deadline: number, isAborted?: () => boolean) {
  const untilDeadline = Math.min(performance.now() + LOADING_WAIT_MS, deadline)
  // Listen before the first read: a load that finishes while the read is in flight would otherwise go unseen.
  let loaded = false
  let wake = () => {}
  const done = () => {
    loaded = true
    wake()
  }
  const onUpdated = (id: number, change: { status?: string }) => {
    if (id === tabId && change.status === "complete") done()
  }
  const onCompleted = (details: { tabId: number; frameId: number }) => {
    if (details.tabId === tabId && details.frameId === 0) done()
  }
  chrome.tabs.onUpdated.addListener(onUpdated)
  chrome.webNavigation.onCompleted.addListener(onCompleted)
  try {
    while (!loaded && !isAborted?.() && performance.now() < untilDeadline) {
      const tab = await withTimeout(
        chrome.tabs.get(tabId).catch(() => undefined),
        Math.min(TAB_GET_SLICE_MS, untilDeadline - performance.now()),
      )
      if (loaded || isAborted?.()) return
      if (tab === TIMED_OUT) continue
      if (!tab || tab.status !== "loading") return
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, Math.max(0, Math.min(LOAD_POLL_MS, untilDeadline - performance.now())))
        wake = () => {
          clearTimeout(timer)
          resolve()
        }
      })
    }
    if (!loaded && !isAborted?.()) log.add("tabs.create.loadingTimeout", { tabId })
  } finally {
    chrome.tabs.onUpdated.removeListener(onUpdated)
    chrome.webNavigation.onCompleted.removeListener(onCompleted)
  }
}

/** Pages whose address the relay may see: another extension's page or the browser's own stay as it last knew them. */
const REPORTED_PROTOCOLS = new Set(["http:", "https:", "file:", "about:"])
function reportedPage(tab: chrome.tabs.Tab): { url: string; title: string } | undefined {
  if (!tab.url) return undefined
  let protocol: string
  try {
    protocol = new URL(tab.url).protocol
  } catch {
    return undefined
  }
  return REPORTED_PROTOCOLS.has(protocol) ? { url: tab.url, title: tab.title ?? "" } : undefined
}

/** The url and title of each of `tabIds` the relay may see, by tab id; a tab that's gone is left out. */
async function pagesOf(tabIds: readonly number[]): Promise<Record<string, { url: string; title: string }>> {
  const tabs = await Promise.all(
    tabIds.map((tabId) => withTimeout(chrome.tabs.get(tabId), TAB_PAGE_MS).catch(() => undefined)),
  )
  const pages: Record<string, { url: string; title: string }> = {}
  for (const tab of tabs) {
    if (!tab || tab === TIMED_OUT || tab.id === undefined) continue
    const page = reportedPage(tab)
    if (page) pages[tab.id] = page
  }
  return pages
}
const TAB_PAGE_MS = 1_500
const rethrowTabError = (error: unknown): never => {
  throw tagChromeTabError(error)
}
/** The longest a `net.quiet` may wait, well inside the relay's command timeout. */
const NET_QUIET_MAX_MS = 10_000

export function createRelayCommands(
  ctx: RelayContext,
  ops: {
    readonly sendCommand: (params: JsonObject | undefined) => Promise<JsonObject>
    readonly evictForeignFrames: (tabId: number) => Promise<number>
    readonly group: (tabId: number, sessionId: string | undefined, current: WebSocket) => Promise<number>
    readonly ungroup: (tabId: number, options?: { finished?: boolean; released?: boolean }) => Promise<void>
    /** True for the first `tabs.ungroup` after a debugging-bar cancel of a tab an agent opened: it must stay as it is. */
    readonly consumeCanceledUngroup: (tabId: number) => boolean
    /** Tabs attached, mid-attach, mid-lend, or carrying a queued toolbar click; never closed on create abort. */
    readonly isTabClaimed?: (tabId: number) => boolean
    /** Waits for startup attachment and revocation restoration before running `debugger.attach`. */
    readonly beforeAttach?: () => Promise<void>
    /** Tabs the user took back while offline; refuses stale reconnect attaches until lent again. */
    readonly isRevoked?: (tabId: number) => boolean
    /** Monotonic per-tab revocation generation, fencing in-flight attaches against concurrent take-backs. */
    readonly revocationGen?: (tabId: number) => number
    /** Marks a tab taken back and advances its revocation generation so delayed recovery cannot reattach it. */
    readonly revoke?: (tabId: number) => Promise<unknown>
    readonly netQuiet: NetQuiet
  },
) {
  const isTabClaimed =
    ops.isTabClaimed ??
    ((tabId: number) => ctx.relayTabs.has(tabId) || ctx.attachingTabs.has(tabId) || DebuggerHub.isAttaching(tabId))
  /** Each tab's page status deliveries, in order (see deliverPageStatus). */
  const pageDeliveries = new Map<number, Promise<void>>()
  /** Reference-counted tabs evicting foreign extension frames; holds their group open while any eviction runs. */
  const evictingTabs = new Map<number, number>()
  AgentGroups.keepOpenWhile((tabId) => (evictingTabs.get(tabId) ?? 0) > 0)

  const acquire = (counts: Map<number, number>, tabId: number) => {
    counts.set(tabId, (counts.get(tabId) ?? 0) + 1)
  }
  const release = (counts: Map<number, number>, tabId: number): boolean => {
    const remaining = (counts.get(tabId) ?? 1) - 1
    if (remaining > 0) {
      counts.set(tabId, remaining)
      return false
    }
    counts.delete(tabId)
    return true
  }

  type ReplyHook = {
    readonly beforeSend: () => Promise<void>
    readonly checkSend: () => void
    readonly onSent: () => Promise<void>
    readonly onDropped: () => Promise<void>
  }
  type CommandOutcome =
    | { readonly ok: true; readonly result: JsonObject; readonly hook?: ReplyHook }
    | { readonly ok: false; readonly error: unknown; readonly cleanup?: () => Promise<void> }

  /**
   * Brings the tab's page (and its handoff notification) up to date with its latest status. Deliveries run one at a
   * time per tab and each sends whatever is latest when its turn comes: they await notifications and messaging, and
   * when they ran side by side an earlier "running" could reach the page after the "waiting" that followed it, which
   * removed the handoff card (about one handoff in ten with eight agents busy) and left the agent waiting for a
   * Continue nobody could see.
   */
  const deliverPageStatus = (tabId: number): Promise<void> => {
    const run = (pageDeliveries.get(tabId) ?? Promise.resolve()).then(async () => {
      const page = ctx.pageStatuses.get(tabId)
      if (!page) {
        await HandoffNotice.clear(tabId)
        // Restricted pages have no content script; the status is best-effort there.
        await chrome.tabs.sendMessage(tabId, { action: "page-status.clear" }).catch(() => undefined)
        return
      }
      // A recorded tab gets no card; the user hears about the handoff from a notification instead (or sees the
      // card after all when no notification can be shown).
      await HandoffNotice.sync(tabId, page, sessionName)
      // A newer status arrived meanwhile; its own delivery, queued behind this one, sends it.
      if (ctx.pageStatuses.get(tabId) !== page) return
      await PageScripts.send(tabId, { action: "page-status.set", status: HandoffNotice.forPage(tabId, page) })
    })
    const settled = run.catch(() => undefined)
    pageDeliveries.set(tabId, settled)
    void settled.then(() => {
      if (pageDeliveries.get(tabId) === settled) pageDeliveries.delete(tabId)
    })
    return run
  }

  const createTab = async (params: JsonObject | undefined, current: WebSocket): Promise<CommandOutcome> => {
    // In the background of the user's window (or the agents' own unfocused window, by setting), never in front
    // of the user's tabs.
    const url = typeof params?.url === "string" ? params.url : "about:blank"
    const active = params?.active === true
    const keepOpen = params?.keepOpen === true
    ctx.log.add("tabs.create.start", { blank: url === "about:blank", active })
    const deadline = performance.now() + CREATE_BUDGET_MS
    // Reserve the tail of the budget for durable tracking persistence so a hung WAL write or slow about:blank
    // load cannot starve commit, without ever extending past CREATE_BUDGET_MS.
    const preCommitDeadline = deadline - TAB_PAGE_MS
    const isDisconnected = () => ctx.socket !== current || current.readyState !== WebSocket.OPEN
    const abortError = (reason: "disconnected" | "timeout") =>
      reason === "disconnected"
        ? taggedError("The relay disconnected while opening the tab", { code: "disconnected" })
        : taggedError(`Opening the tab exceeded the ${CREATE_BUDGET_MS} ms budget`, { code: "timeout", ms: CREATE_BUDGET_MS })
    const session = TabCleanup.startCreate(url, { keepOpen, isAttached: isTabClaimed })
    let opened: Awaited<ReturnType<typeof AgentWindow.open>>
    let muted: boolean
    try {
      // Read once, before the tab exists: the mute agent tabs setting decides whether this one opens quiet.
      const remainingForMute = deadline - performance.now()
      const storedMute =
        remainingForMute > 0
          ? await withTimeout(chrome.storage.local.get(MUTE_TABS_KEY), remainingForMute)
          : TIMED_OUT
      if (storedMute === TIMED_OUT) throw abortError(isDisconnected() ? "disconnected" : "timeout")
      muted = muteTabs(storedMute[MUTE_TABS_KEY]) === "on"
      const remainingForOpen = deadline - performance.now()
      if (isDisconnected() || remainingForOpen <= 0) throw abortError(isDisconnected() ? "disconnected" : "timeout")
      const openPromise = AgentWindow.open(url, {
        active,
        ...(AgentWindow.isPlacement(params?.window) ? { override: params.window } : {}),
        ...(Array.isArray(params?.follow)
          ? { follow: params.follow.filter((id): id is number => typeof id === "number") }
          : {}),
        ...(typeof params?.beside === "number" ? { beside: params.beside } : {}),
        ...(params?.newWindow === true ? { newWindow: true } : {}),
      })
      const openResult = await withTimeout(openPromise, remainingForOpen)
      if (openResult === TIMED_OUT) {
        const reason = isDisconnected() ? "disconnected" : "timeout"
        // Keep the session fence open until the stalled call settles so a late-returning tab is bound and aborted
        // (or retained in the WAL if closing fails), without blocking the error reply or handle() on a hung open.
        void openPromise
          .then(
            (late) => {
              const lateId = late.tab.id
              if (lateId === undefined) return session.finish()
              void session.bind(lateId)
              ctx.log.add("tabs.create.aborted", { tabId: lateId, reason })
              return session.abort()
            },
            () => session.finish(),
          )
          .catch(() => undefined)
        return { ok: false, error: abortError(reason) }
      }
      opened = openResult
      if (opened.tab.id === undefined) throw new Error("Created tab has no id")
    } catch (error) {
      void session.finish()
      return { ok: false, error }
    }
    const tab = opened.tab
    const tabId = tab.id!
    // Bind the exact tab id immediately so a crash or failed abort-close has positive ownership proof in the WAL.
    const recorded = session.bind(tabId)
    const abort = (reason: "disconnected" | "timeout" | "persist") => {
      ctx.log.add("tabs.create.aborted", { tabId, reason })
      return session.abort()
    }
    const fail = (reason: "disconnected" | "timeout"): CommandOutcome => ({
      ok: false,
      error: abortError(reason),
      cleanup: () => abort(reason),
    })
    if (isDisconnected() || performance.now() >= deadline) return fail(isDisconnected() ? "disconnected" : "timeout")
    ctx.log.add("tabs.create.window", {
      tabId,
      windowId: tab.windowId,
      created: opened.created,
      rule: opened.rule,
      lastFocused: opened.lastFocused,
      normalWindows: opened.normalWindows,
    })
    session.configure(muted)
    // Persist the WAL tabId before waiting on load, leaving the reserved tail of the budget for commit.
    if (performance.now() < preCommitDeadline) await withTimeout(recorded, preCommitDeadline - performance.now())
    if (isDisconnected()) return fail("disconnected")
    if (url === "about:blank") await waitUntilLoaded(tabId, ctx.log, preCommitDeadline, isDisconnected)
    if (isDisconnected()) return fail("disconnected")
    // Durably persist tracking (without clearing explicit user claims) right before handing the reply to the open
    // socket, so a crash after send can never leave an exact-ID WAL marker without durable tracking.
    let dropReason: "disconnected" | "timeout" | "persist" = "disconnected"
    return {
      ok: true,
      // Where it went, so the agent knows its tabs' windows (and when a label spans several).
      result: {
        tabId,
        windowId: tab.windowId,
        rule: opened.rule,
        ...(opened.windows ? { windows: [...opened.windows] } : {}),
      },
      hook: {
        beforeSend: async () => {
          const remaining = deadline - performance.now()
          const committed = remaining > 0 ? await withTimeout(session.commit(), remaining) : TIMED_OUT
          if (committed === TIMED_OUT || performance.now() >= deadline) {
            dropReason = "timeout"
            throw abortError("timeout")
          }
          if (!committed) {
            dropReason = "persist"
            throw new Error("Failed to persist tab tracking")
          }
        },
        checkSend: () => {
          if (performance.now() >= deadline) {
            dropReason = "timeout"
            throw abortError("timeout")
          }
        },
        onSent: () => withTimeout(session.finish(), deadline - performance.now()).then(() => undefined),
        onDropped: () => abort(dropReason),
      },
    }
  }

  const run = async (
    method: Exclude<ExtensionCommand["method"], "tabs.create">,
    params: JsonObject | undefined,
    current: WebSocket,
  ): Promise<JsonObject> => {
    switch (method) {
      case "ping":
        // Invoking an extension API resets Chromium's 30 s MV3 service worker idle timer.
        if (typeof chrome.runtime.getPlatformInfo === "function") {
          await chrome.runtime.getPlatformInfo().catch(() => undefined)
        }
        return {}
      case "debugger.attach": {
        const tabId = number(params, "tabId")
        await ops.beforeAttach?.()
        const isRevoked = () => ops.isRevoked?.(tabId) === true
        const gen = ops.revocationGen?.(tabId) ?? 0
        const isStale = () => isRevoked() || (ops.revocationGen?.(tabId) ?? 0) !== gen
        const revokedError = () =>
          taggedError("Cannot attach to this target: the user took this tab back", { code: "unattachable" })
        if (isRevoked()) throw revokedError()
        acquire(ctx.attachingTabs, tabId)
        try {
          TabCleanup.touch(tabId)
          // A click's attach comes back here; a failure is told to the user instead of only returned to the relay.
          const clicked = ToolbarNotice.take(tabId)
          // How many foreign frames an evicting attach removed, so the relay can tell a dismissal from a plain attach.
          let evicted = 0
          try {
            if (params?.evict === true && ctx.pageStatuses.get(tabId)?.state !== "waiting") {
              acquire(evictingTabs, tabId)
              try {
                await AgentGroups.expandTab(tabId)
                if (isStale()) throw revokedError()
                evicted = await ops.evictForeignFrames(tabId)
                await sleep(45)
              } finally {
                if (release(evictingTabs, tabId)) void AgentGroups.settleTab(tabId)
              }
            }
            if (isStale()) throw revokedError()
            await DebuggerHub.attach(tabId)
            if (isStale()) {
              if (isRevoked()) await DebuggerHub.detach(tabId)
              throw revokedError()
            }
          } catch (error) {
            if (clicked && !isStale()) void ToolbarNotice.failed(tabId, error)
            throw error
          }
          if (clicked) void ToolbarNotice.clear(tabId)
          // Popups adopted while an agent worked in a lent tab weren't tracked by popups.ts; track them once attached.
          if (params?.agent === true) TabCleanup.track(tabId)
          ctx.relayTabs.add(tabId)
          ctx.notify()
          return params?.evict === true ? { evicted } : {}
        } finally {
          release(ctx.attachingTabs, tabId)
        }
      }
      case "debugger.detach": {
        const tabId = number(params, "tabId")
        let revoked: Promise<unknown> | undefined
        if (params?.takenBack === true) {
          if (ops.revoke) revoked = ops.revoke(tabId)
          else {
            ctx.revocationGen?.set(tabId, (ctx.revocationGen.get(tabId) ?? 0) + 1)
            ctx.revokedTabs?.add(tabId)
          }
        }
        ctx.forget(tabId)
        await DebuggerHub.detach(tabId)
        // A released agent tab stays as it is: grouped and tracked, so the idle-cleanup setting (never, or a
        // number of minutes) decides when it closes. A tab the user took back (the toolbar button) stays open as
        // theirs, even one an agent opened. Any other detach finishes with the tab.
        if (params?.release === true) await TabCleanup.touchAndFlush(tabId)
        else if (params?.takenBack === true) await ops.ungroup(tabId, { released: true })
        else await ops.ungroup(tabId, { finished: true })
        await revoked
        return {}
      }
      case "debugger.sendCommand":
        TabCleanup.touchForCommand(number(params, "tabId"), params?.method)
        return ops.sendCommand(params)
      case "tabs.windows":
        // The window each of an agent's tabs is in now. Only the tabs the relay names: nothing about other browsing.
        return {
          windows: await AgentWindow.windowsOf(
            Array.isArray(params?.tabIds) ? params.tabIds.filter((id): id is number => typeof id === "number") : [],
          ),
        }
      case "tabs.pages":
        // Where the relay's tabs are, for those it can't ask through the debugger (detached while a password
        // manager's prompt is open during a handoff). Only tabs it drives or waits on: nothing about other browsing.
        return {
          pages: await pagesOf(
            Array.isArray(params?.tabIds)
              ? params.tabIds.filter(
                  (id): id is number => typeof id === "number" && (ctx.relayTabs.has(id) || ctx.pageStatuses.has(id)),
                )
              : [],
          ),
        }
      case "tabs.focus": {
        const tabId = number(params, "tabId")
        if (ctx.pageStatuses.get(tabId)?.state !== "waiting") {
          throw new Error("Only a tab waiting on a handoff can be focused")
        }
        const tab = await chrome.tabs.update(tabId, { active: true }).catch(rethrowTabError)
        const windowId = tab?.windowId ?? (await chrome.tabs.get(tabId).catch(() => undefined))?.windowId
        if (windowId !== undefined) {
          await chrome.windows.update(windowId, { focused: true })
        }
        return {}
      }
      case "net.quiet": {
        // Whether a young document's network went quiet; `{armed: false}` when the tab isn't being watched.
        const disarm = params?.disarm === "always" ? "always" : params?.disarm === true || params?.disarm === "idle" ? "idle" : false
        return ops.netQuiet.query(
          number(params, "tabId"),
          typeof params?.quietMs === "number" ? params.quietMs : 0,
          typeof params?.maxMs === "number" ? Math.min(params.maxMs, NET_QUIET_MAX_MS) : 0,
          disarm,
        )
      }
      case "tabs.remove":
        await TabCleanup.closeAgentTab(number(params, "tabId")).catch(rethrowTabError)
        return {}
      case "tabs.keepOpen":
        TabCleanup.keepOpen(number(params, "tabId"), params?.keepOpen === true)
        return {}
      case "tabs.group":
        return {
          groupId: await ops
            .group(
              number(params, "tabId"),
              typeof params?.sessionId === "string" ? params.sessionId : undefined,
              current,
            )
            .catch(rethrowTabError),
        }
      case "tabs.ungroup": {
        const tabId = number(params, "tabId")
        // An older relay follows every debugging-bar cancel with this; a tab an agent opened stays grouped and tracked.
        if (ops.consumeCanceledUngroup(tabId)) return {}
        await ops.ungroup(tabId).catch(rethrowTabError)
        return {}
      }
      case "action.setAttached": {
        const tabId = number(params, "tabId")
        if (params?.attached === true) ctx.badges.set(tabId, { text: "ON", title: ATTACHED_TITLE })
        if (params?.attached !== true) ctx.badges.delete(tabId)
        ctx.badgesChanged()
        return {}
      }
      case "action.setBadge": {
        const tabId = number(params, "tabId")
        const value = typeof params?.text === "string" ? params.text : ""
        if (!value) ctx.badges.delete(tabId)
        // "ON" keeps our title, which says the toolbar button stops agents.
        if (value)
          ctx.badges.set(tabId, {
            text: value,
            ...(value === "ON"
              ? { title: ATTACHED_TITLE }
              : typeof params?.title === "string"
                ? { title: params.title }
                : {}),
          })
        ctx.badgesChanged()
        return {}
      }
      case "pageStatus.set": {
        const tabId = number(params, "tabId")
        const page = pageStatusFromJson(params?.status)
        if (!page) throw new Error("Invalid page status")
        const wasWaiting = ctx.pageStatuses.get(tabId)?.state === "waiting"
        ctx.pageStatuses.set(tabId, page)
        // An execute starting or ending counts as use, so idle time runs from the end of the last one.
        TabCleanup.touch(tabId)
        ctx.notify()
        // A handoff opens the agent's group so the user can find the tab; it folds up again afterwards.
        if (page.state === "waiting") void AgentGroups.expandTab(tabId)
        else if (wasWaiting) void AgentGroups.settleTab(tabId)
        await deliverPageStatus(tabId).catch(rethrowTabError)
        return {}
      }
      case "pageStatus.clear": {
        const tabId = number(params, "tabId")
        const wasWaiting = ctx.pageStatuses.get(tabId)?.state === "waiting"
        ctx.pageStatuses.delete(tabId)
        if (wasWaiting) void AgentGroups.settleTab(tabId)
        ctx.notify()
        await deliverPageStatus(tabId).catch(rethrowTabError)
        return {}
      }
      case "runtime.reload":
        ctx.log.add("runtime.reload")
        ctx.reload()
        return {}
      case "tabs.cleanup": {
        const minutes = typeof params?.idleMinutes === "number" ? Math.max(0, params.idleMinutes) : undefined
        const closed = await TabCleanup.cleanup(minutes === undefined ? {} : { minutes })
        return { closed: closed.map((tab) => ({ tabId: tab.tabId, title: tab.title, idleMinutes: tab.idleMinutes })) }
      }
      case "relay.settings": {
        // What the relay's environment fixes, shown on the status page. Only known values; anything else is dropped.
        const fixed = isJsonObject(params?.overrides) ? params.overrides : {}
        const next: RelayOverrides = {
          ...(fixed.agentWindow === "current" || fixed.agentWindow === "separate"
            ? { agentWindow: fixed.agentWindow }
            : {}),
          ...(fixed.humanInput === "on" || fixed.humanInput === "off" ? { humanInput: fixed.humanInput } : {}),
        }
        const labs = Array.isArray(fixed.labs) ? RELAY_LABS.filter((lab) => (fixed.labs as unknown[]).includes(lab)) : []
        if (labs.length) next.labs = labs
        const named = isJsonObject(params?.browser) ? params.browser : undefined
        ctx.info = {
          overrides: Object.keys(next).length ? next : undefined,
          autoUpdate: relayAutoUpdate(params?.autoUpdate),
          browser:
            typeof named?.id === "string" && typeof named.name === "string"
              ? { id: named.id, name: named.name }
              : undefined,
        }
        ctx.notify()
        return {}
      }
      // The relay's settings tool: the status page's settings, read or written through storage like the page's own.
      case "settings.get":
        return UserSettings.read()
      case "settings.set":
        return UserSettings.write(isJsonObject(params?.values) ? params.values : undefined)
      case "update.notice": {
        const summary = typeof params?.summary === "string" ? params.summary.slice(0, 200) : undefined
        const command = typeof params?.command === "string" ? params.command.slice(0, 1000) : undefined
        ctx.update = summary && command ? { summary, command } : undefined
        ctx.notify()
        return {}
      }
    }
  }

  const handle = async (current: WebSocket, data: string) => {
    const command = (() => {
      let parsed: unknown
      try {
        parsed = JSON.parse(data)
        return parseExtensionCommand(parsed)
      } catch (error) {
        ctx.log.add("command.invalid", { error: text(error), data: data.slice(0, 200) })
        current.send(JSON.stringify({ method: "log", params: { level: "error", message: text(error) } }))
        // A command this build doesn't know (an older or newer relay) still gets an answer, so the relay
        // doesn't wait for its timeout.
        if (isJsonObject(parsed) && typeof parsed.id === "number") {
          const message = text(error)
          const err =
            message === "Invalid extension command"
              ? { code: "unsupported" as const, ...(typeof parsed.method === "string" ? { op: parsed.method } : {}) }
              : { code: "protocol" as const, message }
          current.send(JSON.stringify({ id: parsed.id, error: message, err }))
        }
        return undefined
      }
    })()
    if (!command) return
    const begin = performance.now()
    const outcome: CommandOutcome =
      command.method === "tabs.create"
        ? await createTab(command.params, current).catch((error: unknown): CommandOutcome => ({ ok: false, error }))
        : await run(command.method, command.params, current).then(
            (result): CommandOutcome => ({ ok: true, result }),
            (error: unknown): CommandOutcome => ({ ok: false, error }),
          )
    const reply = outcome.ok ? { id: command.id, result: outcome.result } : errorReply(command.id, outcome.error)
    const ms = Math.round(performance.now() - begin)
    const failed = "error" in reply
    const cdpMethod = command.method === "debugger.sendCommand" ? command.params?.method : undefined
    if (cdpMethod !== undefined) {
      ctx.cdp.count++
      if (failed) ctx.cdp.errors++
    }
    // A `net.quiet` waits by design and comes with every settle: only a failure is worth a line.
    const routine = command.method === "ping" || command.method === "net.quiet"
    if ((!routine && cdpMethod === undefined) || failed || (ms >= SLOW_CDP && command.method !== "net.quiet"))
      ctx.log.add("command", {
        method: command.method,
        cdp: typeof cdpMethod === "string" ? cdpMethod : undefined,
        id: command.id,
        tabId: typeof command.params?.tabId === "number" ? command.params.tabId : undefined,
        ms,
        ok: !failed,
        error: failed ? reply.error : undefined,
      })
    const hook = outcome.ok ? outcome.hook : undefined
    const isOpen = () => ctx.socket === current && current.readyState === WebSocket.OPEN
    // Start deferred error cleanup synchronously, reply immediately so a hung close or storage write cannot push
    // an error past the command's deadline, and finish awaiting cleanup before handle() settles.
    const errorCleanup = outcome.ok ? undefined : outcome.cleanup?.()
    try {
      if (!isOpen()) {
        if (hook) await hook.onDropped()
        return
      }
      // A result larger than the relay accepts (a huge screenshot or response body) fails that one command instead of
      // closing the connection, which would fail every command in flight and make the relay reconnect.
      const serialized = serialize(reply)
      if (serialized === undefined) {
        const cleanup = hook?.onDropped()
        ctx.log.add("command.tooLarge", { method: command.method, id: command.id })
        const tooLarge = `Result too large to send (the limit is ${Math.floor(MAX_MESSAGE / 1048576)} MB). Request less data, for example a viewport screenshot instead of a full page.`
        try {
          current.send(JSON.stringify({ id: command.id, error: tooLarge, err: { code: "protocol", message: tooLarge } }))
        } finally {
          if (cleanup) await cleanup
        }
        return
      }
      if (hook) {
        try {
          await hook.beforeSend()
          hook.checkSend()
        } catch (error) {
          const cleanup = hook.onDropped()
          if (isOpen()) {
            try {
              current.send(JSON.stringify(errorReply(command.id, error)))
            } catch {
              // Socket closed while sending the error reply.
            }
          }
          await cleanup
          return
        }
        if (!isOpen()) {
          await hook.onDropped()
          return
        }
      }
      try {
        current.send(serialized)
      } catch {
        if (hook) await hook.onDropped()
        return
      }
      if (hook) await hook.onSent()
    } finally {
      if (errorCleanup) await errorCleanup
    }
  }

  return { handle }
}
