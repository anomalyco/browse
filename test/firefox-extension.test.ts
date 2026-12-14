import { $ } from "bun"
import { afterAll, describe, expect, test } from "bun:test"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import vm from "node:vm"
import {
  checkFirefoxZip,
  FIREFOX_DATA_COLLECTION_REQUIRED,
  FIREFOX_EXTENSION_ID,
  FIREFOX_MIN_VERSION,
} from "../scripts/check-artifacts"
import { buildHelpersBundle, packageFirefox } from "../scripts/package-firefox"
import { manifestVersionFields } from "../scripts/version"
import {
  normalizePairingCode as chromeNormalize,
  pairingCodeMaterial as chromeCodeMaterial,
  pairingProof as chromeProof,
} from "../src/background/pairing"

const root = path.resolve(import.meta.dir, "..")
const tempDirs: string[] = []

afterAll(() => {
  for (const dir of tempDirs) fs.rmSync(dir, { recursive: true, force: true })
})

function tmpDir(prefix: string) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), prefix))
  tempDirs.push(dir)
  return dir
}

async function repack(fromZip: string, mutate: (dir: string) => void | Promise<void>) {
  const work = tmpDir("browse-ff-mutate-")
  const outZip = path.join(tmpDir("browse-ff-out-"), "test.zip")
  await $`unzip -q ${fromZip} -d ${work}`.quiet()
  await mutate(work)
  await $`zip -qrX ${outZip} .`.cwd(work).quiet()
  return outZip
}

function packageIsolated() {
  return packageFirefox(root, {
    distDir: tmpDir("browse-ff-dist-"),
    releaseDir: tmpDir("browse-ff-rel-"),
  })
}

describe("Firefox WebExtension packaging and artifact checks", () => {
  test("packageFirefox builds an AMO-ready zip that passes checkFirefoxZip (stable and dev versions)", async () => {
    const { zip, distDir, version } = await packageIsolated()
    expect(fs.existsSync(zip)).toBe(true)
    expect(fs.existsSync(path.join(distDir, "helpers-bundle.js"))).toBe(true)
    expect(await checkFirefoxZip(zip, version)).toEqual([])

    const manifest = JSON.parse(fs.readFileSync(path.join(distDir, "manifest.json"), "utf8"))
    const expected = manifestVersionFields(version)
    expect(manifest.manifest_version).toBe(2)
    expect(manifest.version).toBe(expected.version)
    expect(manifest.version_name).toBe(expected.version_name)
    expect(manifest.browser_specific_settings.gecko.id).toBe(FIREFOX_EXTENSION_ID)
    expect(Number.parseFloat(manifest.browser_specific_settings.gecko.strict_min_version)).toBeGreaterThanOrEqual(
      FIREFOX_MIN_VERSION,
    )
    expect([...manifest.browser_specific_settings.gecko.data_collection_permissions.required].sort()).toEqual(
      [...FIREFOX_DATA_COLLECTION_REQUIRED].sort(),
    )

    // Simulated dev release version (e.g. 0.4.1-dev.42 -> manifest version 0.4.1.42 + version_name)
    const devVersion = "0.4.1-dev.42"
    const devExpected = manifestVersionFields(devVersion)
    const devZip = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.version = devExpected.version
      m.version_name = devExpected.version_name
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(devZip, devVersion)).toEqual([])
  })

  test("checkFirefoxZip rejects version mismatch, bad gecko id, bad AMO consent/min version, relay-pairing.json, permission drift, and missing helpers", async () => {
    const { zip, version } = await packageIsolated()

    expect(await checkFirefoxZip(zip, "9.9.9")).toEqual(
      expect.arrayContaining([expect.stringContaining("manifest version")]),
    )

    const badId = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.id = "wrong@example.com"
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badId, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("browser_specific_settings.gecko.id")]),
    )

    const badDataConsent = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.data_collection_permissions.required = ["none"]
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badDataConsent, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("data_collection_permissions.required")]),
    )

    const oldMinVer = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.browser_specific_settings.gecko.strict_min_version = "128.0"
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(oldMinVer, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("strict_min_version")]),
    )

    const withSecret = await repack(zip, (dir) => {
      fs.writeFileSync(path.join(dir, "relay-pairing.json"), JSON.stringify({ code: "ABCD1234" }))
    })
    expect(await checkFirefoxZip(withSecret, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("relay-pairing.json")]),
    )

    const badPerm = await repack(zip, (dir) => {
      const m = JSON.parse(fs.readFileSync(path.join(dir, "manifest.json"), "utf8"))
      m.permissions.push("webRequestBlocking")
      fs.writeFileSync(path.join(dir, "manifest.json"), JSON.stringify(m, null, 2))
    })
    expect(await checkFirefoxZip(badPerm, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("webRequestBlocking")]),
    )

    const noHelpers = await repack(zip, (dir) => {
      fs.rmSync(path.join(dir, "helpers-bundle.js"))
    })
    expect(await checkFirefoxZip(noHelpers, version)).toEqual(
      expect.arrayContaining([expect.stringContaining("missing helpers-bundle.js")]),
    )
  })
})

describe("Firefox WebExtension crypto, content, background, network, and relay boundaries", () => {
  test("pairing-crypto.js matches PBKDF2/HMAC vectors and binds proofs to /firefox-extension", async () => {
    const src = fs.readFileSync(path.join(root, "firefox-ext", "pairing-crypto.js"), "utf8")
    const sandbox: Record<string, unknown> = {
      crypto: globalThis.crypto,
      TextEncoder: globalThis.TextEncoder,
      Uint8Array: globalThis.Uint8Array,
      atob: globalThis.atob,
      btoa: globalThis.btoa,
    }
    sandbox.globalThis = sandbox
    vm.runInNewContext(src, sandbox)
    const BfxCrypto = sandbox.BfxCrypto as {
      ROUTE: string
      normalizePairingCode: (s: string) => string | undefined
      pairingCodeMaterial: (c: string) => Promise<string>
      pairingProof: (t: string, r: string, p: number, o: string, peer: string, route?: string) => Promise<string>
    }

    expect(BfxCrypto.ROUTE).toBe("/firefox-extension")
    expect(BfxCrypto.normalizePairingCode("oiL1-2345")).toBe("01112345")
    expect(BfxCrypto.normalizePairingCode("ABCDEFGU")).toBeUndefined()

    const chromeCode = chromeNormalize("0111-2345")!
    expect(await BfxCrypto.pairingCodeMaterial("01112345")).toBe(await chromeCodeMaterial(chromeCode))

    const token = "a".repeat(43)
    const own = "n".repeat(32)
    const peer = "p".repeat(32)
    const ffProof = await BfxCrypto.pairingProof(token, "extension", 19988, own, peer)
    const chromeRouteProof = await chromeProof(token, "extension", 19988, own, peer)
    const explicitChromeProof = await BfxCrypto.pairingProof(token, "extension", 19988, own, peer, "/extension")
    expect(explicitChromeProof).toBe(chromeRouteProof)
    expect(ffProof).not.toBe(chromeRouteProof)
  })

  test("content.js enforces sender.id, namespaces handles per document, uses runtime.getFrameId and accounts for borders", async () => {
    const bundleSrc = await buildHelpersBundle()
    expect(bundleSrc).not.toContain("__NAMING__")
    expect(bundleSrc).not.toContain("__CAPTURE__")

    const contentInputSrc = fs.readFileSync(path.join(root, "firefox-ext", "content-input.js"), "utf8")
    const contentSrc = fs.readFileSync(path.join(root, "firefox-ext", "content.js"), "utf8")

    const iframeA = {
      tagName: "IFRAME",
      src: "https://same.example/frame",
      name: "",
      getAttribute: () => "https://same.example/frame",
      getBoundingClientRect: () => ({ left: 100, top: 50 }),
    }
    const iframeB = {
      tagName: "IFRAME",
      src: "https://same.example/frame",
      name: "",
      getAttribute: () => "https://same.example/frame",
      getBoundingClientRect: () => ({ left: 300, top: 50 }),
    }
    const frameIds = new Map<unknown, number>([
      [iframeA, 11],
      [iframeB, 22],
    ])

    let listener: ((msg: unknown, sender: unknown) => Promise<unknown> | undefined) | undefined
    const sandbox: Record<string, unknown> = {
      Symbol, Map, Error, SyntaxError, Object, Array, JSON, Math, Number, String, Boolean, Set, RegExp, Promise, Date,
      crypto: globalThis.crypto,
      parseFloat: globalThis.parseFloat,
      getComputedStyle: () => ({ borderLeftWidth: "4px", borderTopWidth: "6px", paddingLeft: "2px", paddingTop: "3px" }),
      browser: {
        runtime: {
          id: "browse@opencode.ai",
          getFrameId: (el: unknown) => frameIds.get(el) ?? -1,
          onMessage: {
            addListener: (fn: (msg: unknown, sender: unknown) => Promise<unknown> | undefined) => {
              listener = fn
            },
          },
        },
      },
      window: { name: "top-win", visualViewport: null, scrollX: 0, scrollY: 0, innerWidth: 1024, innerHeight: 768, devicePixelRatio: 1 },
      document: {
        documentElement: null,
        body: null,
        activeElement: iframeB,
        elementFromPoint: () => iframeB,
        querySelectorAll: () => [iframeA, iframeB],
      },
      location: { href: "https://example.com/" },
      history: { length: 1, go: () => {} },
    }
    sandbox.globalThis = sandbox

    vm.runInNewContext(bundleSrc, sandbox)
    vm.runInNewContext(contentInputSrc, sandbox)
    vm.runInNewContext(contentSrc, sandbox)

    const own = { id: "browse@opencode.ai" }
    expect(listener!({ __bfx: true, action: "ping", payload: {} }, { id: "evil@other.ext" })).toBeUndefined()
    expect(listener!({ __bfx: true, action: "ping", payload: {} }, undefined)).toBeUndefined()

    // installHelpers produces a document-namespaced handle token
    const res = (await listener!({ __bfx: true, action: "installHelpers", payload: {} }, own)) as {
      ok: boolean
      result: { kind: string; token: string }
    }
    expect(res.ok).toBe(true)
    expect(res.result.kind).toBe("object")
    expect(res.result.token).toMatch(/:h1$/)

    // A delayed release for a previous document's handle must NOT delete live handles in this document
    await listener!({ __bfx: true, action: "release", payload: { tokens: ["old-doc-token:h1", "h1"] } }, own)
    const stillAlive = (await listener!(
      {
        __bfx: true,
        action: "call",
        payload: { receiverToken: res.result.token, functionDecl: "function() { return typeof this; }", args: [] },
      },
      own,
    )) as { ok: boolean; result: { value: string } }
    expect(stillAlive.ok).toBe(true)
    expect(stillAlive.result.value).toBe("object")

    // iframeHit uses getFrameId and includes border + padding in left/top
    const hit = (await listener!({ __bfx: true, action: "iframeHit", payload: { x: 310, y: 60 } }, own)) as {
      ok: boolean
      result: { isIframe: boolean; frameId: number; left: number; top: number }
    }
    expect(hit.result).toMatchObject({ isIframe: true, frameId: 22, left: 306, top: 59 })

    // findFrameElement disambiguates identical sibling iframes using getFrameId
    const foundB = (await listener!(
      { __bfx: true, action: "findFrameElement", payload: { frameId: 22, url: "https://same.example/frame", name: "" } },
      own,
    )) as { ok: boolean; result: { token: string } }
    const infoB = (await listener!({ __bfx: true, action: "iframeInfo", payload: { token: foundB.result.token } }, own)) as {
      ok: boolean
      result: { isIframe: boolean; frameId: number }
    }
    expect(infoB.result).toMatchObject({ isIframe: true, frameId: 22 })
  })

  test("background.js restricts bfxUi to moz-extension:// UI pages and guards screenshot fallback + besideTabId", async () => {
    const bgSrc = fs.readFileSync(path.join(root, "firefox-ext", "background.js"), "utf8")
    let uiListener: ((msg: unknown, sender: unknown) => Promise<unknown> | undefined) | undefined
    let activeTabId = 10
    let connectCalled = false
    let captureVisibleCalls = 0
    let windowsCreateOpts: unknown = null

    const sandbox: Record<string, unknown> = {
      Object, Array, JSON, Math, Number, String, Boolean, Set, Map, Promise, Error, setTimeout, clearTimeout,
      BfxNetwork: { trackedTabs: new Set<number>(), networkCaptureTabs: new Set<number>(), attachListeners: () => {} },
      BfxRelay: {
        emit: () => {},
        start: () => {},
        updateBadge: () => {},
        getStatus: () => ({ status: "connected" }),
        connectTo: () => {
          connectCalled = true
          return Promise.resolve({ ok: true })
        },
        reconnect: () => {},
        unpair: () => Promise.resolve({ ok: true }),
      },
      browser: {
        runtime: {
          id: "browse@opencode.ai",
          getURL: (p: string) => `moz-extension://1234-5678/${p}`,
          getManifest: () => ({ version: "0.4.0" }),
          onMessage: {
            addListener: (fn: (msg: unknown, sender: unknown) => Promise<unknown> | undefined) => {
              uiListener = fn
            },
          },
        },
        tabs: {
          get: async (id: number) => {
            if (id === 999) throw new Error("Invalid tab ID: 999")
            return { id, windowId: 1, url: "https://example.com", active: id === activeTabId }
          },
          query: async (q: { windowId?: number; active?: boolean }) => {
            if (q.active) return [{ id: activeTabId, windowId: 1, active: true }]
            return [{ id: 10, windowId: 1, active: activeTabId === 10 }]
          },
          captureTab: async () => {
            throw new Error("captureTab unavailable in test")
          },
          captureVisibleTab: async () => {
            captureVisibleCalls++
            // Simulate focus switching to another tab mid-capture
            activeTabId = 20
            return "data:image/png;base64,ZmFrZQ=="
          },
          update: async (id: number) => ({ id, windowId: 1 }),
        },
        windows: {
          create: async (opts: unknown) => {
            windowsCreateOpts = opts
            return { id: 5, tabs: [{ id: 50 }] }
          },
          update: async () => ({}),
        },
      },
    }
    sandbox.globalThis = sandbox
    vm.runInNewContext(bgSrc, sandbox)

    // Content script on a web page cannot invoke privileged bfxUi commands even though sender.id matches
    const fromContent = uiListener!(
      { bfxUi: "connect", address: "127.0.0.1:9999", code: "ABCD1234" },
      { id: "browse@opencode.ai", url: "https://evil.example/page" },
    )
    expect(fromContent).toBeUndefined()
    expect(connectCalled).toBe(false)

    // Own popup UI page is allowed
    const fromPopup = await uiListener!(
      { bfxUi: "connect", address: "127.0.0.1:19988", code: "ABCD1234" },
      { id: "browse@opencode.ai", url: "moz-extension://1234-5678/popup.html" },
    )
    expect(fromPopup).toEqual({ ok: true })
    expect(connectCalled).toBe(true)

    const bg = sandbox.BfxBackground as {
      handleRpc: (m: string, p: Record<string, unknown>) => Promise<unknown>
      captureTabScreenshot: (tab: { id: number; windowId: number; active: boolean }, opts: Record<string, unknown>) => Promise<string>
    }

    // Fallback discards result if active tab changed mid-capture
    await expect(bg.captureTabScreenshot({ id: 10, windowId: 1, active: true }, { format: "png" })).rejects.toMatchObject({
      code: "unsupported",
    })
    expect(captureVisibleCalls).toBe(1)

    // Inactive tab when captureTab fails throws typed unsupported (not unclassified error)
    await expect(bg.captureTabScreenshot({ id: 10, windowId: 1, active: false }, { format: "png" })).rejects.toMatchObject({
      code: "unsupported",
    })

    // Missing besideTabId maps to typed stale error
    await expect(bg.handleRpc("tabs.create", { besideTabId: 999, active: false })).rejects.toMatchObject({ code: "stale" })

    // Background newWindow does not steal focus
    await bg.handleRpc("tabs.create", { newWindow: true, active: false, url: "https://example.com" })
    expect(windowsCreateOpts).toEqual({ focused: false, url: "https://example.com" })
  })

  test("network.js filters out unrelated tabs and tracks webRequest redirect hops", () => {
    const netSrc = fs.readFileSync(path.join(root, "firefox-ext", "network.js"), "utf8")
    const listeners: Record<string, (...args: unknown[]) => void> = {}
    const reg = (name: string) => ({ addListener: (fn: (...args: unknown[]) => void) => { listeners[name] = fn } })
    const sandbox: Record<string, unknown> = {
      Set, Map, Array, String, JSON, TextDecoder, Uint8Array,
      browser: {
        tabs: { onCreated: reg("tabs.onCreated"), onRemoved: reg("tabs.onRemoved") },
        webNavigation: {
          onBeforeNavigate: reg("nav.before"),
          onCommitted: reg("nav.committed"),
          onDOMContentLoaded: reg("nav.dcl"),
          onCompleted: reg("nav.completed"),
          onReferenceFragmentUpdated: reg("nav.frag"),
          onHistoryStateUpdated: reg("nav.hist"),
          onErrorOccurred: reg("nav.err"),
        },
        webRequest: {
          onBeforeRequest: reg("req.before"),
          onSendHeaders: reg("req.send"),
          onBeforeRedirect: reg("req.redirect"),
          onResponseStarted: reg("req.resp"),
          onCompleted: reg("req.done"),
          onErrorOccurred: reg("req.err"),
        },
      },
    }
    sandbox.globalThis = sandbox
    vm.runInNewContext(netSrc, sandbox)

    const emitted: Array<{ event: string; params: Record<string, unknown> }> = []
    const net = sandbox.BfxNetwork as {
      trackedTabs: Set<number>
      networkCaptureTabs: Set<number>
      clearAll: () => void
      attachListeners: (emit: (e: string, p: Record<string, unknown>) => void) => void
    }
    net.attachListeners((event, params) => emitted.push({ event, params }))

    // Unrelated user tab creation is NOT forwarded
    listeners["tabs.onCreated"]({ id: 100, openerTabId: 99, windowId: 1, url: "https://private.example/secret" })
    expect(emitted).toEqual([])

    // Popup opened by a tracked agent tab IS forwarded
    net.trackedTabs.add(10)
    net.networkCaptureTabs.add(10)
    listeners["tabs.onCreated"]({ id: 101, openerTabId: 10, windowId: 1, url: "https://app.example/popup" })
    expect(emitted.length).toBe(1)
    expect(emitted[0].event).toBe("tab.created")
    emitted.length = 0

    // Redirect hop chain on reused Firefox requestId "77"
    listeners["req.before"]({ tabId: 10, frameId: 0, requestId: "77", url: "https://a.test/start", method: "GET", type: "main_frame" })
    listeners["req.redirect"]({
      tabId: 10,
      requestId: "77",
      url: "https://a.test/start",
      statusCode: 302,
      statusLine: "HTTP/1.1 302 Found",
      responseHeaders: [{ name: "Location", value: "https://a.test/end" }],
    })
    listeners["req.before"]({ tabId: 10, frameId: 0, requestId: "77", url: "https://a.test/end", method: "GET", type: "main_frame" })
    listeners["req.resp"]({ tabId: 10, requestId: "77", statusCode: 200, statusLine: "HTTP/1.1 200 OK", responseHeaders: [] })
    listeners["req.done"]({ tabId: 10, requestId: "77", statusCode: 200, responseHeaders: [] })

    expect(emitted.map((e) => [e.event, e.params.requestId, e.params.redirectOf ?? null])).toEqual([
      ["net.request", "77", null],
      ["net.response", "77", null],
      ["net.finished", "77", null],
      ["net.request", "77:r1", "https://a.test/start"],
      ["net.response", "77:r1", null],
      ["net.finished", "77:r1", null],
    ])
  })

  test("relay-client.js clears tracked state on close and parks unpaired/refused clients without reconnect loops", async () => {
    const cryptoSrc = fs.readFileSync(path.join(root, "firefox-ext", "pairing-crypto.js"), "utf8")
    const clientSrc = fs.readFileSync(path.join(root, "firefox-ext", "relay-client.js"), "utf8")

    const storageData: Record<string, unknown> = {}
    const scheduledTimers: number[] = []
    const sockets: Array<{
      readyState: number
      sent: string[]
      onopen?: () => Promise<void>
      onclose?: (ev: { code: number; reason: string }) => Promise<void>
      close: () => void
    }> = []

    class FakeWS {
      static OPEN = 1
      readyState = 1
      sent: string[] = []
      onopen?: () => Promise<void>
      onmessage?: (ev: { data: string }) => Promise<void>
      onclose?: (ev: { code: number; reason: string }) => Promise<void>
      onerror?: () => void
      constructor() {
        sockets.push(this)
      }
      send(s: string) {
        this.sent.push(s)
      }
      close() {}
    }

    const trackedTabs = new Set<number>([1, 2])
    const networkCaptureTabs = new Set<number>([1])
    let clearAllCalls = 0
    let lastBadge = ""

    const sandbox: Record<string, unknown> = {
      Object, Array, JSON, Math, Number, String, Boolean, Set, Map, Promise, Error, Date, RegExp,
      crypto: globalThis.crypto,
      TextEncoder: globalThis.TextEncoder,
      Uint8Array: globalThis.Uint8Array,
      atob: globalThis.atob,
      btoa: globalThis.btoa,
      WebSocket: FakeWS,
      fetch: async () => ({ ok: false }),
      setTimeout: (_fn: () => void, ms: number) => {
        scheduledTimers.push(ms)
        return scheduledTimers.length
      },
      clearTimeout: () => {},
      BfxNetwork: {
        trackedTabs,
        networkCaptureTabs,
        clearAll: () => {
          clearAllCalls++
          trackedTabs.clear()
          networkCaptureTabs.clear()
        },
      },
      browser: {
        runtime: {
          getURL: (p: string) => `moz-extension://uuid/${p}`,
          getManifest: () => ({ version: "0.4.0" }),
          getBrowserInfo: async () => ({ name: "Firefox", version: "145.0" }),
        },
        browserAction: {
          setBadgeText: async ({ text }: { text: string }) => {
            lastBadge = text
          },
          setBadgeBackgroundColor: async () => {},
        },
        storage: {
          local: {
            get: async () => ({ ...storageData }),
            set: async (obj: Record<string, unknown>) => Object.assign(storageData, obj),
            remove: async (keys: string[]) => {
              for (const k of keys) delete storageData[k]
            },
          },
          onChanged: { addListener: () => {} },
        },
      },
    }
    sandbox.globalThis = sandbox
    vm.runInNewContext(cryptoSrc, sandbox)
    vm.runInNewContext(clientSrc, sandbox)

    const relay = sandbox.BfxRelay as { start: (fn: () => Promise<unknown>) => void; getStatus: () => { status: string } }
    relay.start(async () => ({}))
    await new Promise((r) => setTimeout(r, 10))
    expect(sockets.length).toBe(1)

    // Unpaired client sends protocol presence, gets closed by relay, and PARKS (zero reconnect timers scheduled)
    await sockets[0].onopen!()
    trackedTabs.add(42)
    await sockets[0].onclose!({ code: 1000, reason: "" })
    expect(relay.getStatus().status).toBe("unpaired")
    expect(trackedTabs.size).toBe(0)
    expect(clearAllCalls).toBeGreaterThanOrEqual(2)
    expect(scheduledTimers).toEqual([])
    expect(lastBadge).toBe("!")
  })
})