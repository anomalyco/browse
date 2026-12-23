import { afterAll, beforeAll, expect, test } from "bun:test"
import { mkdtemp, rm } from "node:fs/promises"
import os from "node:os"
import path from "node:path"
import vm from "node:vm"
import { stageSafari } from "../scripts/safari"
import { pairingProof, randomNonce } from "../src/shared/pairing"
import { firefoxExtensionRoute } from "../src/shared/wire"

const dist = await mkdtemp(path.join(os.tmpdir(), "browse-safari-test-"))
const file = (name: string) => Bun.file(path.join(dist, name))
beforeAll(async () => { await stageSafari(dist) }, 30_000)
afterAll(() => rm(dist, { recursive: true, force: true }))

test("WebKit uses the shared isolated bundles without Gecko keys or credentials", async () => {
  const manifest = await file("manifest.json").json()
  expect(manifest.browser_specific_settings).toBeUndefined()
  expect(manifest.options_ui).toEqual({ page: "options.html" })
  expect(manifest.content_scripts[0].match_about_blank).toBeUndefined()
  expect(manifest.content_scripts[0].js).toEqual(["helpers-bundle.js", "content-bundle.js"])
  expect(manifest.background).toEqual({ scripts: ["background-bundle.js"], persistent: true })
  expect(manifest.permissions).toEqual(["<all_urls>", "tabs", "scripting", "storage", "webNavigation", "webRequest"])
  expect(await file("relay-pairing.json").exists()).toBe(false)
  expect(await file("helpers-bundle.js").text()).toContain('browserName: "webkit"')
  for (const name of ["popup.html", "options.html", "ui-bundle.js"]) {
    const ui = await file(name).text()
    expect(ui).toContain("browse pair")
    expect(ui).not.toContain("browse firefox")
  }
})

type Message = Record<string, any>
function event() {
  const listeners = new Set<(arg: Message) => void>()
  return {
    addListener: (fn: (arg: Message) => void) => listeners.add(fn),
    removeListener: (fn: (arg: Message) => void) => listeners.delete(fn),
    emit: (arg: Message) => listeners.forEach((fn) => fn(arg)),
    listeners,
  }
}

// Run the shipped background, including the real token handshake. No browser or relay is launched.
async function background(webRequest?: Record<string, ReturnType<typeof event>>, stubs = false) {
  const id = "123e4567-e89b-12d3-a456-426614174000"
  const origin = `safari-web-extension://${id}/`
  const token = randomNonce()
  const onCommitted = event()
  let ui!: (msg: Message, sender: Message) => Promise<Message>
  let visibleCaptures = 0
  const tab = { id: 7, windowId: 1, url: "https://example.org/", active: true }
  const browser = {
    runtime: {
      id, getURL: (path: string) => origin + path, getManifest: () => ({ version: "0.5.2" }),
      onMessage: { addListener: (fn: typeof ui) => { ui = fn } },
    },
    storage: {
      local: { get: async () => ({ bfxTokens: { "127.0.0.1:19988": token } }), set: async () => {} },
      onChanged: event(),
    },
    tabs: {
      onCreated: event(), onRemoved: event(),
      get: async () => tab, query: async () => [tab], create: async () => tab,
      update: async () => tab, remove: async () => {}, reload: async () => {},
      captureTab: stubs ? async () => undefined : undefined,
      captureVisibleTab: () => { visibleCaptures++ },
      sendMessage: async () => ({ ok: true, result: { name: "page" }, docToken: "d1" }),
    },
    scripting: stubs ? { executeScript: async () => [] } : undefined,
    windows: {},
    webNavigation: { onCommitted },
    webRequest,
  }
  const ready = Promise.withResolvers<Socket>()
  const sent: Message[] = []
  class Socket {
    static OPEN = 1
    readyState = Socket.OPEN
    onopen!: () => Promise<void>
    onmessage!: (event: { data: string }) => Promise<void>
    constructor(readonly url: string) { ready.resolve(this) }
    send(data: string) { sent.push(JSON.parse(data)) }
    receive(msg: Message) { return this.onmessage({ data: JSON.stringify(msg) }) }
  }
  vm.runInNewContext(await file("background-bundle.js").text(), {
    browser, WebSocket: Socket, navigator: { userAgent: "Version/27.2 Safari/605.1.15" },
    URL, TextEncoder, crypto, btoa, atob, setTimeout, clearTimeout, fetch: async () => ({ ok: false }),
  })
  const socket = await ready.promise
  expect(socket.url).toBe(`ws://127.0.0.1:19988${firefoxExtensionRoute}`)
  await socket.onopen()
  const hello = sent.pop()!.params
  expect(hello.browser).toBe("Safari")
  expect(hello.browserVersion).toBe("27.2")
  const nonce = randomNonce()
  const proof = await pairingProof(token, "relay", 19988, nonce, hello.pairing.nonce, firefoxExtensionRoute)
  await socket.receive({ method: "auth.challenge", params: { nonce, proof } })
  expect(sent.pop()!.method).toBe("auth.response")
  await socket.receive({ type: "event", event: "relay.ready", params: { browserId: "s", browserName: "Safari" } })
  let seq = 0
  async function rpc(method: string, params: Message = {}) {
    const request = ++seq
    await socket.receive({ id: request, method, params: { tabId: tab.id, ...params } })
    const reply = sent.pop()!
    expect(reply.id).toBe(request)
    return reply
  }
  const share = (url = origin + "popup.html") =>
    ui({ bfxUi: "setTabAuthorization", tabId: tab.id, authorized: true }, { id, url })
  return { hello, rpc, share, onCommitted, visibleCaptures: () => visibleCaptures }
}

test("partial APIs preserve grants, document checks and unsupported responses", async () => {
  const { hello, rpc, share, onCommitted, visibleCaptures } = await background()
  expect(hello.capabilities).not.toContain("net-quiet")
  expect(await share("https://example.org/")).toBeUndefined()
  for (const method of ["tabs.attach", "tabs.screenshot", "tabs.armNetQuiet", "tabs.captureNetwork", "frame.rpc", "frame.evalMain"]) {
    expect((await rpc(method, { enabled: true })).error.code).toBe("refused")
  }
  expect((await share()).ok).toBe(true)
  expect((await rpc("tabs.attach")).result.networkQuiet).toBe(false)
  onCommitted.emit({ tabId: 7, frameId: 0, url: "https://example.org/" })
  expect((await rpc("tabs.frames")).result[0].docToken).toBe("d1")
  for (const method of ["tabs.screenshot", "tabs.armNetQuiet", "tabs.captureNetwork", "frame.evalMain"]) {
    expect((await rpc(method, { enabled: true })).error.code).toBe("unsupported")
  }
  expect(visibleCaptures()).toBe(0)
  await rpc("tabs.release")
  expect((await rpc("frame.rpc")).error.code).toBe("refused")
})

test("request lifecycle alone enables quiet waits independently of network capture", async () => {
  const webRequest = { onBeforeRequest: event(), onBeforeRedirect: event(), onCompleted: event(), onErrorOccurred: event() }
  const { hello, rpc, share } = await background(webRequest)
  expect(hello.capabilities).toContain("net-quiet")
  await share()
  expect((await rpc("tabs.attach")).result.networkQuiet).toBe(true)
  expect((await rpc("tabs.captureNetwork", { enabled: true })).error.code).toBe("unsupported")
  expect((await rpc("tabs.armNetQuiet")).result.ok).toBe(true)
  expect(webRequest.onBeforeRequest.listeners.size).toBe(1)
  await rpc("tabs.disarmNetQuiet")
  expect(webRequest.onBeforeRequest.listeners.size).toBe(0)
})

test("missing request headers only blocks body capture; empty targeting results fail closed", async () => {
  const webRequest = {
    onBeforeRequest: event(), onBeforeRedirect: event(), onCompleted: event(),
    onErrorOccurred: event(), onResponseStarted: event(),
  }
  const { rpc, share, visibleCaptures } = await background(webRequest, true)
  await share()
  await rpc("tabs.attach")
  const capture = (enabled: boolean, bodies = false) => rpc("tabs.captureNetwork", { enabled, bodies, leaseId: "c1" })
  expect((await capture(true, true)).error.code).toBe("unsupported")
  expect(webRequest.onBeforeRequest.listeners.size).toBe(0)
  expect((await capture(true)).result.ok).toBe(true)
  expect(webRequest.onBeforeRequest.listeners.size).toBe(1)
  expect((await capture(false)).result.ok).toBe(true)
  expect(webRequest.onBeforeRequest.listeners.size).toBe(0)
  expect((await rpc("tabs.screenshot")).error.code).toBe("unsupported")
  expect(visibleCaptures()).toBe(0)
  expect((await rpc("frame.evalMain", { expectedDocToken: "old" })).error.code).toBe("stale")
  expect((await rpc("frame.evalMain", { expectedDocToken: "d1" })).error.code).toBe("unsupported")
})
