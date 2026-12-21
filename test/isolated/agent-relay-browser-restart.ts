import { expect, test } from "bun:test"
import { installChrome, settle, type StubEvent } from "../chrome-stub"
import { installFakeRelaySocket } from "../relay-stub"

// A browser restart with session restore brings agent tabs back inside browse's groups, with new tab ids and nothing
// tracked. The relay's first connection afterwards takes them back instead of ungrouping them, and with the
// "separate" setting the restored agent window is used again. Run by ../isolated.test.ts in a process of its own.

const stub = installChrome()
;(globalThis as { __OPENCODE_BROWSER_BUILD__?: string }).__OPENCODE_BROWSER_BUILD__ = "test"
const TOKEN = "test-token-0123456789abcdefghijklmnopqrstuv"
const PORT = 19911
const MARKER = "\u2063"
const socket = installFakeRelaySocket({ port: PORT, token: TOKEN })
const event = (path: string) => path.split(".").reduce<any>((value, key) => value[key], stub.chrome) as StubEvent

async function until(check: () => boolean | Promise<boolean>) {
  for (let i = 0; i < 300 && !(await check()); i++) await settle()
  expect(await check()).toBe(true)
}

test("tabs restored into an agent group stay grouped, tracked and open, and their window stays the agent window", async () => {
  await stub.chrome.storage.local.set({
    agentRelayPort: PORT,
    agentRelayTokens: { [`127.0.0.1:${PORT}`]: TOKEN },
    agentTabsWindow: "separate",
  })
  // What the browser restored: the user's window, and the agent window with two tabs in the shared group.
  const user = await stub.chrome.windows.create({ url: "https://user.example/", focused: true })
  const agents = await stub.chrome.windows.create({ url: "https://one.example/", focused: false })
  const first = agents.tabs[0]!.id
  const second = (await stub.chrome.tabs.create({ windowId: agents.id, url: "https://two.example/", active: false })).id!
  const groupId = await stub.chrome.tabs.group({ tabIds: [first, second] })
  await stub.chrome.tabGroups.update(groupId, { title: `Agents · 2${MARKER}` })

  const { TabCleanup } = await import("../../src/background/tab-cleanup")
  event("runtime.onStartup").emit()
  await settle()

  const { createAgentRelay } = await import("../../src/background/agent-relay")
  const relay = createAgentRelay({ changed: () => {}, badgesChanged: () => {} })
  await until(() => relay.state().status === "connected")
  await until(async () => (await TabCleanup.isTracked(first)) && (await TabCleanup.isTracked(second)))

  expect(stub.state.tabs.get(first)!.groupId).toBe(groupId)
  expect(stub.state.tabs.get(second)!.groupId).toBe(groupId)
  expect(await TabCleanup.isTracked(user.tabs[0]!.id)).toBe(false)
  // Kept open: whether a restored tab was opened with keepOpen isn't known any more.
  expect(await TabCleanup.cleanup({ minutes: 0 })).toEqual([])
  expect(stub.state.tabs.has(first)).toBe(true)
  await until(async () => (await stub.chrome.storage.session.get("agentWindowId")).agentWindowId === agents.id)

  // The next agent tab opens in the restored agent window rather than a new one.
  const windows = stub.state.windows.size
  const id = 900
  socket().deliver({ id, method: "tabs.create", params: { url: "https://three.example/", active: false } })
  await until(() => socket().received.some((message) => message.id === id))
  const { tabId } = socket().received.find((message) => message.id === id)!.result as { tabId: number }
  expect(stub.state.tabs.get(tabId)!.windowId).toBe(agents.id)
  expect(stub.state.windows.size).toBe(windows)
})
