import { describe, expect, test } from "bun:test"
import { createAutoPairInterceptor, hasPersistedCredentials, parsePairUrl } from "../firefox-ext/src/autopair"
import { createBackgroundController, setTabAuthorization } from "../firefox-ext/src/background"
import { createContentDispatcher } from "../firefox-ext/src/content/main"
import { handleDrag, handleKey, handlePointer, insertIntoEditable, resetInputState } from "../firefox-ext/src/content/input"
import { createNetworkManager, decodeBodyCapped } from "../firefox-ext/src/network"
import { FIREFOX_CAPABILITIES, FIREFOX_STORAGE_KEYS, parseLocalAddress } from "../firefox-ext/src/relay-client"
import { classifyCloseOutcome, createRelayConnection } from "../src/shared/connection"
import { closeCodeUserDisconnect, defaultRelayPort, firefoxExtensionRoute } from "../src/shared/wire"

type ListenerRecord = { fn: (...args: unknown[]) => unknown; filter?: unknown; extra?: unknown }

function makeWebRequestMock() {
  const active: Record<string, ListenerRecord[]> = {
    onBeforeRequest: [],
    onSendHeaders: [],
    onBeforeRedirect: [],
    onResponseStarted: [],
    onCompleted: [],
    onErrorOccurred: [],
  }
  const makeTarget = (name: keyof typeof active) => ({
    addListener(fn: (...args: unknown[]) => unknown, filter?: unknown, extra?: unknown) {
      active[name]!.push({ fn, filter, extra })
    },
    removeListener(fn: (...args: unknown[]) => unknown) {
      active[name] = active[name]!.filter((r) => r.fn !== fn)
    },
  })
  const totalCount = () => Object.values(active).reduce((sum, list) => sum + list.length, 0)
  return {
    active,
    totalCount,
    api: {
      onBeforeRequest: makeTarget("onBeforeRequest"),
      onSendHeaders: makeTarget("onSendHeaders"),
      onBeforeRedirect: makeTarget("onBeforeRedirect"),
      onResponseStarted: makeTarget("onResponseStarted"),
      onCompleted: makeTarget("onCompleted"),
      onErrorOccurred: makeTarget("onErrorOccurred"),
    },
  }
}

function makeSimpleEvent() {
  const fns: Array<(...args: unknown[]) => unknown> = []
  return {
    fns,
    addListener(fn: (...args: unknown[]) => unknown) {
      fns.push(fn)
    },
    removeListener(fn: (...args: unknown[]) => unknown) {
      const idx = fns.indexOf(fn)
      if (idx >= 0) fns.splice(idx, 1)
    },
    fire(...args: unknown[]) {
      for (const fn of [...fns]) fn(...args)
    },
  }
}

describe("P0-2 & P1-1: Dynamic webRequest bodies:false enforcement and strict tab ownership grants", () => {
  test("zero webRequest listeners at idle; bodies:false never requests requestBody/requestHeaders or transmits postData; unrelated personal tabs ignored", async () => {
    const wr = makeWebRequestMock()
    const tabsOnCreated = makeSimpleEvent()
    const tabsOnRemoved = makeSimpleEvent()
    const navEv = () => makeSimpleEvent()
    const g = globalThis as Record<string, unknown>
    const prevBrowser = g.browser
    let captureVisibleCalled = false
    const createdTabCalls: unknown[] = []
    const createdWinCalls: unknown[] = []

    g.browser = {
      runtime: { id: "browse@anoma.ly", getURL: (p: string) => `moz-extension://id/${p}`, getManifest: () => ({ version: "0.4.0" }) },
      tabs: {
        onCreated: tabsOnCreated,
        onRemoved: tabsOnRemoved,
        get: async (id: number) => ({ id, windowId: 1, url: id === 10 ? "https://agent.test" : "https://bank.personal", active: true }),
        query: async () => [
          { id: 10, windowId: 1, url: "https://agent.test" },
          { id: 99, windowId: 1, url: "https://bank.personal" },
        ],
        create: async (opts: unknown) => {
          createdTabCalls.push(opts)
          return { id: 10, windowId: 1, active: false }
        },
        update: async (id: number) => ({ id, windowId: 1 }),
        reload: async () => {},
        remove: async () => {},
        captureTab: async () => {
          throw new Error("captureTab unavailable")
        },
        captureVisibleTab: async () => {
          captureVisibleCalled = true
          return "data:image/png;base64,TEVBSw=="
        },
        sendMessage: async () => ({ ok: true, docToken: "d1", result: {} }),
      },
      windows: {
        create: async (opts: unknown) => {
          createdWinCalls.push(opts)
          return { id: 2, tabs: [{ id: 11, windowId: 2 }] }
        },
        update: async () => ({}),
      },
      webNavigation: {
        getAllFrames: async () => [{ frameId: 0, parentFrameId: -1, url: "https://agent.test" }],
        onBeforeNavigate: navEv(),
        onCommitted: navEv(),
        onDOMContentLoaded: navEv(),
        onCompleted: navEv(),
        onReferenceFragmentUpdated: navEv(),
        onHistoryStateUpdated: navEv(),
        onErrorOccurred: navEv(),
      },
      webRequest: wr.api,
    }

    try {
      const emitted: Array<{ event: string; params: Record<string, unknown> }> = []
      const net = createNetworkManager()
      net.attachListeners((event, params) => emitted.push({ event, params }))
      const bg = createBackgroundController(net, () => {})

      // Idle invariant: ZERO webRequest listeners registered before capture starts!
      expect(wr.totalCount()).toBe(0)

      // P1-1: tabs.list is removed!
      await expect(bg.handleRpc("tabs.list", {})).rejects.toMatchObject({ code: "unsupported" })

      // P1-1: Unlent personal tab 99 CANNOT be read, attached, driven, screenshotted, used as besideTabId, or closed!
      for (const [method, params] of [
        ["tabs.attach", { tabId: 99, leaseId: "l1" }],
        ["tabs.frames", { tabId: 99 }],
        ["tabs.navigate", { tabId: 99, url: "https://evil.test" }],
        ["tabs.reload", { tabId: 99 }],
        ["tabs.screenshot", { tabId: 99 }],
        ["tabs.captureNetwork", { tabId: 99, enabled: true, leaseId: "c1", bodies: false }],
        ["tabs.close", { tabId: 99 }],
        ["tabs.create", { besideTabId: 99 }],
        ["frame.rpc", { tabId: 99, frameId: 0, action: "ping", payload: {} }],
        ["frame.evalMain", { tabId: 99, frameId: 0, code: "1" }],
      ] as const) {
        await expect(bg.handleRpc(method, params as Record<string, unknown>)).rejects.toMatchObject({ code: "refused" })
      }
      // tabs.windows never exposes personal tab 99 even when explicitly queried or omitted
      expect(await bg.handleRpc("tabs.windows", { tabIds: [99] })).toEqual({})
      expect(await bg.handleRpc("tabs.windows", {})).toEqual({})

      // P1-1: Explicit about:blank is preserved for BOTH tabs.create and windows.create!
      await bg.handleRpc("tabs.create", { url: "about:blank", active: false })
      expect(createdTabCalls[0]).toEqual({ url: "about:blank", active: false })
      await bg.handleRpc("tabs.create", { newWindow: true, url: "about:blank", active: false })
      expect(createdWinCalls[0]).toEqual({ focused: false, url: "about:blank" })

      // P1-1: Screenshot NEVER falls back to captureVisibleTab!
      await expect(bg.handleRpc("tabs.screenshot", { tabId: 10 })).rejects.toMatchObject({ code: "unsupported" })
      expect(captureVisibleCalled).toBe(false)

      // P0-2: Enable metadata-only capture (bodies: false) on authorized tab 10
      await bg.handleRpc("tabs.captureNetwork", { tabId: 10, enabled: true, leaseId: "cap-1", bodies: false })
      expect(wr.active.onBeforeRequest).toHaveLength(1)
      expect(wr.active.onBeforeRequest[0]!.filter).toEqual({ urls: ["<all_urls>"], tabId: 10 })
      expect(wr.active.onBeforeRequest[0]!.extra).toBeUndefined() // NEVER ["requestBody"]!
      expect(wr.active.onSendHeaders).toHaveLength(0) // NEVER ["requestHeaders"]!

      // Conflicting bodies:true lease on same tab is refused
      await expect(
        bg.handleRpc("tabs.captureNetwork", { tabId: 10, enabled: true, leaseId: "cap-2", bodies: true }),
      ).rejects.toMatchObject({ code: "refused" })

      // Fire request with sensitive POST body & personal tab 99 request
      wr.active.onBeforeRequest[0]!.fn({
        tabId: 10,
        frameId: 0,
        requestId: "r1",
        url: "https://agent.test/login",
        method: "POST",
        type: "xmlhttprequest",
        requestBody: { formData: { password: ["super-secret-password"] } },
      })
      wr.active.onBeforeRequest[0]!.fn({
        tabId: 99,
        frameId: 0,
        requestId: "r-personal",
        url: "https://bank.personal/transfer",
        method: "POST",
        type: "xmlhttprequest",
      })
      wr.active.onResponseStarted[0]!.fn({
        tabId: 10,
        requestId: "r1",
        statusCode: 200,
        statusLine: "HTTP/1.1 200 OK",
        responseHeaders: [
          { name: "Content-Type", value: "application/json" },
          { name: "Set-Cookie", value: "session=secret123" },
          { name: "Authorization", value: "Bearer topsecret" },
        ],
      })

      expect(emitted).toHaveLength(2)
      expect(emitted[0]!.event).toBe("net.request")
      expect("postData" in emitted[0]!.params).toBe(false)
      expect(JSON.stringify(emitted)).not.toContain("super-secret-password")
      expect(JSON.stringify(emitted)).not.toContain("secret123")
      expect(JSON.stringify(emitted)).not.toContain("topsecret")
      expect(emitted[1]!.params.headers).toEqual([["Content-Type", "application/json"]])

      // Disabling capture lease removes ALL webRequest listeners cleanly
      await bg.handleRpc("tabs.captureNetwork", { tabId: 10, enabled: false, leaseId: "cap-1" })
      expect(wr.totalCount()).toBe(0)

      // bodies:true caps raw bytes BEFORE decoding
      const big = new TextEncoder().encode("A".repeat(100)).buffer
      expect(decodeBodyCapped({ raw: [{ bytes: big }] }, 16)).toBe("A".repeat(16))

      // Popup from personal tab 99 is NOT granted/forwarded; popup from authorized tab 10 IS
      emitted.length = 0
      tabsOnCreated.fire({ id: 200, openerTabId: 99, windowId: 1, url: "https://private.test" })
      expect(net.isAuthorized(200)).toBe(false)
      expect(emitted).toEqual([])
      tabsOnCreated.fire({ id: 201, openerTabId: 10, windowId: 1, url: "https://agent.test/popup" })
      expect(net.isAuthorized(201)).toBe(true)
      expect(emitted[0]!.event).toBe("tab.created")

      // Disconnecting clears ALL grants
      net.clearAll()
      expect(net.isAuthorized(10)).toBe(false)
      expect(net.isAuthorized(201)).toBe(false)
    } finally {
      g.browser = prevBrowser
    }
  })
})

describe("P1-4: Connection close-code matrix, unpair race, and single reconnect owner", () => {
  test("terminal close codes (4001..4007) NEVER auto-reconnect; transient drops (1006/1011) DO", () => {
    const tokenCred = { kind: "token" as const, token: "t".repeat(43) }
    for (const code of [4001, 4002, 4003, 4004, 4005, 4006, closeCodeUserDisconnect]) {
      const d = classifyCloseOutcome({ code, reason: null, wasTrusted: true, credential: tokenCred })
      expect(d.shouldReconnect, `close code ${code} must be terminal`).toBe(false)
    }
    expect(classifyCloseOutcome({ code: 4001, reason: null, wasTrusted: true, credential: tokenCred }).status).toBe("replaced")
    expect(classifyCloseOutcome({ code: 4003, reason: null, wasTrusted: true, credential: tokenCred }).status).toBe("incompatible")
    expect(classifyCloseOutcome({ code: closeCodeUserDisconnect, reason: null, wasTrusted: true, credential: tokenCred }).status).toBe("disconnected")
    expect(classifyCloseOutcome({ code: 1006, reason: null, wasTrusted: true, credential: tokenCred }).shouldReconnect).toBe(true)
    expect(classifyCloseOutcome({ code: 1011, reason: null, wasTrusted: false, credential: tokenCred }).shouldReconnect).toBe(true)
  })

  test("unpair invalidates in-flight handshake before storage write and connectTo reconnects once (single owner)", async () => {
    const store = new Map<string, unknown>([
      [FIREFOX_STORAGE_KEYS.tokens, { "127.0.0.1:19988": "t".repeat(43) }],
      [FIREFOX_STORAGE_KEYS.address, "127.0.0.1:19988"],
    ])
    const onChangedListeners: Array<(changes: Record<string, { newValue?: unknown }>, area: string) => void> = []
    const storage = {
      async get(keys: string | string[]) {
        const list = Array.isArray(keys) ? keys : [keys]
        const out: Record<string, unknown> = {}
        for (const k of list) if (store.has(k)) out[k] = store.get(k)
        return out
      },
      async set(items: Record<string, unknown>) {
        const changes: Record<string, { newValue?: unknown }> = {}
        for (const [k, v] of Object.entries(items)) {
          store.set(k, v)
          changes[k] = { newValue: v }
        }
        for (const fn of onChangedListeners) fn(changes, "local")
      },
      async remove(keys: string | string[]) {
        const list = Array.isArray(keys) ? keys : [keys]
        const changes: Record<string, { newValue?: unknown }> = {}
        for (const k of list) {
          store.delete(k)
          changes[k] = { newValue: undefined }
        }
        for (const fn of onChangedListeners) fn(changes, "local")
      },
    }

    const sockets: Array<{
      url: string
      readyState: number
      sent: string[]
      onopen?: () => void
      onmessage?: (ev: { data: string }) => void
      onclose?: (ev: { code: number; reason: string }) => void
      send: (d: string) => void
      close: (code?: number, reason?: string) => void
    }> = []

    const conn = createRelayConnection({
      storage,
      keys: FIREFOX_STORAGE_KEYS,
      route: firefoxExtensionRoute,
      defaultPort: defaultRelayPort,
      allowLegacy: false,
      capabilities: FIREFOX_CAPABILITIES,
      parseAddress: parseLocalAddress,
      readPairingFile: async () => undefined,
      manifestVersion: () => "0.4.0",
      browserInfo: async () => ({ name: "Firefox", version: "145.0" }),
      handshakeTimeoutMs: 200,
      retryDelayFn: () => 50,
      createSocket: (url) => {
        const fake: (typeof sockets)[number] = {
          url,
          readyState: 1,
          sent: [],
          send(d: string) {
            this.sent.push(d)
          },
          close(code = 1000, reason = "") {
            this.readyState = 3
            this.onclose?.({ code, reason })
          },
        }
        sockets.push(fake)
        return fake as unknown as WebSocket
      },
    })
    onChangedListeners.push((changes, area) => conn.handleStorageChanged(changes, area))

    conn.start(async () => ({ ok: true }))
    await Bun.sleep(20)
    expect(sockets).toHaveLength(1)

    // Unpair closes the socket, removes token, and does NOT auto-reconnect
    await conn.unpair()
    expect(conn.getStatus().status).toBe("unpaired")
    expect(store.get(FIREFOX_STORAGE_KEYS.tokens)).toEqual({})

    // Close 4007 (user disconnect) never triggers another socket creation
    const countBefore = sockets.length
    await Bun.sleep(80)
    expect(sockets.length).toBe(countBefore)

    // connectTo with new code writes storage once -> onChanged triggers EXACTLY ONE new socket (not two!)
    const socketsBeforeConnect = sockets.length
    const connectPromise = conn.connectTo("127.0.0.1:19988", "ABCD-EFGH")
    await Bun.sleep(25)
    expect(sockets.length - socketsBeforeConnect).toBe(1)
    sockets[sockets.length - 1]!.close(4007, "Disconnected by user")
    const res = await connectPromise
    expect(res.ok).toBe(false)
    expect(res.state?.status).toBe("disconnected")
  })
})

describe("P1-5: Honest synthetic input (no stray click on drag, real drop acceptance, edit outcomes, Tab unsupported)", () => {
  test("non-draggable drag suppresses stray click, HTML5 drag checks dragover preventDefault, and non-editable insertText / Tab fail honestly", () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevWin = g.window
    const prevMouse = g.MouseEvent
    const prevPointer = g.PointerEvent
    const prevDrag = g.DragEvent
    const prevDT = g.DataTransfer
    const prevKey = g.KeyboardEvent
    const prevInput = g.InputEvent

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(type: string, public init?: Record<string, unknown>) {
        this.type = type
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }
    const makeEl = (name: string, opts: { draggable?: boolean; acceptDrop?: boolean; cancelDragStart?: boolean } = {}) => {
      const events: string[] = []
      return {
        nodeType: 1,
        tagName: "DIV",
        draggable: Boolean(opts.draggable),
        isContentEditable: false,
        tabIndex: -1,
        parentElement: null,
        events,
        dispatchEvent(ev: FakeEvent) {
          events.push(ev.type)
          if (ev.type === "dragstart" && opts.cancelDragStart) ev.preventDefault()
          if (ev.type === "dragover" && opts.acceptDrop) ev.preventDefault()
          return !ev.defaultPrevented
        },
        name,
      }
    }

    const srcNonDrag = makeEl("src")
    const dstButton = makeEl("dst")
    let hitMap = (x: number, _y: number) => (x < 50 ? srcNonDrag : dstButton)

    g.MouseEvent = FakeEvent
    g.PointerEvent = FakeEvent
    g.DragEvent = FakeEvent
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent
    g.DataTransfer = class {}
    g.window = { screenX: 0, screenY: 0, scrollBy: () => {} }
    g.document = {
      documentElement: makeEl("html"),
      body: makeEl("body"),
      activeElement: dstButton,
      elementFromPoint: (x: number, y: number) => hitMap(x, y),
    }

    try {
      resetInputState()

      // 1. Non-draggable drag from src -> dst MUST NOT fire a stray click on dstButton!
      const fallbackRes = handleDrag({ fromX: 10, fromY: 10, toX: 100, toY: 10 })
      expect(fallbackRes.outcome).toBe("not_draggable")
      expect(dstButton.events).not.toContain("click")

      // 2. Pointer down on src, pointer up on dst MUST NOT fire click on dst!
      srcNonDrag.events.length = 0
      dstButton.events.length = 0
      handlePointer({ kind: "down", x: 10, y: 10, button: "left" })
      handlePointer({ kind: "up", x: 100, y: 10, button: "left" })
      expect(dstButton.events).not.toContain("click")

      // 3. Pointer down + up on SAME target DOES fire click
      dstButton.events.length = 0
      handlePointer({ kind: "down", x: 100, y: 10, button: "left" })
      handlePointer({ kind: "up", x: 100, y: 10, button: "left" })
      expect(dstButton.events).toContain("click")

      // 4. HTML5 dragstart cancelled -> outcome: "cancelled"
      const dragCancelSrc = makeEl("cancelSrc", { draggable: true, cancelDragStart: true })
      hitMap = (x: number) => (x < 50 ? dragCancelSrc : dstButton)
      expect(handleDrag({ fromX: 10, fromY: 10, toX: 100, toY: 10 }).outcome).toBe("cancelled")

      // 5. HTML5 dragover NOT prevented -> outcome: "not_accepted" and NO drop event dispatched
      const dragOkSrc = makeEl("okSrc", { draggable: true })
      const rejectDst = makeEl("rejectDst", { acceptDrop: false })
      hitMap = (x: number) => (x < 50 ? dragOkSrc : rejectDst)
      expect(handleDrag({ fromX: 10, fromY: 10, toX: 100, toY: 10 }).outcome).toBe("not_accepted")
      expect(rejectDst.events).not.toContain("drop")

      // 6. HTML5 dragover prevented -> dispatches drop and reports "dropped"
      const acceptDst = makeEl("acceptDst", { acceptDrop: true })
      hitMap = (x: number) => (x < 50 ? dragOkSrc : acceptDst)
      expect(handleDrag({ fromX: 10, fromY: 10, toX: 100, toY: 10 }).outcome).toBe("dropped")
      expect(acceptDst.events).toContain("drop")

      // 7. Non-editable insertIntoEditable, cancelled beforeinput, and execCommand=false fail honestly
      const ins = insertIntoEditable(dstButton as unknown as Element, "hello")
      expect(ins.ok).toBe(false)

      const ceEl = {
        ...makeEl("ce"),
        isContentEditable: true,
        dispatchEvent: () => true,
      }
      ;(g.document as Record<string, unknown>).execCommand = () => false
      expect(insertIntoEditable(ceEl as unknown as Element, "hello")).toMatchObject({ ok: false, code: "unsupported" })

      const ceCancelled = {
        ...makeEl("ceCancel"),
        isContentEditable: true,
        dispatchEvent: () => false,
      }
      expect(insertIntoEditable(ceCancelled as unknown as Element, "hello")).toMatchObject({ ok: false, code: "refused" })

      // 8. Synthetic Tab keydown fails honestly as unsupported
      const tabKey = handleKey({ down: true, key: "Tab" })
      expect(tabKey.ok).toBe(false)
      expect(tabKey.code).toBe("unsupported")
    } finally {
      g.document = prevDoc
      g.window = prevWin
      g.MouseEvent = prevMouse
      g.PointerEvent = prevPointer
      g.DragEvent = prevDrag
      g.DataTransfer = prevDT
      g.KeyboardEvent = prevKey
      g.InputEvent = prevInput
    }
  })

  test("findFrameElement refuses sole-child guessing when identifying attributes disagree", async () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevBrowser = g.browser
    const soleIframe = {
      tagName: "IFRAME",
      src: "https://real.example/frame",
      name: "real-name",
      getAttribute: (k: string) => (k === "src" ? "https://real.example/frame" : "real-name"),
    }
    g.browser = { runtime: { id: "browse@anoma.ly" } }
    g.document = { querySelectorAll: () => [soleIframe] }
    try {
      const dispatcher = createContentDispatcher()
      await expect(
        dispatcher.dispatch("findFrameElement", { url: "https://wrong.example/other", name: "wrong-name" }),
      ).rejects.toThrow("iframe element not found")
    } finally {
      g.document = prevDoc
      g.browser = prevBrowser
    }
  })
})
describe("Pass 2 blockers: formData UTF-8 encoding, attach reservation, grant revalidation, MAIN identity, lent tabs, and strict synthetic edits", () => {
  test("decodeBodyCapped serializes formData as x-www-form-urlencoded and enforces UTF-8 byte limits including keys", () => {
    // 1. Standard login formData is encoded as true x-www-form-urlencoded (NOT JSON) so redactors scrub `password`
    const login = decodeBodyCapped({ formData: { username: ["alice"], password: ["hunter2!"] } }, 1024)
    expect(login).toBe("username=alice&password=hunter2%21")

    // 2. Multi-byte UTF-8 keys and values are strictly budgeted in UTF-8 bytes (not UTF-16 code units)
    const enc = new TextEncoder()
    const emojiForm = decodeBodyCapped({ formData: { "🔑": ["🔒secret", "extra"], other: ["val"] } }, 24)
    expect(emojiForm).not.toBeNull()
    expect(enc.encode(emojiForm!).byteLength).toBeLessThanOrEqual(24)
    expect(emojiForm!.startsWith("%F0%9F%94%91=")).toBe(true)

    // 3. Key exceeding budget is omitted cleanly rather than producing a broken fragment
    const keyTooBig = decodeBodyCapped({ formData: { very_long_key_name: ["v"] } }, 8)
    expect(keyTooBig).toBe("")

    // 4. Raw body truncated mid-UTF-8-sequence trims trailing incomplete byte so UTF-8 length stays <= maxBytes
    const rawBytes = new TextEncoder().encode("ab😀cd") // 2 + 4 + 2 = 8 bytes
    const rawOut = decodeBodyCapped({ raw: [{ bytes: rawBytes.buffer }] }, 4) // cuts in middle of 4-byte emoji
    expect(rawOut).toBe("ab")
    expect(enc.encode(rawOut!).byteLength).toBeLessThanOrEqual(4)
  })

  test("cancelled tabs.attach reservation cannot resurrect tracking, and revoked grants/disconnects block close, screenshot, and MAIN eval", async () => {
    const g = globalThis as Record<string, unknown>
    const prevBrowser = g.browser

    let resolveTabsGet!: (tab: { id: number; windowId: number; url: string }) => void
    let resolveTabsQuery!: (tabs: Array<{ id: number }>) => void
    let removedTabs: number[] = []
    let capturedTabs: number[] = []
    let executedTargets: unknown[] = []
    let postPingShouldFail = false
    let pingCount = 0

    g.browser = {
      runtime: { id: "browse@anoma.ly", getManifest: () => ({ version: "0.4.0" }) },
      tabs: {
        get: (id: number) =>
          id === 20
            ? new Promise((r) => {
                resolveTabsGet = r
              })
            : Promise.resolve({ id, windowId: 1, url: "https://agent.test" }),
        query: () =>
          new Promise((r) => {
            resolveTabsQuery = r
          }),
        remove: async (id: number) => {
          removedTabs.push(id)
        },
        update: async (id: number) => ({ id, windowId: 1 }),
        captureTab: async (id: number) => {
          capturedTabs.push(id)
          return "data:image/png;base64,AAAA"
        },
        sendMessage: async (_tabId: number, msg: { action?: string }) => {
          if (msg.action === "ping") {
            pingCount++
            if (postPingShouldFail && pingCount % 2 === 0) throw new Error("frame navigated")
            return { ok: true, docToken: "tok-verified", result: { docToken: "tok-verified" } }
          }
          return { ok: true, docToken: "tok-verified", result: { kind: "json", value: 1 } }
        },
        executeScript: async () => [],
        onCreated: { addListener: () => {}, removeListener: () => {} },
        onRemoved: { addListener: () => {}, removeListener: () => {} },
      },
      windows: { create: async () => ({ id: 1, tabs: [] }), update: async () => ({}) },
      webNavigation: {
        getAllFrames: async () => [{ frameId: 0, parentFrameId: -1, url: "https://agent.test", documentId: "doc-uuid-1" }],
        getFrame: async () => ({ frameId: 0, parentFrameId: -1, url: "https://agent.test", documentId: "doc-uuid-1" }),
        onBeforeNavigate: { addListener: () => {}, removeListener: () => {} },
        onCommitted: { addListener: () => {}, removeListener: () => {} },
        onDOMContentLoaded: { addListener: () => {}, removeListener: () => {} },
        onCompleted: { addListener: () => {}, removeListener: () => {} },
        onReferenceFragmentUpdated: { addListener: () => {}, removeListener: () => {} },
        onHistoryStateUpdated: { addListener: () => {}, removeListener: () => {} },
        onErrorOccurred: { addListener: () => {}, removeListener: () => {} },
      },
      webRequest: {
        onBeforeRequest: { addListener: () => {}, removeListener: () => {} },
        onSendHeaders: { addListener: () => {}, removeListener: () => {} },
        onBeforeRedirect: { addListener: () => {}, removeListener: () => {} },
        onResponseStarted: { addListener: () => {}, removeListener: () => {} },
        onCompleted: { addListener: () => {}, removeListener: () => {} },
        onErrorOccurred: { addListener: () => {}, removeListener: () => {} },
      },
      scripting: {
        executeScript: async (opts: { target: unknown }) => {
          executedTargets.push(opts.target)
          return [{ result: { ok: true, value: 42 } }]
        },
      },
    }

    try {
      const net = createNetworkManager()
      const ctrl = createBackgroundController(net, () => {})

      // 1. Concurrent detach during pending tabs.attach invalidates the reservation
      net.grantTab(20, "created")
      const attachPromise = ctrl.handleRpc("tabs.attach", { tabId: 20, leaseId: "attach-1" })
      const detachRes = await ctrl.handleRpc("tabs.detach", { tabId: 20, leaseId: "attach-1" })
      expect(detachRes).toEqual({ ok: true })
      resolveTabsGet({ id: 20, windowId: 1, url: "https://agent.test" })
      await expect(attachPromise).rejects.toMatchObject({ code: "stale" })
      expect(net.isTracked(20)).toBe(false)

      // 2. Revoking a grant during tabs.close prevents tabs.remove
      net.grantTab(21, "created")
      const closePromise = ctrl.handleRpc("tabs.close", { tabId: 21 })
      net.revokeTab(21, false)
      resolveTabsQuery([{ id: 1 }, { id: 21 }])
      await expect(closePromise).rejects.toMatchObject({ code: "refused" })
      expect(removedTabs).toEqual([])

      // 3. Disconnecting during tabs.screenshot prevents captureTab
      let connected = true
      net.grantTab(20, "created")
      const shotPromise = ctrl.handleRpc("tabs.screenshot", { tabId: 20 }, () => connected)
      connected = false
      resolveTabsGet({ id: 20, windowId: 1, url: "https://agent.test" })
      await expect(shotPromise).rejects.toMatchObject({ code: "disconnected" })
      expect(capturedTabs).toEqual([])

      // 4. MAIN eval requires expectedDocToken, binds documentIds, and fails closed if post-ping fails
      net.grantTab(22, "created")
      await expect(ctrl.handleRpc("frame.evalMain", { tabId: 22, frameId: 0, code: "1+1" })).rejects.toMatchObject({ code: "stale" })
      const okMain = await ctrl.handleRpc("frame.evalMain", { tabId: 22, frameId: 0, code: "1+1", expectedDocToken: "tok-verified" })
      expect(okMain).toMatchObject({ docToken: "tok-verified", result: { kind: "json", value: 42 } })
      expect(executedTargets[0]).toEqual({ tabId: 22, documentIds: ["doc-uuid-1"] })

      postPingShouldFail = true
      await expect(
        ctrl.handleRpc("frame.evalMain", { tabId: 22, frameId: 0, code: "1+1", expectedDocToken: "tok-verified" }),
      ).rejects.toMatchObject({ code: "stale" })

      // 5. Lent tab refuses tabs.close, releases without closing via tabs.release, and revokes on final tabs.detach
      net.grantTab(30, "lent")
      await expect(ctrl.handleRpc("tabs.close", { tabId: 30 })).rejects.toMatchObject({ code: "refused" })
      expect(removedTabs).toEqual([])
      await ctrl.handleRpc("tabs.release", { tabId: 30 })
      expect(net.isAuthorized(30)).toBe(false)
      expect(removedTabs).toEqual([])

      net.grantTab(31, "lent")
      await ctrl.handleRpc("tabs.attach", { tabId: 31, leaseId: "l-31" })
      expect(net.isAuthorized(31)).toBe(true)
      await ctrl.handleRpc("tabs.detach", { tabId: 31, leaseId: "l-31" })
      expect(net.isAuthorized(31)).toBe(false)
    } finally {
      g.browser = prevBrowser
    }
  })

  test("synthetic editing rejects unsupported input types, missing selection semantics, and browser-sanitized assignments", () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevInputCtor = g.HTMLInputElement
    const prevTextareaCtor = g.HTMLTextAreaElement
    const prevKey = g.KeyboardEvent
    const prevInputEv = g.InputEvent

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(type: string) {
        this.type = type
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }

    class FakeInput {
      type: string
      disabled = false
      readOnly = false
      selectionStart: number | null
      selectionEnd: number | null
      #value: string
      sanitize: ((v: string) => string) | null = null
      setSelectionRange?: (start: number, end: number) => void

      constructor(type: string, value: string, withSelection = true) {
        this.type = type
        this.#value = value
        this.selectionStart = withSelection ? value.length : null
        this.selectionEnd = withSelection ? value.length : null
        if (withSelection) {
          this.setSelectionRange = (s, e) => {
            this.selectionStart = s
            this.selectionEnd = e
          }
        }
      }
      get value() {
        return this.#value
      }
      set value(v: string) {
        this.#value = this.sanitize ? this.sanitize(v) : v
      }
      select() {}
      dispatchEvent() {
        return true
      }
    }

    g.HTMLInputElement = FakeInput
    g.HTMLTextAreaElement = class FakeTextarea {}
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent

    try {
      // 1. non-text input types (date / range / file) are rejected without mutating value
      for (const type of ["date", "range", "file"]) {
        const el = new FakeInput(type, "42", false)
        g.document = { activeElement: el, body: null, documentElement: null }
        expect(insertIntoEditable(el as unknown as Element, "abc").ok).toBe(false)
        expect(handleKey({ down: true, key: "Delete" }).ok).toBe(false)
        expect(handleKey({ down: true, key: "Backspace" }).ok).toBe(false)
        expect(handleKey({ down: true, key: "a", modifiers: 2 }).ok).toBe(false)
        expect(el.value).toBe("42")
      }

      // 2. Text input without selection semantics NEVER clears value on Delete
      const noSel = new FakeInput("text", "keep-me", false)
      g.document = { activeElement: noSel, body: null, documentElement: null }
      expect(handleKey({ down: true, key: "Delete" })).toEqual({ ok: true })
      expect(noSel.value).toBe("keep-me")

      // 3. Browser-sanitized / truncated assignment reverts and reports failure instead of false success
      const capped = new FakeInput("text", "hi", true)
      capped.sanitize = (v) => v.slice(0, 3) // simulates maxLength=3 truncation
      g.document = { activeElement: capped, body: null, documentElement: null }
      const outcome = insertIntoEditable(capped as unknown as Element, "world")
      expect(outcome).toMatchObject({ ok: false, code: "unsupported" })
      expect(capped.value).toBe("hi")

      // 4. Valid text edit succeeds and verifies exact mutation
      const okInput = new FakeInput("text", "hello", true)
      okInput.selectionStart = 2
      okInput.selectionEnd = 2
      g.document = { activeElement: okInput, body: null, documentElement: null }
      expect(insertIntoEditable(okInput as unknown as Element, "X")).toEqual({ ok: true })
      expect(okInput.value).toBe("heXllo")
      expect(handleKey({ down: true, key: "Delete" })).toEqual({ ok: true })
      expect(okInput.value).toBe("heXlo")
      expect(handleKey({ down: true, key: "Backspace" })).toEqual({ ok: true })
      expect(okInput.value).toBe("helo")

      // 5. maxlength trims insertions like user typing does (script-set values bypass it natively)
      const limited = Object.assign(new FakeInput("text", "", true), { maxLength: 5 })
      g.document = { activeElement: limited, body: null, documentElement: null }
      expect(insertIntoEditable(limited as unknown as Element, "abc")).toEqual({ ok: true })
      expect(insertIntoEditable(limited as unknown as Element, "defgh")).toEqual({ ok: true })
      expect(limited.value).toBe("abcde")
      expect(insertIntoEditable(limited as unknown as Element, "z")).toEqual({ ok: true })
      expect(limited.value).toBe("abcde")
      limited.selectionStart = 1
      limited.selectionEnd = 3
      expect(insertIntoEditable(limited as unknown as Element, "XYZ")).toEqual({ ok: true })
      expect(limited.value).toBe("aXYde")
    } finally {
      g.document = prevDoc
      g.HTMLInputElement = prevInputCtor
      g.HTMLTextAreaElement = prevTextareaCtor
      g.KeyboardEvent = prevKey
      g.InputEvent = prevInputEv
    }
  })
})

describe("Loopback pairing security: explicit confirmation, persisted-credential guard, history scrubbing, and idempotent tab authorization", () => {
  test("parsePairUrl accepts strict loopback /pair (non-secret and secret fragments) and rejects invalid URLs", () => {
    expect(parsePairUrl("http://127.0.0.1:19988/pair")).toEqual({
      host: "127.0.0.1",
      port: 19988,
      address: "127.0.0.1:19988",
      hasCodeFragment: false,
    })
    expect(parsePairUrl("http://[::1]:19990/pair#code=0123abcd")).toEqual({
      host: "::1",
      port: 19990,
      address: "[::1]:19990",
      hasCodeFragment: true,
    })
    expect(parsePairUrl("http://127.0.0.1:19988/pair?code=SHORT")).toEqual({
      host: "127.0.0.1",
      port: 19988,
      address: "127.0.0.1:19988",
      hasCodeFragment: true,
    })

    for (const bad of [
      "https://evil.test/pair",
      "http://evil.test:19988/pair#code=ABCD-EFGH",
      "http://localhost:19988/pair",
      "http://127.0.0.2:19988/pair",
      "https://127.0.0.1:19988/pair",
      "http://user@127.0.0.1:19988/pair",
      "http://127.0.0.1:19988/pair/",
      "http://127.0.0.1:19988/other#code=ABCD-EFGH",
      "http://127.0.0.1/pair",
      "http://127.0.0.1:19988/pair?unrelated=1",
    ]) {
      expect(parsePairUrl(bad), `should reject ${bad}`).toBeNull()
    }
  })

  test("hasPersistedCredentials blocks replacement whenever tokens or pending codes exist (including startup/offline/refused/disconnected)", async () => {
    const mkStorage = (data: Record<string, unknown>) => ({
      async get(keys: string | string[]) {
        const list = Array.isArray(keys) ? keys : [keys]
        return Object.fromEntries(list.filter((k) => k in data).map((k) => [k, data[k]]))
      },
    })

    // Startup/offline/refused/disconnected with persisted token MUST return true!
    for (const status of ["offline", "refused", "disconnected", "unpaired"]) {
      expect(
        await hasPersistedCredentials(
          mkStorage({ [FIREFOX_STORAGE_KEYS.tokens]: { "127.0.0.1:19988": "tok-abc" } }),
          FIREFOX_STORAGE_KEYS,
          { status, pairing: "none" },
        ),
      ).toBe(true)
    }
    // Pending code in storage returns true even when tokens empty
    expect(
      await hasPersistedCredentials(
        mkStorage({ [FIREFOX_STORAGE_KEYS.pairing]: "ABCD1234" }),
        FIREFOX_STORAGE_KEYS,
        { status: "offline", pairing: "none" },
      ),
    ).toBe(true)
    // Storage read failure fails closed (true)
    expect(
      await hasPersistedCredentials(
        { async get() { throw new Error("storage locked") } },
        FIREFOX_STORAGE_KEYS,
        { status: "unpaired", pairing: "none" },
      ),
    ).toBe(true)
    // Truly unpaired with empty storage returns false
    expect(
      await hasPersistedCredentials(mkStorage({ [FIREFOX_STORAGE_KEYS.tokens]: {} }), FIREFOX_STORAGE_KEYS, {
        status: "unpaired",
        pairing: "none",
      }),
    ).toBe(false)
  })

  test("interceptor never auto-connects, blocks existing-credential replacement, scrubs #code= unconditionally, and handles redirect failures", async () => {
    let persisted = false
    let failRedirect = false
    const redirects: Array<{ tabId: number; url: string }> = []
    const closedTabs: number[] = []
    const launches: Array<{ address: string; scrubbedSecret: boolean }> = []
    let clock = 1000

    const interceptor = createAutoPairInterceptor({
      hasPersistedCredentials: async () => persisted,
      redirectTab: async (tabId, url) => {
        if (failRedirect) throw new Error("tab update failed")
        redirects.push({ tabId, url })
      },
      closeTabOnScrubFailure: async (tabId) => {
        closedTabs.push(tabId)
      },
      getOptionsUrl: (mode) => `moz-extension://ext-uuid/options.html?pair=${mode}`,
      onPendingLaunch: (launch) => launches.push(launch),
      now: () => clock,
    })

    // 1. Redirected non-secret /pair (e.g. website redirect) is ignored; subframes and evil origins are ignored.
    expect(await interceptor.handleNavigation(1, "http://127.0.0.1:19988/pair", 0, { isRedirect: true })).toEqual({
      action: "ignored",
      scrubbed: false,
    })
    expect(await interceptor.handleNavigation(1, "https://evil.test/pair#code=ABCD-EFGH", 0)).toEqual({
      action: "ignored",
      scrubbed: false,
    })
    expect(await interceptor.handleNavigation(1, "http://127.0.0.1:19988/pair#code=ABCD-EFGH", 2)).toEqual({
      action: "ignored",
      scrubbed: false,
    })

    // 2. Unpaired non-secret /pair opens explicit confirmation UI without connecting.
    expect(await interceptor.handleNavigation(7, "http://127.0.0.1:19990/pair", 0)).toEqual({
      action: "prompted",
      scrubbed: true,
    })
    expect(redirects).toEqual([{ tabId: 7, url: "moz-extension://ext-uuid/options.html?pair=prompt" }])
    expect(launches).toEqual([{ address: "127.0.0.1:19990", scrubbedSecret: false }])

    // 3. When persisted credentials exist (same OR different port), non-secret /pair is rejected and #code= is STILL scrubbed!
    persisted = true
    clock += 6000
    expect(await interceptor.handleNavigation(8, "http://127.0.0.1:19990/pair", 0)).toEqual({
      action: "rejected_existing_credentials",
      scrubbed: false,
    })
    expect(await interceptor.handleNavigation(9, "http://127.0.0.1:44444/pair#code=EVIL-1234", 0)).toEqual({
      action: "scrubbed_rejected",
      scrubbed: true,
    })
    expect(redirects[1]).toEqual({ tabId: 9, url: "moz-extension://ext-uuid/options.html?pair=blocked" })
    expect(redirects[1]!.url).not.toContain("EVIL")
    expect(launches).toHaveLength(1)

    // 4. Redirect failure on secret fragment closes tab as fallback; non-secret failure clears dedup and stages nothing.
    failRedirect = true
    clock += 6000
    expect(await interceptor.handleNavigation(10, "http://127.0.0.1:19988/pair#code=LEAK-9999", 0)).toEqual({
      action: "closed_on_failure",
      scrubbed: true,
    })
    expect(closedTabs).toEqual([10])

    persisted = false
    clock += 6000
    expect(await interceptor.handleNavigation(11, "http://127.0.0.1:19988/pair", 0)).toEqual({
      action: "redirect_failed",
      scrubbed: false,
    })
    expect(launches).toHaveLength(1)
    // Because dedup was cleared on failure, a retry immediately succeeds once redirect works.
    failRedirect = false
    expect(await interceptor.handleNavigation(11, "http://127.0.0.1:19988/pair", 0)).toEqual({
      action: "prompted",
      scrubbed: true,
    })
    expect(launches).toHaveLength(2)
  })

  test("setTabAuthorization applies explicit displayed intent idempotently so Stop sharing never re-grants a released tab", async () => {
    const net = createNetworkManager()
    const emitted: Array<{ event: string; params: Record<string, unknown> }> = []
    const tabs = new Map<number, { id: number; windowId: number; url: string }>([
      [42, { id: 42, windowId: 1, url: "https://example.com" }],
      [99, { id: 99, windowId: 1, url: "about:debugging" }],
    ])
    const deps = {
      net,
      isConnected: () => true,
      emit: (event: string, params: Record<string, unknown>) => emitted.push({ event, params }),
      getTab: async (id: number) => {
        const t = tabs.get(id)
        if (!t) throw new Error("No tab with id")
        return t
      },
    }

    // 1. Granting tab 42 succeeds once and is idempotent on repeat.
    expect(await setTabAuthorization(deps, { tabId: 42, authorized: true })).toEqual({ ok: true, tabId: 42, authorized: true })
    expect(net.isAuthorized(42)).toBe(true)
    expect(emitted).toHaveLength(1)
    expect(await setTabAuthorization(deps, { tabId: 42, authorized: true })).toEqual({ ok: true, tabId: 42, authorized: true })
    expect(emitted).toHaveLength(1)

    // 2. Agent releases tab 42 BEFORE user clicks "Stop sharing" (authorized: false) -> MUST stay revoked, NEVER re-grant!
    net.revokeTab(42, false)
    expect(net.isAuthorized(42)).toBe(false)
    expect(await setTabAuthorization(deps, { tabId: 42, authorized: false })).toEqual({ ok: true, tabId: 42, authorized: false })
    expect(net.isAuthorized(42)).toBe(false)
    expect(emitted).toHaveLength(1)

    // 3. Restricted page and closed/invalid tab IDs are refused on grant.
    expect(await setTabAuthorization(deps, { tabId: 99, authorized: true })).toMatchObject({ ok: false })
    expect(net.isAuthorized(99)).toBe(false)
    expect(await setTabAuthorization(deps, { tabId: 777, authorized: true })).toMatchObject({ ok: false })
    expect(await setTabAuthorization(deps, { tabId: "bad", authorized: true })).toMatchObject({ ok: false })
  })
})