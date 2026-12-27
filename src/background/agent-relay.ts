// The link to the browse relay (ws://127.0.0.1:19988/extension). The relay runs agent sessions
// for the browse MCP server and the browse CLI (page tools, `execute` scripts, recordings, handoffs) and drives tabs
// through this extension; this module runs its commands. The wire protocol is in ../agent-relay/protocol.ts,
// the relay itself in rust/crates/browse-relay/.
import {
  checkoutReloadPrefix,
  extensionCapabilityToolbarIntent,
  extensionProtocolVersion,
  extensionReconnectAlarmPeriodMs,
  isJsonObject,
  unpackedExtensionId,
  type JsonObject,
} from "../agent-relay/protocol"
import {
  HUMAN_INPUT_KEY,
  IDLE_MINUTES_KEY,
  MUTE_TABS_KEY,
  humanInput,
  idleMinutesSetting,
  labToggle,
  muteTabs,
  RELAY_ADDRESS_KEY,
  type AgentRelayState,
  type AgentRelayStatus,
  type AutoUpdateMode,
  type LabToggle,
  type RelayLab,
  type RelaySettings,
} from "../shared/protocol"
import { relayLabs } from "../shared/features.gen"
import {
  closeCodeConflict,
  closeCodeHelloOrLiveness,
  closeCodeIncompatible,
  closeCodePairingFailed,
} from "../shared/wire"
import { createRelayCommands } from "./agent-relay/commands"
import { emptyRelayInfo, initialRelayState, relaySnapshot, type RelayContext } from "./agent-relay/context"
import { createRelayDebugger } from "./agent-relay/debugger"
import { discoveredKeys, discoveredRelay, isDeliberateClose, provenDiscovered } from "./agent-relay/discovered"
import { createRelayDiscovery, relayTarget } from "./agent-relay/discovery"
import { createRelayGrouping } from "./agent-relay/grouping"
import { AgentGroups } from "./agent-relay/groups"
import { createRelayHandshake } from "./agent-relay/handshake"
import { createAgentRelayLog, formatAgentRelayLog } from "./agent-relay/log"
import { createPendingClicks, isUnusableRelay } from "./agent-relay/pending-clicks"
import { createNetQuiet } from "./agent-relay/net-quiet"
import { installPopupAdoption } from "./agent-relay/popups"
import {
  ALARM,
  CLOSE_CODES,
  CONNECT_TIMEOUT,
  KEEPALIVE,
  PORT_KEY,
  retryDelay,
  serialize,
  STABLE_AFTER,
  STORAGE_TIMEOUT_MS,
  taggedError,
  text,
  TIMED_OUT,
  wireErrorOf,
  withTimeout,
  type AgentBadge,
} from "./agent-relay/wire"
import { DebuggerHub } from "./debugger-hub"
import { DebuggingBarNotice } from "./debugging-bar-notice"
import { HandoffNotice } from "./handoff-notice"
import { PageScripts } from "./page-scripts"
import { TabCleanup } from "./tab-cleanup"
import { ToolbarNotice } from "./toolbar-notice"

export type { AgentBadge }

declare const __OPENCODE_BROWSER_BUILD__: string

export function createAgentRelay(input: { changed: (state: AgentRelayState) => void; badgesChanged: () => void }) {
  let connectGen = 0
  let starting: Promise<void> | undefined
  const presenceSockets = new WeakSet<WebSocket>()
  let attempts = 0
  let retry: ReturnType<typeof setTimeout> | undefined
  let keepalive: ReturnType<typeof setInterval> | undefined
  let connectedAt: number | undefined
  /** Reference-counted tabs currently running `lendTab`, protecting them from concurrent cleanup. */
  const lendingTabs = new Map<number, number>()

  // Arms itself on an agent tab's main-frame commit; ctx.forget disarms it when the tab closes or detaches.
  const netQuiet = createNetQuiet({ isAgentTab: (tabId) => ctx.relayTabs.has(tabId) })
  const ctx: RelayContext = {
    log: createAgentRelayLog(),
    ...initialRelayState(),
    open: () => (ctx.socket?.readyState === WebSocket.OPEN && ctx.trusted.has(ctx.socket) ? ctx.socket : undefined),
    send: (message: JsonObject) => {
      const data = serialize(message)
      // The relay drops a connection that sends more than it accepts; a lost event is better than a reconnect loop.
      if (data === undefined) {
        ctx.log.add("event.dropped", { method: String(message.method) })
        return false
      }
      const socket = ctx.open()
      if (!socket) return false
      try {
        socket.send(data)
        return true
      } catch (error) {
        ctx.log.add("event.send.error", { method: String(message.method), error: text(error) })
        return false
      }
    },
    notify: () => input.changed(relaySnapshot(ctx)),
    badgesChanged: input.badgesChanged,
    forget: (tabId: number) => {
      netQuiet.forget(tabId)
      const known = ctx.relayTabs.delete(tabId)
      ctx.pageStatuses.delete(tabId)
      void HandoffNotice.clear(tabId)
      void ToolbarNotice.clear(tabId)
      if (known) ctx.notify()
    },
    reload: () => {
      if (ctx.reloading) return
      // Preserve attached tabs for the next worker, and allow a paired RPC to send its reply first.
      ctx.reloading = true
      DebuggerHub.freeze()
      setTimeout(() => {
        ctx.socket?.close(1000, "Extension reloading")
        chrome.runtime.reload()
      }, 50)
    },
    resetAndConnect: (reason: string, closeReason?: string) => {
      attempts = 0
      clearTimeout(retry)
      retry = undefined
      const prev = ctx.socket
      const dropReason = closeReason ?? (prev && presenceSockets.has(prev) ? "Superseded" : undefined)
      if (prev && dropReason !== undefined) {
        ctx.socket = undefined
        connectedAt = undefined
        clearInterval(keepalive)
        keepalive = undefined
        ctx.info = emptyRelayInfo()
        prev.close(1000, dropReason)
      }
      void connect(reason, { supersede: true })
    },
  }

  const pending = createPendingClicks(ctx)
  /** Tabs currently attached, mid-attach, mid-lend, or carrying a queued toolbar click. */
  const isTabClaimed = (tabId: number) =>
    ctx.relayTabs.has(tabId) ||
    ctx.attachingTabs.has(tabId) ||
    DebuggerHub.isAttaching(tabId) ||
    pending.has(tabId) ||
    lendingTabs.has(tabId)

  const setStatus = (next: AgentRelayStatus) => {
    if (ctx.status === next) return
    ctx.log.add("status", { from: ctx.status, to: next })
    ctx.status = next
    // Nothing can take a queued click then, and the badge would promise a handover that won't happen.
    if (isUnusableRelay(next)) void pending.dropIfUnusable()
    ctx.notify()
  }

  // The socket was refused, not trusted. Only reload files already installed in *our own* folder,
  // and only once per target (also if a broken build never picks up the new worker).
  const reloadCheckout = async (reason: string, mine: number) => {
    if (chrome.runtime.id !== unpackedExtensionId || !reason.startsWith(checkoutReloadPrefix)) return
    const build = reason.slice(checkoutReloadPrefix.length)
    if (!(Date.parse(build) > Date.parse(__OPENCODE_BROWSER_BUILD__))) return
    const file = await fetch(chrome.runtime.getURL("build.json"), { cache: "no-store" })
    if (!file.ok || (await file.json()).build !== build) return
    const key = "agentRelayReloadBuild"
    if ((await chrome.storage.local.get(key))[key] === build || ctx.generation !== mine) return
    await chrome.storage.local.set({ [key]: build })
    if (ctx.generation === mine) ctx.reload()
  }

  /**
   * Tabs an agent opened whose debugger the user canceled. An older relay still follows the detach with `tabs.ungroup`,
   * which must not close or ungroup them: they stay open, grouped and on the idle timer. The mark is consumed by that
   * command, or expires so it can never swallow a later, real ungroup.
   */
  const canceledAgentTabs = new Set<number>()
  const canceledAgentTabTtlMs = 10_000

  /**
   * The user dismissed the browser's debugging bar, which detaches the debugger from every tab at once. A tab the user
   * lent goes back to them: untracked by idle cleanup and out of the agent group, but open. A tab an agent opened stays
   * open, grouped and tracked, so idle cleanup closes it on the usual timer. The user hears about it once, not per tab.
   */
  const releaseCanceledTab = async (tabId: number) => {
    void DebuggingBarNotice.canceled()
    // A previous worker may have stored the tracking, so restore it before deciding who opened the tab. If that
    // fails, treat it as agent-opened: leaving it open is safer than letting idle cleanup close a tab the user lent.
    const agentOpened = await TabCleanup.isTracked(tabId).catch(() => true)
    ctx.forget(tabId)
    if (ctx.badges.delete(tabId)) ctx.badgesChanged()
    if (agentOpened) {
      await TabCleanup.touchAndFlush(tabId)
      canceledAgentTabs.add(tabId)
      setTimeout(() => canceledAgentTabs.delete(tabId), canceledAgentTabTtlMs)
    } else {
      TabCleanup.forget(tabId)
      await grouping.ungroup(tabId, { released: true }).catch((error: unknown) => {
        ctx.log.add("debugger.release.error", { tabId, error: text(error) })
      })
    }
    ctx.send({ method: "debugger.detached", params: { tabId, reason: "canceled_by_user" } })
  }

  /**
   * The user is lending this tab with the toolbar button. Stop treating it as a tab an agent opened, so idle cleanup
   * never closes it, and drop a cancel mark so the relay's follow-up `tabs.ungroup` only takes it out of the agent
   * group. Restore the stored tracking first: forgetting before a restore would let the stored entry come back.
   */
  const lendTab = async (tabId: number) => {
    await TabCleanup.isTracked(tabId).catch(() => undefined)
    TabCleanup.forget(tabId)
    canceledAgentTabs.delete(tabId)
  }

  /**
   * The user took this tab back with the toolbar button while the relay was unreachable. Detach and give it back
   * immediately (keeping an agent-opened tab open as the user's own, untracked by idle cleanup) so a reconnect can
   * never announce or re-attach it.
   */
  const revokeLocally = async (tabId: number) => {
    const saved = pending.revoke(tabId)
    ctx.forget(tabId)
    if (ctx.badges.delete(tabId)) ctx.badgesChanged()
    void chrome.tabs.sendMessage(tabId, { action: "page-status.clear" }).catch(() => undefined)
    await DebuggerHub.detach(tabId)
    await TabCleanup.isTracked(tabId).catch(() => undefined)
    TabCleanup.forget(tabId)
    await grouping.ungroup(tabId, { released: true }).catch((error: unknown) => {
      ctx.log.add("debugger.release.error", { tabId, error: text(error) })
    })
    await saved
  }

  // The relay-side settings apply as soon as they change; the relay answers with what its environment fixes.
  const relaySettingKeys = [HUMAN_INPUT_KEY, ...relayLabs.map((lab) => lab.key), IDLE_MINUTES_KEY]
  const sendSettings = async () => {
    if (!ctx.open()) return
    const stored = await chrome.storage.local.get(relaySettingKeys)
    const labs = {} as Record<RelayLab, LabToggle>
    const loggedLabs: Record<string, LabToggle> = {}
    for (const lab of relayLabs) {
      const value = labToggle(stored[lab.key])
      labs[lab.id] = value
      loggedLabs[lab.key] = value
    }
    const settings: RelaySettings = {
      humanInput: humanInput(stored[HUMAN_INPUT_KEY]),
      labs,
      idleMinutes: idleMinutesSetting(stored[IDLE_MINUTES_KEY]),
    }
    ctx.log.add("settings", {
      humanInput: settings.humanInput,
      ...loggedLabs,
      idleMinutes: settings.idleMinutes,
    })
    ctx.send({ method: "settings", params: settings })
  }

  const grouping = createRelayGrouping(ctx)
  const debuggerOps = createRelayDebugger(ctx)
  const discovery = createRelayDiscovery(ctx)
  const handshake = createRelayHandshake(ctx, {
    beforeAnnounce: () => restored,
    isPendingRelease: (tabId) => pending.get(tabId) === false,
    onAuthenticated: (current) => {
      // The status page's relay-side settings; an older relay ignores the event and keeps its defaults.
      void sendSettings()
      clearInterval(keepalive)
      keepalive = setInterval(() => {
        if (ctx.socket === current) ctx.send({ method: "pong" })
      }, KEEPALIVE)
      connectedAt = Date.now()
      ctx.discovered = provenDiscovered(ctx.discovered, ctx.port)
      discovery.noteAuthenticated()
      setStatus(ctx.pairing.skew ? "incompatible" : "connected")
      // Only the newest connection gets this far (verify checks ctx.socket === current).
      handshake.settle(ctx.generation)
      // Clicks that waited for the relay go now that it can take them.
      void pending.flush()
      void grouping.ungroupStale().catch((error: unknown) => ctx.log.add("ungroupStale.error", { error: text(error) }))
      // Protocol v3 has no completion barrier for Rust link_ready's independently spawned reconnect_owners
      // reattachments (which also keep transient failures for later reconnects), so tracked unattached tabs stay on
      // normal idle cleanup; only positively-owned, unreported create-WAL orphans are retried here, fenced to this
      // socket.
      if (!ctx.pairing.skew) {
        const isCurrent = () => ctx.socket === current && ctx.status === "connected" && current.readyState === WebSocket.OPEN
        void TabCleanup.reconcileCreates(isTabClaimed, { isCurrent })
          .then((closed) => {
            if (closed.length) ctx.log.add("worker.reconcile", { closedOrphans: closed.length })
          })
          .catch(() => undefined)
      }
    },
  })
  const commands = createRelayCommands(ctx, {
    sendCommand: debuggerOps.sendCommand,
    evictForeignFrames: debuggerOps.evictForeignFrames,
    group: grouping.group,
    ungroup: grouping.ungroup,
    consumeCanceledUngroup: (tabId) => canceledAgentTabs.delete(tabId),
    isTabClaimed,
    beforeAttach: () => requireRestored(STORAGE_TIMEOUT_MS),
    isRevoked: (tabId) => ctx.revokedTabs.has(tabId),
    revocationGen: (tabId) => ctx.revocationGen.get(tabId) ?? 0,
    revoke: (tabId) => pending.revoke(tabId),
    netQuiet,
  })

  const connect = (reason: string, options?: { supersede?: boolean }) => {
    if (starting && !options?.supersede) return starting
    const gen = ++connectGen
    // start() finishes once the WebSocket is created; bound its pre-socket reads so a hung storage call cannot wedge
    // `starting` forever or silently drop reconnects.
    const run = withTimeout(start(reason, gen), CONNECT_TIMEOUT)
      .then((outcome) => {
        if (outcome === TIMED_OUT && gen === connectGen) {
          connectGen++
          ctx.log.add("connect.timeout", { phase: "prepare", ms: CONNECT_TIMEOUT })
          schedule(false, false)
        }
      })
      .catch((error: unknown) => {
        if (gen === connectGen) {
          ctx.log.add("connect.error", { error: text(error) })
          schedule(false, false)
        }
      })
      .finally(() => {
        if (starting === run) starting = undefined
      })
    starting = run
    return run
  }

  /** Capped exponential backoff with jitter; the alarm keeps trying while the worker sleeps. A socket that never opened
   * costs nothing to retry, so that backoff stays short; one that opened then failed keeps the longer cap. */
  const schedule = (quiet = false, opened = true) => {
    clearTimeout(retry)
    const delay = retryDelay(attempts, opened)
    attempts = Math.min(attempts + 1, 16)
    if (!quiet) ctx.log.add("retry", { ms: delay, attempt: attempts })
    retry = setTimeout(() => {
      retry = undefined
      void connect("backoff")
    }, delay)
  }

  const start = async (reason: string, gen: number) => {
    const currentGen = () => gen === connectGen
    if (!currentGen()) return
    if (reason !== "startup") void ensureRestored()
    if (ctx.socket && ctx.socket.readyState <= WebSocket.OPEN) {
      if (ctx.open() && ctx.status === "connected") void pending.flush()
      return
    }
    clearTimeout(retry)
    retry = undefined
    // An unpacked build's pairing file names the relay's port when it isn't 19988 (cli/src/relay/port.ts).
    await handshake.pairingHint(currentGen)
    if (!currentGen()) return
    const stored = await chrome.storage.local.get([PORT_KEY, RELAY_ADDRESS_KEY, ...discoveredKeys])
    if (!currentGen()) return
    // An address the user set (or the PORT_KEY dev pin), else this one: 19988, or the port a hint or scan found.
    const target = relayTarget(stored)
    const previous = `${ctx.host}:${ctx.port}`
    ctx.host = target.host
    ctx.port = target.port
    ctx.automatic = target.automatic
    ctx.discovered = discoveredRelay(stored)
    if (`${ctx.host}:${ctx.port}` !== previous) ctx.notify()
    if (ctx.socket && ctx.socket.readyState <= WebSocket.OPEN) return
    // Without a credential announce only the protocol and that pairing is needed. No identity, tabs or
    // commands on this socket. A sleeping worker repeats this presence on the regular reconnect alarm.
    const using = await handshake.credential(currentGen)
    if (!currentGen()) return
    const presenceOnly = using === undefined
    if (presenceOnly) {
      if (ctx.status !== "unpaired") ctx.log.add("pairing.missing")
      setStatus("unpaired")
    }
    // Gather hello metadata before opening the socket so slow storage/crypto does not burn the relay's 10 s deadline.
    const prepared = using ? await handshake.prepareHello(using, currentGen) : undefined
    if (!currentGen() || (!presenceOnly && !prepared)) return
    if (ctx.socket && ctx.socket.readyState <= WebSocket.OPEN) return
    const url = `ws://${ctx.host}:${ctx.port}/extension`
    const mine = ++ctx.generation
    // While no relay runs, attempts repeat until one starts; log the first ones of a streak, not every poll.
    const quiet = ctx.status === "offline" && attempts > 1
    if (!quiet) ctx.log.add("connect", { host: ctx.host, port: ctx.port, attempt: attempts, reason, generation: mine })
    const current = new WebSocket(url)
    if (presenceOnly) presenceSockets.add(current)
    ctx.socket = current
    let openedAt: number | undefined
    // A relay that accepts the TCP connection but never answers would otherwise hold this attempt forever.
    const timeout = setTimeout(() => {
      if (current.readyState !== WebSocket.CONNECTING) return
      ctx.log.add("connect.timeout", { port: ctx.port, ms: CONNECT_TIMEOUT })
      current.close()
    }, CONNECT_TIMEOUT)
    let presenceTimer: ReturnType<typeof setTimeout> | undefined
    current.onopen = () => {
      clearTimeout(timeout)
      if (ctx.socket !== current) return
      openedAt = Date.now()
      ctx.log.add("open", { port: ctx.port, generation: mine })
      // Older relays require hello first. Detect them before either side tries an incompatible code exchange.
      current.send(
        JSON.stringify({
          method: "protocol",
          params: { protocolVersion: extensionProtocolVersion, ...(presenceOnly ? { unpaired: true } : {}) },
        }),
      )
      if (presenceOnly) {
        presenceTimer = setTimeout(() => {
          if (ctx.socket === current && current.readyState === WebSocket.OPEN) current.close(1000, "Presence sent")
        }, CONNECT_TIMEOUT)
        return
      }
      try {
        handshake.hello(current, prepared!)
      } catch (error: unknown) {
        ctx.log.add("hello.error", { error: text(error) })
        current.close(1011, "Handshake failed")
      }
    }
    current.onmessage = (event) => {
      if (ctx.socket !== current || presenceOnly || typeof event.data !== "string") return
      if (ctx.trusted.has(current)) void commands.handle(current, event.data)
      else
        void handshake.verify(current, event.data).catch((error: unknown) => {
          ctx.log.add("pairing.error", { error: text(error) })
          current.close(closeCodePairingFailed, "Relay failed pairing")
        })
    }
    current.onclose = (event) => {
      clearTimeout(timeout)
      clearTimeout(presenceTimer)
      current.onopen = current.onmessage = current.onclose = null
      if (ctx.socket !== current) return
      ctx.socket = undefined
      const wasConnectedAt = connectedAt
      connectedAt = undefined
      clearInterval(keepalive)
      keepalive = undefined
      const lasted = openedAt === undefined ? undefined : Date.now() - openedAt
      // Only an authenticated connection counts as stable; a 10 s handshake timeout must still back off.
      if (wasConnectedAt !== undefined && Date.now() - wasConnectedAt >= STABLE_AFTER) attempts = 0
      if (!quiet || openedAt !== undefined)
        ctx.log.add("close", {
          code: event.code,
          meaning: CLOSE_CODES[event.code],
          reason: event.reason || undefined,
          clean: event.wasClean,
          opened: openedAt !== undefined,
          ms: lasted,
        })
      ctx.info = emptyRelayInfo()
      // Only a refusal (4006) during pairing counts; a relay that wasn't there yet gets the same try next time.
      handshake.onCloseRefusal(current, event.code)
      if (event.code === closeCodeHelloOrLiveness && event.reason === "Extension hello required") {
        ctx.pairing.skew = "update-cli"
        setStatus("incompatible")
      } else if (event.code === closeCodeIncompatible) {
        // A newer relay names the side that's behind: "Extension protocol incompatible: extension-newer".
        ctx.pairing.skew = /extension-newer/.test(event.reason)
          ? "update-cli"
          : /extension-older/.test(event.reason)
            ? "update-extension"
            : undefined
        setStatus("incompatible")
        if (!ctx.trusted.has(current) && new URL(current.url).hostname === "127.0.0.1")
          void reloadCheckout(event.reason, mine).catch(() => {
            /* Missing or incomplete build: keep the manual step. */
          })
      } else if (presenceOnly) setStatus("unpaired")
      else if (event.code === closeCodeConflict) setStatus("conflict")
      else if (event.code === closeCodePairingFailed) setStatus("untrusted")
      // A missing relay is normal until an agent's browse tools (or the browse CLI) start one.
      else setStatus(openedAt === undefined ? "offline" : "connecting")
      // Still unpaired, but a presence that never opened reached no relay: Connect reports that, not a relay that answered.
      handshake.settle(mine, presenceOnly && openedAt === undefined ? "offline" : undefined)
      // One rate-limited scan may find a relay that moved to a fallback port (cli/src/relay/port.ts).
      const missed = presenceOnly ? () => undefined : () => schedule(quiet && openedAt === undefined, openedAt !== undefined)
      if (discovery.afterClose({ trusted: ctx.trusted.has(current), deliberate: isDeliberateClose(event.code, event.reason), code: event.code }, missed))
        return
      if (!presenceOnly) schedule(quiet && openedAt === undefined, openedAt !== undefined)
    }
  }

  // Listeners live as long as the worker, not a connection, so reconnects never add more.
  chrome.debugger.onEvent.addListener((source, method, params) => {
    if (source.tabId === undefined || !ctx.relayTabs.has(source.tabId)) return
    // Chromium's chrome.debugger.onDetach never fires for flattened child OOPIF sessions; reject their in-flight
    // commands on Target.detachedFromTarget so they fail immediately instead of hanging until timeout.
    if (method === "Target.detachedFromTarget" && isJsonObject(params) && typeof params.sessionId === "string")
      debuggerOps.onDetached(source.tabId, params.sessionId)
    ctx.send({
      method: "debugger.event",
      params: {
        tabId: source.tabId,
        method,
        params: isJsonObject(params) ? params : {},
        ...(source.sessionId === undefined ? {} : { sessionId: source.sessionId }),
      },
    })
  })
  chrome.debugger.onDetach.addListener((source, reason) => {
    const tabId = source.tabId
    if (tabId === undefined) return
    const sessionId = (source as chrome.debugger.DebuggerSession).sessionId
    // Commands in flight never get their callbacks now; fail them before anything else.
    debuggerOps.onDetached(tabId, sessionId, reason)
    if (ctx.reloading || !ctx.relayTabs.has(tabId)) return
    ctx.log.add("debugger.detached", { tabId, reason, sessionId })
    if (sessionId !== undefined) {
      ctx.send({ method: "debugger.detached", params: { tabId, reason, sessionId } })
      return
    }
    if (reason === "target_closed") {
      void debuggerOps.recover(tabId, reason)
      return
    }
    if (reason === "canceled_by_user") {
      void releaseCanceledTab(tabId)
      return
    }
    ctx.forget(tabId)
    ctx.send({ method: "debugger.detached", params: { tabId, reason } })
  })
  chrome.tabs.onUpdated.addListener((tabId, change) => {
    if (change.url && ctx.relayTabs.has(tabId)) void grouping.renameForPage(tabId, change.url)
    if (change.groupId !== undefined) grouping.recountShared()
  })
  chrome.tabs.onAttached.addListener(() => grouping.recountShared())
  chrome.tabGroups.onRemoved.addListener(grouping.onGroupRemoved)
  // Group ids don't survive a browser restart.
  chrome.runtime.onStartup.addListener(grouping.onBrowserStartup)
  chrome.tabs.onDetached.addListener(() => grouping.recountShared())
  // Never close a tab while its agent runs a script on it, waits for the user there, or records it.
  const busy = (tabId: number) => {
    const state = ctx.pageStatuses.get(tabId)?.state
    return state === "waiting" || state === "running"
  }
  TabCleanup.guard(busy)
  TabCleanup.guard(
    (tabId) => ctx.attachingTabs.has(tabId) || DebuggerHub.isAttaching(tabId) || pending.has(tabId) || lendingTabs.has(tabId),
  )
  PageScripts.keepWhileBusy(busy)
  AgentGroups.keepOpenWhile((tabId) => ctx.pageStatuses.get(tabId)?.state === "waiting")
  const tabRemoved = (tabId: number) => {
    canceledAgentTabs.delete(tabId)
    if (ctx.relayTabs.has(tabId)) ctx.log.add("tab.removed", { tabId })
    ctx.forget(tabId)
    pending.onTabClosed(tabId)
    if (ctx.badges.delete(tabId)) ctx.badgesChanged()
    ctx.send({ method: "tabs.removed", params: { tabId } })
    grouping.recountShared()
  }
  chrome.tabs.onRemoved.addListener((tabId) => tabRemoved(tabId))
  // A tab Chrome swaps for another (a discard, a prerender) gets a new id and no onRemoved for the old one, which
  // the relay would otherwise keep as a target that answers "No tab with given id".
  chrome.tabs.onReplaced.addListener((_addedTabId, removedTabId) => tabRemoved(removedTabId))
  chrome.alarms.onAlarm.addListener((alarm) => {
    // A suspended worker restarts with no pending timer, so this only helps a live worker skip a backoff timer still
    // waiting. connect() reuses a socket that's still connecting or open, so this can't stack connections.
    if (alarm.name === ALARM) void connect("alarm")
  })
  chrome.storage.onChanged.addListener((changes, area) => {
    const relaySetting = relaySettingKeys.some((key) => key in changes)
    if (area === "local" && relaySetting)
      void sendSettings()
    if (area === "local" && MUTE_TABS_KEY in changes)
      void TabCleanup.setMuted(muteTabs(changes[MUTE_TABS_KEY]?.newValue) === "on").catch(() => undefined)
  })
  // A code entered on the status page, a new relay address or a new name takes effect on a fresh connection.
  chrome.storage.onChanged.addListener(handshake.onPairingStorageChanged)
  installPopupAdoption(ctx, { countShared: grouping.countShared })
  void chrome.alarms.create(ALARM, { periodInMinutes: extensionReconnectAlarmPeriodMs / 60_000 })
  // Shared startup barrier: clicks, handshake announcements, and attaches wait until both prior debugger
  // attachments and persisted pending clicks/revocations are restored and every restored release is cleaned up.
  const debuggerRestored = DebuggerHub.restore().catch((error: unknown) => ctx.log.add("restore.error", { error: text(error) }))
  let restoreFailed = false
  const startRestore = () => {
    restoreFailed = false
    const run = Promise.all([debuggerRestored, pending.restore()])
      .then(async () => {
        const releases = new Set<number>([...ctx.revokedTabs, ...pending.releases()])
        for (const tabId of DebuggerHub.attachedTabs()) {
          if (!releases.has(tabId)) ctx.relayTabs.add(tabId)
        }
        // Replay cleanup for every restored release, not only still-attached tabs: a prior worker may have stopped
        // after persisting the debugger detach but before forgetting/ungrouping an agent-opened tab.
        await Promise.all(Array.from(releases, (tabId) => withTimeout(revokeLocally(tabId), STORAGE_TIMEOUT_MS)))
      })
      .catch((error: unknown) => {
        restoreFailed = true
        ctx.log.add("restore.error", { phase: "pending", error: text(error) })
        throw error
      })
    void run.catch(() => undefined)
    return run
  }
  let restored = startRestore()
  const ensureRestored = () => {
    if (restoreFailed) restored = startRestore()
    return restored
  }
  const requireRestored = async (ms: number) => {
    try {
      if ((await withTimeout(restored, ms)) === TIMED_OUT) {
        throw taggedError("Cannot attach to this target: startup revocation restore timed out", { code: "timeout", ms })
      }
    } catch (error: unknown) {
      if (wireErrorOf(error)) throw error
      throw taggedError(`Cannot attach to this target: offline take-back state unavailable (${text(error)})`, {
        code: "timeout",
        ms,
      })
    }
  }
  void debuggerRestored
    .then(async () => {
      const outcome = await withTimeout(restored.then(() => true as const, () => false as const), CONNECT_TIMEOUT)
      if (outcome === TIMED_OUT) {
        // Fail closed: do not adopt restored tabs while queued offline take-backs cannot be read.
        ctx.log.add("restore.timeout", { phase: "pending", ms: CONNECT_TIMEOUT })
      }
      // Untracked tabs with a recorded tabId from a stopped or aborted create: the relay never learned of them.
      // Tracked unattached tabs are left alone until a relay sync barrier exists (otherwise normal idle cleanup).
      const reconciled = await withTimeout(TabCleanup.reconcileCreates(isTabClaimed).catch(() => []), CONNECT_TIMEOUT)
      const orphans = reconciled === TIMED_OUT ? [] : reconciled
      ctx.log.add("worker.start", { restoredTabs: ctx.relayTabs.size, ...(orphans.length ? { closedOrphans: orphans.length } : {}) })
    })
    .then(() => connect("startup"))

  return {
    state: () => relaySnapshot(ctx),
    /** The toolbar badge for a tab: a click waiting for the relay says so until it goes, or is taken back. */
    badge: (tabId: number) => pending.badge(tabId) ?? ctx.badges.get(tabId),
    /** The user lets agents use this tab, or stops them (the toolbar button); toggles. */
    async attachTab(tabId: number) {
      ctx.log.add("attach.requested", { tabId, connected: !!ctx.open() })
      // Wait (bounded) for both prior attachments and the stored queue so a cold-worker click never misclassifies an
      // attached tab as a new lend, and never blocks forever if restoration hangs or fails.
      const restoredOk = await requireRestored(STORAGE_TIMEOUT_MS).then(
        () => true,
        (error: unknown) => {
          ctx.log.add("restore.error", { phase: "attachTab", tabId, error: text(error) })
          return false
        },
      )
      if (!restoredOk) {
        if (ctx.relayTabs.has(tabId) || ctx.attachingTabs.has(tabId) || DebuggerHub.attachedTabs().includes(tabId)) {
          await withTimeout(revokeLocally(tabId), STORAGE_TIMEOUT_MS)
          const socket = ctx.open()
          if (socket && ctx.status === "connected" && ctx.relayCapabilities.get(socket)?.has(extensionCapabilityToolbarIntent)) {
            ctx.send({ method: "toolbar.clicked", params: { tabId, lending: false } })
          }
        }
        return
      }
      // A lend makes the tab the user's again; do that before the relay answers the click with `tabs.ungroup`, which
      // must leave a lent tab open. A take-back (the tab is already an agent tab, or a queued lend) keeps tracking.
      // A queued lend not sent yet: a second click cancels it. A queued take-back was already detached locally, so a
      // second click falls through to re-lend the tab (replacing the pending release once allowed).
      if (pending.get(tabId) === true && pending.cancel(tabId)) return
      const lending = !ctx.relayTabs.has(tabId) && !ctx.attachingTabs.has(tabId)
      const trySend = (): { status: "sent" | "not-ready" | "failed"; socket?: WebSocket } => {
        const socket = ctx.open()
        if (!socket || ctx.status !== "connected") return { status: "not-ready" }
        const supportsIntent = ctx.relayCapabilities.get(socket)?.has(extensionCapabilityToolbarIntent) === true
        const waiting = ctx.pageStatuses.get(tabId)?.state === "waiting"
        const wasRevoked = lending && ctx.revokedTabs.delete(tabId)
        // Send explicit intent for non-handoff releases and explicit re-lends of revoked tabs; keep handoff clicks and
        // unattached non-revoked clicks bare so handoffs continue, dropped-debugger agent tabs can still be stopped,
        // and a rapid second click before debugger.attach arrives cancels the relay's pending UserLend.
        const intent =
          !supportsIntent || waiting ? undefined : !lending ? false : wasRevoked || pending.get(tabId) === false ? true : undefined
        const params: JsonObject = intent === undefined ? { tabId } : { tabId, lending: intent }
        if (lending) ToolbarNotice.expect(tabId)
        if (ctx.send({ method: "toolbar.clicked", params })) {
          if (wasRevoked) pending.persistRevoked()
          if (lending && pending.get(tabId) === false) pending.cancel(tabId)
          return { status: "sent", socket }
        }
        if (wasRevoked) ctx.revokedTabs.add(tabId)
        if (lending) ToolbarNotice.take(tabId)
        return { status: "failed", socket }
      }
      if (lending) {
        // The user clicked to keep an agent-opened tab, so take it off idle cleanup even if the page can't be queued.
        lendingTabs.set(tabId, (lendingTabs.get(tabId) ?? 0) + 1)
        try {
          await lendTab(tabId)
        } finally {
          const remaining = (lendingTabs.get(tabId) ?? 1) - 1
          if (remaining > 0) lendingTabs.set(tabId, remaining)
          else lendingTabs.delete(tabId)
        }
      }
      // A click that reaches the relay always goes through: the relay may still hold the tab as an agent's after Chrome
      // dropped its debugger (a navigation to chrome://, say), and the button must stay able to stop that agent. If
      // the socket closed while awaiting lendTab or send() returned false, fall through to queue it instead of
      // silently dropping it.
      let attempt = trySend()
      if (attempt.status === "sent") return
      if (lending) {
        // A page that can't be attached can't be queued either; say why now instead of after a reconnect.
        const blocked = await ToolbarNotice.unavailable(tabId)
        if (blocked) {
          ctx.log.add("attach.unavailable", { tabId, reason: blocked })
          return
        }
      }
      // This click woke a worker that was still starting, and the connection check may have found the browser unpaired
      // or the relay too old while the page was judged. Such a relay never takes a queued click back; the next click
      // opens the setup page.
      if (isUnusableRelay(ctx.status)) {
        if (!lending) await revokeLocally(tabId)
        ctx.log.add("attach.dropped", { reason: ctx.status, tabs: 1 })
        return
      }
      // If the same socket finished authenticating or a new connection came up while judging the page,
      // send on it directly instead of queueing after onAuthenticated's flush already ran.
      if (attempt.status === "not-ready" || ctx.open() !== attempt.socket) {
        attempt = trySend()
        if (attempt.status === "sent") return
        if (isUnusableRelay(ctx.status)) {
          if (!lending) await revokeLocally(tabId)
          ctx.log.add("attach.dropped", { reason: ctx.status, tabs: 1 })
          return
        }
      }
      if (!lending) {
        // Queue and clear local state synchronously before the first await so a concurrent reconnect sees both.
        const revoking = revokeLocally(tabId)
        pending.queue(tabId, false)
        await revoking
      } else {
        pending.queue(tabId, true)
      }
      // A failed send on a socket still reporting OPEN would make connect() no-op and strand the queued click.
      if (attempt.status === "failed" && attempt.socket && ctx.socket === attempt.socket && attempt.socket.readyState <= WebSocket.OPEN) {
        ctx.resetAndConnect("attach", "Send failed")
        return
      }
      attempts = 0
      void connect("attach")
    },
    /**
     * Content-script messages. Returns undefined when the message isn't for the relay link, true when
     * the answer comes later through sendResponse (keep the channel open), and false when it was handled.
     */
    runtimeMessage(message: unknown, sender: chrome.runtime.MessageSender, _sendResponse: (response: unknown) => void) {
      if (!isJsonObject(message)) return undefined
      const tabId = sender.tab?.id
      if (message.action === "page-status.ready") {
        if (typeof tabId === "number") {
          // A tab whose debugger another extension's frame detached (the relay keeps it) still waits for its status;
          // only a tab the extension still holds is asked for one.
          const page = ctx.pageStatuses.get(tabId)
          if (page)
            void chrome.tabs
              .sendMessage(tabId, { action: "page-status.set", status: HandoffNotice.forPage(tabId, page) })
              .catch(() => undefined)
          if (ctx.relayTabs.has(tabId)) ctx.send({ method: "pageStatus.requested", params: { tabId } })
        }
        return false
      }
      if (message.action === "handoff.complete") {
        if (typeof tabId === "number" && typeof message.handoffId === "string") {
          ctx.log.add("handoff.completed", { tabId, from: "page" })
          ctx.send({ method: "handoff.completed", params: { tabId, handoffId: message.handoffId } })
        }
        return false
      }
      return undefined
    },
    connectTo: handshake.connectTo,
    /** The status page's update setting; the relay keeps it (an older relay ignores it). */
    setAutoUpdate(mode: AutoUpdateMode) {
      if (!ctx.open()) return
      ctx.log.add("settings", { autoUpdate: mode })
      ctx.send({ method: "settings", params: { autoUpdate: mode } })
    },
    pairLink: handshake.pairLink,
    reconnect: handshake.reconnect,
    /** A plain-text report for bug reports: versions, connection state, tabs, and the recent log. */
    async diagnostics() {
      const entries = await ctx.log.entries()
      const manifest = chrome.runtime.getManifest()
      return [
        "browse diagnostics",
        `extension: ${manifest.version} (${chrome.runtime.id})`,
        `browser: ${navigator.userAgent}`,
        `relay: ws://${ctx.host}:${ctx.port}/extension, protocol ${extensionProtocolVersion}`,
        `pairing: ${ctx.pairing.source}`,
        `status: ${ctx.status}${connectedAt ? ` since ${new Date(connectedAt).toISOString()}` : ""}`,
        `reconnect attempts: ${attempts}${retry ? " (retry scheduled)" : ""}`,
        `cdp commands: ${ctx.cdp.count} (${ctx.cdp.errors} failed)`,
        `agent tabs: ${
          Array.from(ctx.relayTabs, (tabId) => {
            const page = ctx.pageStatuses.get(tabId)
            return page ? `${tabId} ${page.state}${page.readOnly ? " read-only" : ""}` : String(tabId)
          }).join(", ") || "none"
        }`,
        `generated: ${new Date().toISOString()}`,
        "",
        `log (last ${entries.length}):`,
        formatAgentRelayLog(entries),
      ].join("\n")
    },
  }
}
