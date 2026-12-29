import { afterAll, beforeEach, expect, test } from "bun:test"
import { installChrome, settle, StubEvent } from "./chrome-stub"

// The Labs toolbar menu item: there only while the feature is on, and a click copies the prompt or, when the browser
// won't, opens the setup guide; the user's tab is never used.

const stub = installChrome()
const { SetupPromptMenu } = await import("../src/background/setup-prompt-menu")

const KEY = "labsCopyPrompt"
const api = stub.chrome as unknown as Record<string, unknown> & { runtime: Record<string, unknown> }
const before = { contextMenus: api.contextMenus, offscreen: api.offscreen, permissions: api.permissions, sendMessage: api.runtime.sendMessage }

const items = new Set<string>()
const onClicked = new StubEvent()
const removed: unknown[] = []
let documents = 0
let copied = true

const drain = async () => {
  for (let i = 0; i < 5; i++) await settle()
}
const opened = () => [...stub.state.tabs.values()].map((tab) => tab.url).filter((url) => url.includes("onboarding.html"))

beforeEach(async () => {
  await stub.chrome.storage.local.remove(KEY)
  await drain()
  stub.state.tabs.clear()
  await stub.chrome.windows.create({ url: "https://example.com/" })
  items.clear()
  removed.length = 0
  copied = true
})

api.contextMenus = {
  onClicked,
  create: ({ id }: { id: string }, done: () => void) => (items.add(id), done()),
  removeAll: async () => items.clear(),
}
api.permissions = { remove: async (permissions: unknown) => removed.push(permissions) }
api.offscreen = { createDocument: async () => void documents++, closeDocument: async () => void documents-- }
api.runtime.sendMessage = async () => ({ copied })
SetupPromptMenu.start()

afterAll(async () => {
  await stub.chrome.storage.local.remove(KEY)
  await drain()
  Object.assign(api, { contextMenus: before.contextMenus, offscreen: before.offscreen, permissions: before.permissions })
  api.runtime.sendMessage = before.sendMessage
})

test("the item follows the Labs setting, and turning it off gives the permissions back", async () => {
  expect(items.size).toBe(0)
  await stub.chrome.storage.local.set({ [KEY]: "on" })
  await drain()
  expect([...items]).toEqual(["copy-setup-prompt"])
  expect(removed).toEqual([])
  await stub.chrome.storage.local.set({ [KEY]: "off" })
  await drain()
  expect(items.size).toBe(0)
  expect(removed).toEqual([{ permissions: ["contextMenus", "offscreen", "clipboardWrite"] }])
})

test("a click copies without opening or changing a tab, and opens the guide only when copying fails", async () => {
  await stub.chrome.storage.local.set({ [KEY]: "on" })
  await drain()
  const tabs = structuredClone([...stub.state.tabs.values()])
  onClicked.emit({ menuItemId: "copy-setup-prompt" })
  await drain()
  expect([...stub.state.tabs.values()]).toEqual(tabs)
  expect(documents).toBe(0)

  copied = false
  onClicked.emit({ menuItemId: "copy-setup-prompt" })
  await drain()
  expect(opened()).toEqual(["chrome-extension://stubextensionid/onboarding.html?prompt"])
  expect(documents).toBe(0)
})
