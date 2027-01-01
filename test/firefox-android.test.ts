import { afterEach, expect, test } from "bun:test"
import { pairingProof, randomNonce } from "../src/shared/pairing"
import { defaultRelayPort, firefoxExtensionRoute } from "../src/shared/wire"

const g = globalThis as Record<string, unknown>
const saved = { browser: g.browser, WebSocket: g.WebSocket, fetch: g.fetch }

afterEach(() => {
  Object.assign(g, saved)
})

const event = () => ({ addListener() {}, removeListener() {} })
const events = (...names: string[]) => Object.fromEntries(names.map((name) => [name, event()]))

async function until<T>(read: () => T | undefined): Promise<T> {
  for (let i = 0; i < 200; i++) {
    const value = read()
    if (value !== undefined) return value
    await Bun.sleep(5)
  }
  throw new Error("timed out")
}

// Firefox for Android has no `browser.windows`. The background script must still start and answer the relay.
test("background starts without browser.windows and answers requests over a paired connection", async () => {
  const token = "t".repeat(43)
  const store: Record<string, unknown> = { bfxTokens: { [`127.0.0.1:${defaultRelayPort}`]: token } }
  const created: unknown[] = []
  type UiListener = (msg: unknown, sender: unknown) => Promise<unknown> | undefined
  const ui: UiListener[] = []

  type Message = { id?: number; method?: string; params?: { pairing: { nonce: string } }; result?: unknown }
  const sockets: FakeSocket[] = []
  class FakeSocket {
    static OPEN = 1
    readyState = 1
    readonly sent: Message[] = []
    onopen?: () => void
    onmessage?: (ev: { data: string }) => void
    constructor() {
      sockets.push(this)
    }
    send(data: string) {
      this.sent.push(JSON.parse(data))
    }
    close() {
      this.readyState = 3
    }
  }

  g.WebSocket = FakeSocket
  g.fetch = async () => new Response(null, { status: 404 })
  g.browser = {
    runtime: {
      id: "browse@anoma.ly",
      getURL: (file: string) => `moz-extension://id/${file}`,
      getManifest: () => ({ version: "0.5.4" }),
      onMessage: { addListener: (fn: UiListener) => ui.push(fn) },
    },
    storage: {
      local: {
        get: async () => ({ ...store }),
        set: async (items: Record<string, unknown>) => void Object.assign(store, items),
        remove: async () => {},
      },
      onChanged: event(),
    },
    tabs: {
      ...events("onCreated", "onRemoved", "onUpdated", "onActivated"),
      query: async () => [],
      create: async (opts: { active: boolean }) => {
        created.push(opts)
        return { id: 10, windowId: 1, active: opts.active }
      },
      update: async (id: number) => ({ id, windowId: 1 }),
    },
    webNavigation: events(
      "onBeforeNavigate",
      "onCommitted",
      "onDOMContentLoaded",
      "onCompleted",
      "onReferenceFragmentUpdated",
      "onHistoryStateUpdated",
      "onErrorOccurred",
    ),
  }

  // The query gives a fresh copy of the module, whose startup runs on import with the browser above.
  const background = "../firefox-ext/src/background.ts?android"
  await import(background)

  const ws = await until(() => sockets[0])
  await until(() => ws.onopen)
  ws.onopen!()
  const receive = (message: unknown) => ws.onmessage!({ data: JSON.stringify(message) })
  const hello = await until(() => ws.sent.find((m) => m.method === "hello"))
  const nonce = randomNonce()
  const proof = await pairingProof(
    token,
    "relay",
    defaultRelayPort,
    nonce,
    hello.params!.pairing.nonce,
    firefoxExtensionRoute,
  )
  receive({ method: "auth.challenge", params: { nonce, proof } })
  await until(() => ws.sent.find((m) => m.method === "auth.response"))

  const call = (id: number, method: string, params: Record<string, unknown>) => {
    receive({ id, method, params })
    return until(() => ws.sent.find((m) => m.id === id))
  }
  const url = "https://example.com"
  expect(await call(1, "tabs.create", { url })).toEqual({ id: 1, result: { tabId: 10, windowId: 1, active: false } })
  // There are no windows to open, so a new-window request opens a normal tab.
  expect(await call(2, "tabs.create", { url, newWindow: true, active: true })).toEqual({
    id: 2,
    result: { tabId: 10, windowId: 1, active: true },
  })
  expect(created).toEqual([
    { url, active: false },
    { url, active: true },
  ])

  // "Focus tab" in the popup switches tabs without a window to raise.
  const sender = { id: "browse@anoma.ly", url: "moz-extension://id/popup.html" }
  expect(await ui[0]!({ bfxUi: "focusTab", tabId: 10 }, sender)).toEqual({ ok: true })
})
