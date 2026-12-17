import { beforeEach, describe, expect, test } from "bun:test"
import { STATUS_PORT, type AgentRelayState, type FromStatusPage, type ToStatusPage } from "../../src/shared/protocol"
import { statusDetail } from "../../src/status/describe"
import { installChrome, settle, StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// Browser-wide active indicator (src/background/index.ts) and Settings disconnect (tabs.disconnectAll):
// attached tabs keep ON/RUN/WAIT badges with the default icon, unattached tabs (and newly opened tabs) show the subtle
// green-dot active icon with empty badge text and active-count tooltip while >=1 tab is attached, and everything
// reverts to the default icon/tooltip when the last tab detaches or tabs.disconnectAll runs. Run by ../isolated.test.ts.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string; __OPENCODE_BROWSER_TEST_HOOKS__?: boolean }).__OPENCODE_BROWSER_BUILD__ = "test"
;(globalThis as { __OPENCODE_BROWSER_TEST_HOOKS__?: boolean }).__OPENCODE_BROWSER_TEST_HOOKS__ = false

const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19931
const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })

const DEFAULT_ICON = { 16: "icons/icon-16.png", 32: "icons/icon-32.png" }
const ACTIVE_ICON = { 16: "icons/icon-active-16.png", 32: "icons/icon-active-32.png" }
const DEFAULT_TITLE = "OpenCode Browse · Click to let agents use this tab"

const action = {
  globalIcon: undefined as unknown,
  globalBadgeText: undefined as string | undefined,
  globalBadgeColor: undefined as string | undefined,
  globalTitle: undefined as string | undefined,
  tabIcon: new Map<number, unknown>(),
  tabBadgeText: new Map<number, string>(),
  tabBadgeColor: new Map<number, string>(),
  tabTitle: new Map<number, string>(),
}

type Menu = { id: string; title: string; enabled?: boolean; contexts: string[] }
const menus = new Map<string, Menu>()
const menuClick = new StubEvent()
let settingsOpened = 0
Object.assign(stub.chrome.runtime, { openOptionsPage: async () => { settingsOpened++ } })
Object.assign(stub.chrome, {
  contextMenus: {
    onClicked: menuClick,
    async removeAll() { menus.clear() },
    create(item: Menu) { menus.set(item.id, item) },
    async update(id: string, changes: Partial<Menu>) { Object.assign(menus.get(id)!, changes) },
  },
})

const detachedByHub: number[] = []
const pageMessages: { tabId: number; message: unknown }[] = []

const stubAction = (stub.chrome as unknown as { action: { onClicked: StubEvent } }).action
;(stub.chrome as unknown as { action: unknown }).action = {
  onClicked: stubAction.onClicked,
  async setIcon(details: { tabId?: number; path?: unknown }) {
    if (details.tabId === undefined) action.globalIcon = details.path
    else action.tabIcon.set(details.tabId, details.path)
  },
  async setBadgeText(details: { tabId?: number; text?: string }) {
    if (details.tabId === undefined) action.globalBadgeText = details.text ?? ""
    else action.tabBadgeText.set(details.tabId, details.text ?? "")
  },
  async setBadgeBackgroundColor(details: { tabId?: number; color?: string }) {
    if (details.tabId === undefined) action.globalBadgeColor = details.color
    else action.tabBadgeColor.set(details.tabId, details.color ?? "")
  },
  async setBadgeTextColor() {},
  async setTitle(details: { tabId?: number; title?: string }) {
    if (details.tabId === undefined) action.globalTitle = details.title
    else action.tabTitle.set(details.tabId, details.title ?? "")
  },
}

const realDetach = stub.chrome.debugger.detach as (target: { tabId?: number }) => Promise<void>
;(stub.chrome.debugger as unknown as { detach: unknown }).detach = async (target: { tabId?: number }) => {
  if (target.tabId !== undefined) detachedByHub.push(target.tabId)
  return realDetach(target)
}
;(stub.chrome.tabs as unknown as { sendMessage: unknown }).sendMessage = async (tabId: number, message: unknown) => {
  pageMessages.push({ tabId, message })
  return undefined
}

await stub.chrome.storage.local.set({ agentRelayPort: PORT, agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN } })
await import("../../src/background/index")
const { TabCleanup } = await import("../../src/background/tab-cleanup")

const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent

// Connect a fake settings page port to observe AgentRelayState and send FromStatusPage commands.
const portMessages: ToStatusPage[] = []
const portOnMessage = new StubEvent()
const portOnDisconnect = new StubEvent()
const settingsPort = {
  name: STATUS_PORT,
  sender: {
    id: stub.chrome.runtime.id,
    url: `chrome-extension://${stub.chrome.runtime.id}/settings.html`,
    origin: `chrome-extension://${stub.chrome.runtime.id}`,
  },
  onMessage: portOnMessage,
  onDisconnect: portOnDisconnect,
  postMessage(message: ToStatusPage) {
    portMessages.push(message)
  },
}
event("runtime.onConnect").emit(settingsPort)

const latestState = (): AgentRelayState | undefined => {
  for (let i = portMessages.length - 1; i >= 0; i--) {
    const msg = portMessages[i]!
    if (msg.type === "agents") return msg.state
  }
  return undefined
}

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 300 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}

let nextCommand = 1
async function command(method: string, params: Record<string, unknown>) {
  const id = nextCommand++
  socket().deliver({ id, method, params })
  await until(() => socket().received.some((message) => message.id === id))
  const reply = socket().received.find((message) => message.id === id)!
  expect(reply.error).toBeUndefined()
  return reply.result as Record<string, unknown>
}

await until(() => latestState()?.status === "connected")

beforeEach(async () => {
  stub.state.windows.clear()
  stub.state.tabs.clear()
  stub.state.groups.clear()
  stub.state.notifications.clear()
  stub.state.notificationCreates = 0
  detachedByHub.length = 0
  pageMessages.length = 0
  action.tabIcon.clear()
  action.tabBadgeText.clear()
  action.tabBadgeColor.clear()
  action.tabTitle.clear()
  socket().received.length = 0
})

describe("browser-wide active toolbar indicator", () => {
  test("unattached tabs get active icon + empty badge + active-count tooltip while >=1 tab attached, attached tabs keep ON/RUN/WAIT, and all revert on last detach", async () => {
    const win = await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
    const userTab = win.tabs[0]!.id

    // Open and attach first agent tab with ON badge.
    const first = (await command("tabs.create", { url: "https://a.example/", active: false })) as { tabId: number }
    await command("debugger.attach", { tabId: first.tabId })
    await command("action.setAttached", { tabId: first.tabId, attached: true })

    await until(() => action.tabIcon.get(userTab) === ACTIVE_ICON || JSON.stringify(action.tabIcon.get(userTab)) === JSON.stringify(ACTIVE_ICON))
    // Attached tab keeps ON badge + default icon.
    expect(action.tabIcon.get(first.tabId)).toEqual(DEFAULT_ICON)
    expect(action.tabBadgeText.get(first.tabId)).toBe("ON")
    expect(action.tabBadgeColor.get(first.tabId)).toBe("#15803d")
    expect(action.tabTitle.get(first.tabId)).toBe("OpenCode Browse · Agents can use this tab. Click to stop.")
    expect(menus.get("disconnect-all")).toMatchObject({ title: "Disconnect 1 tab", enabled: true })
    // Unattached tab gets subtle active icon, EMPTY badge text (no unread number), and singular active count tooltip.
    expect(action.tabIcon.get(userTab)).toEqual(ACTIVE_ICON)
    expect(action.tabBadgeText.get(userTab)).toBe("")
    expect(action.tabTitle.get(userTab)).toBe("OpenCode Browse · Agents are using 1 tab · Click to let agents use this tab")
    // Global/default action matches unattached state for newly opened tabs.
    expect(action.globalIcon).toEqual(ACTIVE_ICON)
    expect(action.globalBadgeText).toBe("")
    expect(action.globalTitle).toBe("OpenCode Browse · Agents are using 1 tab · Click to let agents use this tab")

    // Attach second agent tab; set RUN on first and WAIT on second.
    const second = (await command("tabs.create", { url: "https://b.example/", active: false })) as { tabId: number }
    await command("debugger.attach", { tabId: second.tabId })
    await command("action.setBadge", { tabId: first.tabId, text: "RUN", title: "browse · Running" })
    await command("action.setBadge", { tabId: second.tabId, text: "WAIT", title: "Waiting for you" })

    await until(() => action.tabTitle.get(userTab) === "OpenCode Browse · Agents are using 2 tabs · Click to let agents use this tab")
    expect(menus.get("disconnect-all")).toMatchObject({ title: "Disconnect 2 tabs", enabled: true })
    // Attached tabs keep RUN (amber) and WAIT (blue) with default icon.
    expect(action.tabIcon.get(first.tabId)).toEqual(DEFAULT_ICON)
    expect(action.tabBadgeText.get(first.tabId)).toBe("RUN")
    expect(action.tabBadgeColor.get(first.tabId)).toBe("#b45309")
    expect(action.tabTitle.get(first.tabId)).toBe("OpenCode Browse · Running")
    expect(action.tabIcon.get(second.tabId)).toEqual(DEFAULT_ICON)
    expect(action.tabBadgeText.get(second.tabId)).toBe("WAIT")
    expect(action.tabBadgeColor.get(second.tabId)).toBe("#2563eb")
    // Unattached tab gets plural tooltip and stays empty-badged.
    expect(action.tabIcon.get(userTab)).toEqual(ACTIVE_ICON)
    expect(action.tabBadgeText.get(userTab)).toBe("")
    expect(action.globalTitle).toBe("OpenCode Browse · Agents are using 2 tabs · Click to let agents use this tab")

    // Newly opened tab gets active icon immediately via tabs.onCreated.
    const freshTab = await stub.chrome.tabs.create({ windowId: win.id, url: "https://new.example/", active: false })
    event("tabs.onCreated").emit(freshTab)
    await until(() => JSON.stringify(action.tabIcon.get(freshTab.id)) === JSON.stringify(ACTIVE_ICON))
    expect(action.tabBadgeText.get(freshTab.id)).toBe("")
    expect(action.tabTitle.get(freshTab.id)).toBe("OpenCode Browse · Agents are using 2 tabs · Click to let agents use this tab")

    // Navigating both an attached tab and an unattached tab preserves their respective states.
    event("tabs.onUpdated").emit(first.tabId, { status: "loading" }, stub.state.tabs.get(first.tabId))
    event("tabs.onUpdated").emit(userTab, { status: "loading" }, stub.state.tabs.get(userTab))
    await settle()
    expect(action.tabIcon.get(first.tabId)).toEqual(DEFAULT_ICON)
    expect(action.tabBadgeText.get(first.tabId)).toBe("RUN")
    expect(action.tabIcon.get(userTab)).toEqual(ACTIVE_ICON)
    expect(action.tabBadgeText.get(userTab)).toBe("")

    // Detach first tab via chrome.debugger.onDetach: 1 active tab remains.
    event("debugger.onDetach").emit({ tabId: first.tabId }, "canceled_by_user")
    await until(() => action.tabTitle.get(userTab) === "OpenCode Browse · Agents are using 1 tab · Click to let agents use this tab")
    expect(action.tabIcon.get(userTab)).toEqual(ACTIVE_ICON)
    expect(action.tabIcon.get(first.tabId)).toEqual(ACTIVE_ICON)
    expect(action.tabBadgeText.get(first.tabId)).toBe("")

    // Detach last tab: 0 active tabs remain -> default icon, empty badge, default tooltip everywhere.
    event("debugger.onDetach").emit({ tabId: second.tabId }, "canceled_by_user")
    await until(() => JSON.stringify(action.globalIcon) === JSON.stringify(DEFAULT_ICON))
    expect(action.globalBadgeText).toBe("")
    expect(action.globalTitle).toBe(DEFAULT_TITLE)
    for (const tabId of [userTab, freshTab.id, first.tabId, second.tabId]) {
      expect(action.tabIcon.get(tabId)).toEqual(DEFAULT_ICON)
      expect(action.tabBadgeText.get(tabId)).toBe("")
      expect(action.tabTitle.get(tabId)).toBe(DEFAULT_TITLE)
    }
  })

  test("tabs.disconnectAll from Settings detaches all tabs cleanly, clears badges/icons/page-status, notifies relay, and leaves user tabs open", async () => {
    const win = await stub.chrome.windows.create({ url: "https://user-unattached.example/", focused: true })
    const unattachedUserTab = win.tabs[0]!.id
    const lentUserTab = (await stub.chrome.tabs.create({ windowId: win.id, url: "https://user-lent.example/", active: false })).id

    const agentOne = (await command("tabs.create", { url: "https://agent1.example/", active: false })) as { tabId: number }
    const agentTwo = (await command("tabs.create", { url: "https://agent2.example/", active: false })) as { tabId: number }

    await command("debugger.attach", { tabId: agentOne.tabId })
    await command("debugger.attach", { tabId: agentTwo.tabId })
    await command("debugger.attach", { tabId: lentUserTab })
    const { groupId } = (await command("tabs.group", { tabId: agentOne.tabId, sessionId: "s1" })) as { groupId: number }
    await command("tabs.group", { tabId: agentTwo.tabId, sessionId: "s2" })
    await command("tabs.group", { tabId: lentUserTab, sessionId: "s1" })
    await command("action.setBadge", { tabId: agentOne.tabId, text: "RUN" })
    await command("action.setBadge", { tabId: agentTwo.tabId, text: "WAIT" })
    await command("action.setAttached", { tabId: lentUserTab, attached: true })
    await command("pageStatus.set", {
      tabId: agentTwo.tabId,
      status: { state: "waiting", owner: "session", sessionId: "s2", message: "Sign in", handoffId: "h1" },
    })

    await until(() => latestState()?.tabs.length === 3)
    await until(() => action.tabTitle.get(unattachedUserTab) === "OpenCode Browse · Agents are using 3 tabs · Click to let agents use this tab")

    pageMessages.length = 0
    detachedByHub.length = 0
    socket().received.length = 0

    const otherPage: ToStatusPage[] = []
    const closed = new StubEvent()
    event("runtime.onConnect").emit({
      ...settingsPort, onMessage: new StubEvent(), onDisconnect: closed,
      postMessage: (message: ToStatusPage) => otherPage.push(message),
    })
    // Click "Disconnect 3 tabs" on the Settings page.
    portOnMessage.emit({ type: "tabs.disconnectAll" } satisfies FromStatusPage)

    await until(() => latestState()?.tabs.length === 0)
    await until(() => JSON.stringify(action.globalIcon) === JSON.stringify(DEFAULT_ICON))

    await until(() => portMessages.some((m) => m.type === "tabs.disconnectAll.result"))
    expect(portMessages.filter((m) => m.type === "tabs.disconnectAll.result")).toEqual([
      { type: "tabs.disconnectAll.result", ok: true, count: 3 },
    ])
    expect(otherPage.some((m) => m.type === "tabs.disconnectAll.result")).toBe(false)
    closed.emit()
    // Every attached tab was detached via DebuggerHub and reported canceled_by_user to the relay.
    const expectedTabs = [agentOne.tabId, agentTwo.tabId, lentUserTab].sort((a, b) => a - b)
    // Toolbar refreshes can finish before the release and page-status cleanup that precede each relay event.
    const detachedEvents = () => socket().received.filter(
      (message) => message.method === "debugger.detached" && message.params?.reason === "canceled_by_user",
    )
    await until(() => detachedEvents().length === expectedTabs.length)
    expect([...detachedByHub].sort((a, b) => a - b)).toEqual(expectedTabs)
    expect(detachedEvents().map((m) => Number(m.params?.tabId)).sort((a, b) => a - b)).toEqual(expectedTabs)

    // Page status overlays cleared on every disconnected tab; no spurious debugging-bar notification shown.
    const clearedTabs = pageMessages
      .filter((m) => (m.message as { action?: string })?.action === "page-status.clear")
      .map((m) => m.tabId)
      .sort((a, b) => a - b)
    expect(clearedTabs).toEqual(expectedTabs)
    expect(stub.state.notificationCreates).toBe(0)

    // User tabs stay open; user-lent tab is ungrouped and untracked; agent tabs stay open, grouped & tracked for idle cleanup.
    expect(stub.state.tabs.has(unattachedUserTab)).toBe(true)
    expect(stub.state.tabs.has(lentUserTab)).toBe(true)
    expect(stub.state.tabs.get(lentUserTab)!.groupId).toBe(-1)
    expect(await TabCleanup.isTracked(lentUserTab)).toBe(false)
    expect(stub.state.tabs.has(agentOne.tabId)).toBe(true)
    expect(stub.state.tabs.has(agentTwo.tabId)).toBe(true)
    expect(stub.state.tabs.get(agentOne.tabId)!.groupId).toBe(groupId)
    expect(await TabCleanup.isTracked(agentOne.tabId)).toBe(true)
    expect(await TabCleanup.isTracked(agentTwo.tabId)).toBe(true)

    // All tabs and global action reverted to default icon, empty badge, and default tooltip.
    expect(action.globalIcon).toEqual(DEFAULT_ICON)
    expect(action.globalBadgeText).toBe("")
    expect(action.globalTitle).toBe(DEFAULT_TITLE)
    for (const tabId of [unattachedUserTab, lentUserTab, agentOne.tabId, agentTwo.tabId]) {
      expect(action.tabIcon.get(tabId)).toEqual(DEFAULT_ICON)
      expect(action.tabBadgeText.get(tabId)).toBe("")
      expect(action.tabTitle.get(tabId)).toBe(DEFAULT_TITLE)
    }
  })

  test("a failed detach replies only once Chrome responds and the toolbar can retry", async () => {
    const win = await stub.chrome.windows.create({ url: "https://retry.example/" })
    const tabId = win.tabs[0]!.id
    await command("debugger.attach", { tabId })
    await until(() => menus.get("disconnect-all")?.enabled === true)
    const { detach } = stub.chrome.debugger
    let fail!: (reason: Error) => void
    stub.chrome.debugger.detach = () => new Promise<void>((_, reject) => { fail = reject })
    const start = portMessages.length
    const replies = () => portMessages.slice(start).filter((m) => m.type === "tabs.disconnectAll.result")
    try {
      portOnMessage.emit({ type: "tabs.disconnectAll" } satisfies FromStatusPage)
      await until(() => Boolean(fail))
      expect(replies()).toEqual([])
      fail(new Error("Chrome refused to detach"))
      await until(() => replies().length === 1)
      expect(replies()).toEqual([{ type: "tabs.disconnectAll.result", ok: false, count: 0 }])
      expect(latestState()?.tabs).toEqual([{ tabId }])
    } finally {
      stub.chrome.debugger.detach = detach
    }
    menuClick.emit({ menuItemId: "disconnect-all" })
    await until(() => latestState()?.tabs.length === 0 && menus.get("disconnect-all")?.enabled === false)
    expect(menus.get("disconnect-all")).toMatchObject({ contexts: ["action"], title: "Disconnect tabs" })
    expect(stub.state.tabs.has(tabId)).toBe(true)
    expect(replies()).toHaveLength(1)
    expect(menus.get("open-settings")).toMatchObject({ contexts: ["action"], title: "Open settings" })
    menuClick.emit({ menuItemId: "open-settings" })
    expect(settingsOpened).toBe(1)
  })

  test("the subtitle distinguishes agent use from tabs retained without a connection", () => {
    const state = { ...latestState()!, status: "connected", tabs: [{ tabId: 1 }] } satisfies AgentRelayState
    expect(statusDetail({ ...state, browser: undefined })).toBe("1 tab in use by agents")
    state.tabs.push({ tabId: 2 })
    expect(statusDetail({ ...state, browser: { id: "helium-mac", name: "Helium" } })).toBe(
      "`helium-mac` · 2 tabs in use by agents",
    )
    for (const status of ["offline", "connecting", "unpaired", "conflict", "incompatible", "untrusted"] as const) {
      const detail = statusDetail({ ...state, status })
      expect(detail).toEndWith("2 tabs still attached")
      expect(detail).not.toContain(". ·")
    }
  })
})
