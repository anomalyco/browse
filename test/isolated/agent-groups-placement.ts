import { beforeEach, expect, test } from "bun:test"
import { installChrome, type StubEvent } from "../chrome-stub"

// Where agent tab groups sit in the tab strip: right after pinned tabs, or last with the Labs feature "Agent tab
// groups at the end" on. Run by ../isolated.test.ts in a process of its own.

const KEY = "labsGroupsAtEnd"
const stub = installChrome()
const moves: number[] = []

// The shared stub doesn't reorder tabs; here the tab map's order is the strip's, as chrome.tabs.query returns it.
const tabGroups = stub.chrome.tabGroups as unknown as { move(id: number, to: { index: number }): Promise<unknown> }
tabGroups.move = async (id, { index }) => {
  moves.push(id)
  const all = [...stub.state.tabs.values()]
  const rest = all.filter((tab) => tab.groupId !== id)
  rest.splice(index === -1 ? rest.length : index, 0, ...all.filter((tab) => tab.groupId === id))
  stub.state.tabs.clear()
  for (const tab of rest) stub.state.tabs.set(tab.id, tab)
  return { ...stub.state.groups.get(id)! }
}

const { AgentGroups } = await import("../../src/background/agent-relay/groups")

let windowId = 0
const strip = () => [...stub.state.tabs.values()].map((tab) => tab.url)
const open = async (url: string) => (await stub.chrome.tabs.create({ windowId, url, active: false })).id
const created = (id: number) => (stub.chrome.tabs as unknown as { onCreated: StubEvent }).onCreated.emit({ ...stub.state.tabs.get(id)! })
/** Longer than the wait before a new tab or a changed setting puts the groups back in place. */
const placed = () => Bun.sleep(250)

/** A pinned tab, two of the user's, and two agent groups between them: pin, mine, a1, a2, b1, yours. */
async function twoGroups() {
  await open("mine")
  const a = await stub.chrome.tabs.group({ tabIds: [await open("a1"), await open("a2")] })
  const b = await stub.chrome.tabs.group({ tabIds: [await open("b1")] })
  await open("yours")
  await AgentGroups.adopt(a)
  await AgentGroups.adopt(b)
}

beforeEach(async () => {
  stub.state.windows.clear()
  stub.state.tabs.clear()
  stub.state.groups.clear()
  await stub.chrome.storage.local.remove(KEY)
  const window = await stub.chrome.windows.create({ url: "pin", focused: true })
  windowId = window.id
  stub.state.tabs.get(window.tabs[0]!.id)!.pinned = true
})

test("off: agent groups go right after pinned tabs", async () => {
  await twoGroups()
  expect(strip()).toEqual(["pin", "a1", "a2", "b1", "mine", "yours"])
})

test("on: agent groups go last in their order, and return there after a new tab", async () => {
  await stub.chrome.storage.local.set({ [KEY]: "on" })
  await twoGroups()
  expect([...strip()].slice(0, 3)).toEqual(["pin", "mine", "yours"])
  const agents = strip().slice(3)
  expect(agents.toSorted()).toEqual(["a1", "a2", "b1"])
  created(await open("new"))
  await placed()
  expect(strip()).toEqual(["pin", "mine", "yours", "new", ...agents])
  // Already in place: nothing moves again.
  moves.length = 0
  created([...stub.state.tabs.keys()][0]!)
  await placed()
  expect(moves).toEqual([])
})

test("switching it moves the groups that are already open", async () => {
  await twoGroups()
  await stub.chrome.storage.local.set({ [KEY]: "on" })
  await placed()
  expect(strip()).toEqual(["pin", "mine", "yours", "a1", "a2", "b1"])
  await stub.chrome.storage.local.set({ [KEY]: "off" })
  await placed()
  expect(strip()).toEqual(["pin", "a1", "a2", "b1", "mine", "yours"])
})
