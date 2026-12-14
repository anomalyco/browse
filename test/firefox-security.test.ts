import { describe, expect, test } from "bun:test"
import { createBackgroundController } from "../firefox-ext/src/background"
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
      runtime: { id: "browse@opencode.ai", getURL: (p: string) => `moz-extension://id/${p}`, getManifest: () => ({ version: "0.4.0" }) },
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
    g.browser = { runtime: { id: "browse@opencode.ai" } }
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