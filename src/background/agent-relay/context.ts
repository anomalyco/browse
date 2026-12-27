import { defaultRelayPort, type JsonObject, type PageStatus } from "../../agent-relay/protocol"
import type {
  AgentRelayState,
  AgentRelayStatus,
  AgentRelayUpdate,
  PairingSource,
  ProtocolSkew,
  RelayAutoUpdate,
  RelayOverrides,
} from "../../shared/protocol"
import { defaultDiscovered, shownRelayPort, type DiscoveredRelay } from "./discovered"
import type { AgentBadge, AgentRelayLog } from "./wire"

export type RelayInfo = {
  overrides: RelayOverrides | undefined
  autoUpdate: RelayAutoUpdate | undefined
  browser: { id: string; name: string } | undefined
}

export type RelayPairingState = {
  source: PairingSource
  skew: ProtocolSkew | undefined
  codeRejected: boolean
  unpacked: boolean
}

/** Shared state and core actions for one extension->relay link, passed across agent-relay/* modules. */
export type RelayContext = {
  readonly log: AgentRelayLog
  socket: WebSocket | undefined
  status: AgentRelayStatus
  host: string
  port: number
  /** No address set and no dev pin: the relay may move to a fallback port, and a failed connection may scan for it. */
  automatic: boolean
  /** How the current automatic port was learned, and whether a connection on it ever authenticated. */
  discovered: DiscoveredRelay
  generation: number
  reloading: boolean
  readonly cdp: { count: number; errors: number }
  readonly relayTabs: Set<number>
  /** Reference-counted tabs with a `debugger.attach` command currently in flight (before `relayTabs.add`). */
  readonly attachingTabs: Map<number, number>
  /** Tabs taken back while offline; blocks a stale reconnect `debugger.attach` until the user lends them again. */
  readonly revokedTabs: Set<number>
  /** Monotonic per-tab counter bumped on every take-back so in-flight attaches cannot publish after revocation. */
  readonly revocationGen: Map<number, number>
  readonly pageStatuses: Map<number, PageStatus>
  readonly badges: Map<number, AgentBadge>
  /** Sockets whose relay proved it holds this browser's token; nothing else is obeyed. */
  readonly trusted: WeakSet<WebSocket>
  /** Optional capabilities each authenticated relay advertised in `auth.challenge`. */
  readonly relayCapabilities: WeakMap<WebSocket, ReadonlySet<string>>
  /** Pairing state read by relaySnapshot() and diagnostics(), updated by handshake.ts. */
  readonly pairing: RelayPairingState
  /** Settings and identity reported by the connected relay (`relay.settings`), cleared on close. */
  info: RelayInfo
  update: AgentRelayUpdate | undefined
  /** The connection, once its relay has paired; events and data never go to an unpaired one. */
  open(): WebSocket | undefined
  /** Sends a message on the paired open socket; false if dropped, closed, or send threw. */
  send(message: JsonObject): boolean
  notify(): void
  badgesChanged(): void
  forget(tabId: number): void
  reload(): void
  resetAndConnect(reason: string, closeReason?: string): void
}

export const emptyRelayInfo = (): RelayInfo => ({
  overrides: undefined,
  autoUpdate: undefined,
  browser: undefined,
})

export const initialRelayState = () => ({
  socket: undefined as WebSocket | undefined,
  status: "offline" as AgentRelayStatus,
  host: "127.0.0.1",
  port: defaultRelayPort,
  automatic: true,
  discovered: defaultDiscovered,
  generation: 0,
  reloading: false,
  cdp: { count: 0, errors: 0 },
  relayTabs: new Set<number>(),
  attachingTabs: new Map<number, number>(),
  revokedTabs: new Set<number>(),
  revocationGen: new Map<number, number>(),
  pageStatuses: new Map<number, PageStatus>(),
  badges: new Map<number, AgentBadge>(),
  trusted: new WeakSet<WebSocket>(),
  relayCapabilities: new WeakMap<WebSocket, ReadonlySet<string>>(),
  pairing: {
    source: "none" as PairingSource,
    skew: undefined as ProtocolSkew | undefined,
    codeRejected: false,
    unpacked: false,
  },
  info: emptyRelayInfo(),
  update: undefined as AgentRelayUpdate | undefined,
})

export function relaySnapshot(ctx: RelayContext): AgentRelayState {
  const { source: pairing, skew, codeRejected, unpacked } = ctx.pairing
  const { overrides, autoUpdate, browser } = ctx.info
  const shownPort = shownRelayPort(ctx.automatic, ctx.discovered, ctx.port)
  return {
    status: ctx.status,
    pairing,
    tabs: Array.from(ctx.relayTabs, (tabId) => {
      const page = ctx.pageStatuses.get(tabId)
      return page ? { tabId, status: page } : { tabId }
    }),
    ...(ctx.update ? { update: ctx.update } : {}),
    ...(overrides ? { overrides } : {}),
    ...(autoUpdate ? { autoUpdate } : {}),
    ...(skew && ctx.status === "incompatible" ? { skew } : {}),
    ...(codeRejected ? { codeRejected: true } : {}),
    ...(unpacked ? { unpacked: true } : {}),
    ...(browser && ctx.status === "connected" ? { browser } : {}),
    relay: {
      address: `${ctx.host === "127.0.0.1" ? "localhost" : ctx.host}:${shownPort}`,
      remote: ctx.host !== "127.0.0.1",
    },
  }
}
