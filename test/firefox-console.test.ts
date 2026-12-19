import { afterEach, describe, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"
import { createBackgroundController } from "../firefox-ext/src/background"
import { createConsoleCapture, setConsoleHooks } from "../firefox-ext/src/console"
import { createNetworkManager } from "../firefox-ext/src/network"
import { FIREFOX_SOURCE_FILES } from "../scripts/check-artifacts"
import { callerLocation, createConsoleHook, describeArg, formatArgs } from "../firefox-ext/src/content/console"

type Listener = (event: unknown) => void

/** A content-script `window` whose `wrappedJSObject` is the page window with its own console. */
function fakeWindow() {
  const pageCalls: unknown[][] = []
  const pageConsole: Record<string, unknown> = {}
  for (const method of ["log", "info", "warn", "error", "debug"]) {
    pageConsole[method] = (...args: unknown[]) => {
      pageCalls.push([method, ...args])
    }
  }
  const originals = { ...pageConsole }
  const listeners = new Map<string, Set<Listener>>()
  const win = {
    wrappedJSObject: { console: pageConsole },
    addEventListener: (type: string, fn: Listener) => {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(fn)
    },
    removeEventListener: (type: string, fn: Listener) => listeners.get(type)?.delete(fn),
  }
  const fire = (type: string, event: unknown) => listeners.get(type)?.forEach((fn) => fn(event))
  return { win: win as unknown as Window, pageConsole, originals, pageCalls, listeners, fire }
}

const g = globalThis as { exportFunction?: unknown; browser?: unknown }

afterEach(() => {
  delete g.exportFunction
  delete g.browser
})

describe("Firefox console capture content hook", () => {
  test("describes page values as text without serializing objects", () => {
    expect(describeArg("hi")).toBe("hi")
    expect(describeArg(3)).toBe("3")
    expect(describeArg(null)).toBe("null")
    expect(describeArg(undefined)).toBe("undefined")
    expect(describeArg([1, 2, 3])).toBe("Array(3)")
    expect(describeArg(new TypeError("bad"))).toBe("TypeError: bad")
    expect(describeArg({ secret: "token", toString: () => "leak" })).toBe("Object")
    // A plain object shaped like an error is still never read.
    expect(describeArg({ name: "token", message: "secret" })).toBe("Object")
    expect(
      describeArg({
        get message() {
          throw new Error("getter ran")
        },
        name: "x",
      }),
    ).toBe("Object")
    expect(describeArg(() => 1)).toBe("function")
  })

  test("finds the page frame below the extension's own frames", () => {
    const stack = [
      "wrapper@moz-extension://abc/content-bundle.js:10:5",
      "run@https://example.com/app.js:42:7",
      "@https://example.com/:3:1",
    ].join("\n")
    expect(callerLocation(stack)).toEqual({ url: "https://example.com/app.js", line: 42 })
    expect(callerLocation(undefined)).toEqual({})
    expect(callerLocation("@https://example.com/a:b@c.js:12:3")).toEqual({ url: "https://example.com/a:b@c.js", line: 12 })
    expect(callerLocation("no location here\nfn@data:text/javascript,1")).toEqual({})
  })

  test("long or odd stack frames and huge argument lists cost linear time", () => {
    const evil = "f@" + "@".repeat(200_000) + "x"
    const started = performance.now()
    expect(callerLocation(`${evil}\n${evil}`)).toEqual({})
    const many = Array.from({ length: 200_000 }, () => "x".repeat(100))
    const text = formatArgs(many)
    expect(text.length).toBe(8_000)
    expect(performance.now() - started).toBeLessThan(500)
  })

  test("stays off without exportFunction", () => {
    const page = fakeWindow()
    const hook = createConsoleHook(() => {}, page.win)
    expect(hook.install()).toBe(false)
    expect(page.pageConsole.log).toBe(page.originals.log)
  })

  test("wraps console methods and errors while installed, and restores them after", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    const sent: Array<{ kind: string; text: string; url?: string; line?: number }> = []
    const hook = createConsoleHook((entry) => sent.push(entry), page.win)

    expect(hook.install()).toBe(true)
    ;(page.pageConsole.log as (...a: unknown[]) => void)("hello", 2, { a: 1 })
    ;(page.pageConsole.warn as (...a: unknown[]) => void)("careful")
    page.fire("error", { message: "Uncaught Error: boom", filename: "https://example.com/a.js", lineno: 7, error: new Error("boom") })
    page.fire("unhandledrejection", { reason: new RangeError("nope") })

    expect(page.pageCalls).toEqual([
      ["log", "hello", 2, { a: 1 }],
      ["warn", "careful"],
    ])
    expect(sent.map(({ kind, text }) => ({ kind, text }))).toEqual([
      { kind: "log", text: "hello 2 Object" },
      { kind: "warning", text: "careful" },
      { kind: "pageerror", text: "Error: boom" },
      { kind: "pageerror", text: "RangeError: nope" },
    ])
    expect(sent[2]).toMatchObject({ url: "https://example.com/a.js", line: 7 })

    hook.uninstall()
    expect(page.pageConsole.log).toBe(page.originals.log)
    expect(page.pageConsole.warn).toBe(page.originals.warn)
    expect(page.listeners.get("error")?.size ?? 0).toBe(0)
    ;(page.pageConsole.log as (...a: unknown[]) => void)("after")
    expect(sent.length).toBe(4)
  })

  test("a frozen console method doesn't stop the other methods or error capture", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    Object.defineProperty(page.pageConsole, "log", { value: page.originals.log, writable: false })
    const sent: Array<{ kind: string; text: string }> = []
    const hook = createConsoleHook((entry) => sent.push(entry), page.win)
    expect(hook.install()).toBe(true)
    expect(page.pageConsole.log).toBe(page.originals.log)
    ;(page.pageConsole.warn as (...a: unknown[]) => void)("hooked")
    page.fire("error", { message: "Uncaught boom", error: "boom" })
    expect(sent.map((e) => e.text)).toEqual(["hooked", "Uncaught boom"])
    hook.uninstall()
    expect(page.pageConsole.warn).toBe(page.originals.warn)
  })

  test("error events whose error or reason can't be read still report", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    const sent: Array<{ kind: string; text: string }> = []
    const hook = createConsoleHook((entry) => sent.push(entry), page.win)
    hook.install()
    page.fire("error", {
      message: "Uncaught exception",
      get error() {
        throw new Error("Permission denied")
      },
    })
    page.fire("unhandledrejection", {
      get reason() {
        throw new Error("Permission denied")
      },
    })
    expect(sent).toEqual([
      { kind: "pageerror", text: "Uncaught exception" },
      { kind: "pageerror", text: "undefined" },
    ])
  })

  test("past the per-second cap, arguments aren't even looked at", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    const sent: unknown[] = []
    const hook = createConsoleHook((entry) => sent.push(entry), page.win)
    hook.install()
    let reads = 0
    const err = new Error("x")
    Object.defineProperty(err, "message", {
      get() {
        reads++
        return "x"
      },
    })
    const log = page.pageConsole.log as (...a: unknown[]) => void
    for (let i = 0; i < 200; i++) log(err)
    const readsAtCap = reads
    for (let i = 0; i < 50; i++) log(err)
    expect(sent.length).toBe(200)
    expect(reads).toBe(readsAtCap)
    expect(page.pageCalls.length).toBe(250)
  })

  test("a page leaving for the back-forward cache is unhooked", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    const hook = createConsoleHook(() => {}, page.win)
    hook.install()
    page.fire("pagehide", { persisted: true })
    expect(hook.active()).toBe(false)
    expect(page.pageConsole.log).toBe(page.originals.log)
  })

  test("a wrapper the page kept after unhooking passes calls through silently", () => {
    g.exportFunction = (fn: unknown) => fn
    const page = fakeWindow()
    const sent: unknown[] = []
    const hook = createConsoleHook((entry) => sent.push(entry), page.win)
    hook.install()
    const wrapped = page.pageConsole.log as (...a: unknown[]) => void
    const pageOwn = (...args: unknown[]) => wrapped(...args)
    page.pageConsole.log = pageOwn
    hook.uninstall()
    expect(page.pageConsole.log).toBe(pageOwn)
    pageOwn("still logs")
    expect(page.pageCalls).toEqual([["log", "still logs"]])
    expect(sent).toEqual([])
  })
})

describe("Firefox console capture leases", () => {
  function setup(authorized = new Set([5])) {
    const hooks: Array<[number, boolean, number | undefined]> = []
    const emitted: Array<[string, Record<string, unknown>]> = []
    const capture = createConsoleCapture({
      isAuthorized: (tabId) => authorized.has(tabId),
      setHooks: async (tabId, enabled, frameId) => {
        hooks.push([tabId, enabled, frameId])
      },
      emit: () => (event, params) => emitted.push([event, params]),
      sleep: async () => {},
    })
    return { capture, hooks, emitted, authorized }
  }

  test("refuses while the Labs toggle is off and names the toggle", async () => {
    const { capture, hooks } = setup()
    await expect(capture.enable(5, "concap-1")).rejects.toMatchObject({ code: "refused" })
    try {
      await capture.enable(5, "concap-1")
    } catch (err) {
      expect((err as { message: string }).message).toContain("labs › console capture")
    }
    expect(hooks).toEqual([])
  })

  test("hooks on the first lease, forwards validated entries, and unhooks after the last lease", async () => {
    const { capture, hooks, emitted } = setup()
    capture.setLab(true)
    await capture.enable(5, "concap-1")
    await capture.enable(5, "concap-2")
    expect(hooks).toEqual([
      [5, true, undefined],
      [5, true, undefined],
    ])

    expect(capture.report(5, 2, { kind: "log", text: "hi", url: "https://example.com/a.js", line: 4, extra: { page: "object" } })).toBe(true)
    expect(capture.report(5, 0, { kind: "trace", text: "unknown kind" })).toBe(true)
    // A document reporting from a tab that isn't capturing is told so, and unhooks itself.
    expect(capture.report(6, 0, { kind: "log", text: "not capturing" })).toBe(false)
    expect(emitted).toEqual([
      ["console.entry", { tabId: 5, frameId: 2, kind: "log", text: "hi", url: "https://example.com/a.js", line: 4 }],
    ])

    capture.disable(5, "concap-1")
    expect(capture.isActive(5)).toBe(true)
    capture.disable(5, "concap-2")
    expect(capture.isActive(5)).toBe(false)
    expect(hooks.at(-1)).toEqual([5, false, undefined])
    capture.report(5, 0, { kind: "log", text: "after" })
    expect(emitted.length).toBe(1)
  })

  test("new documents in a capturing tab are hooked; revoked tabs and turning the toggle off stop it", async () => {
    const { capture, hooks, emitted, authorized } = setup()
    capture.setLab(true)
    await capture.enable(5, "concap-1")
    await capture.frameCommitted(5, 3)
    expect(hooks.at(-1)).toEqual([5, true, 3])

    authorized.delete(5)
    capture.report(5, 0, { kind: "log", text: "revoked" })
    expect(emitted).toEqual([])
    authorized.add(5)

    capture.setLab(false)
    expect(hooks.at(-1)).toEqual([5, false, undefined])
    // The relay hears that the capture ended.
    expect(emitted).toEqual([
      ["console.closed", { tabId: 5, reason: "labs › console capture was turned off in the Firefox add-on" }],
    ])
    expect(capture.isActive(5)).toBe(false)
    const before = hooks.length
    await capture.frameCommitted(5, 0)
    expect(hooks.length).toBe(before)
  })

  test("a frame hooked while its capture stops is unhooked again", async () => {
    const hooks: Array<[number, boolean, number | undefined]> = []
    let onHook: (() => void) | null = null
    const capture = createConsoleCapture({
      isAuthorized: () => true,
      setHooks: async (tabId, enabled, frameId) => {
        hooks.push([tabId, enabled, frameId])
        onHook?.()
      },
      emit: () => () => {},
      sleep: async () => {},
    })
    capture.setLab(true)
    await capture.enable(5, "concap-1")
    onHook = () => {
      onHook = null
      capture.disable(5, "concap-1")
    }
    await capture.frameCommitted(5, 4)
    expect(hooks.at(-1)).toEqual([5, false, 4])
  })
})

describe("Firefox console capture RPCs", () => {
  function setup() {
    const net = createNetworkManager()
    const hooks: Array<[number, boolean]> = []
    let duringHook: (() => void) | null = null
    const capture = createConsoleCapture({
      isAuthorized: (tabId) => net.isAuthorized(tabId),
      setHooks: async (tabId, enabled) => {
        hooks.push([tabId, enabled])
        duringHook?.()
      },
      emit: () => () => {},
    })
    capture.setLab(true)
    const { handleRpc } = createBackgroundController(net, () => {}, capture)
    net.grantTab(7, "created")
    net.addAttachLease(7, "attach-1")
    return { net, capture, hooks, handleRpc, setDuringHook: (fn: (() => void) | null) => (duringHook = fn) }
  }

  test("detaching the last lease of a tab unhooks its console", async () => {
    const { capture, hooks, handleRpc } = setup()
    await handleRpc("tabs.captureConsole", { tabId: 7, enabled: true, leaseId: "concap-1" })
    expect(capture.isActive(7)).toBe(true)
    await handleRpc("tabs.detach", { tabId: 7, leaseId: "attach-1" })
    expect(capture.isActive(7)).toBe(false)
    expect(hooks.at(-1)).toEqual([7, false])
  })

  test("turning the toggle off while a capture starts refuses it", async () => {
    const { capture, handleRpc, setDuringHook } = setup()
    setDuringHook(() => capture.setLab(false))
    await expect(handleRpc("tabs.captureConsole", { tabId: 7, enabled: true, leaseId: "concap-1" })).rejects.toMatchObject({
      code: "refused",
    })
    expect(capture.hasLease(7, "concap-1")).toBe(false)
  })
})

describe("Firefox console hooks reach every frame", () => {
  const MISSING = new Error("Could not establish connection. Receiving end does not exist.")

  function stubBrowser(listening: Set<number>, onInject?: () => void) {
    const sent: Array<[number | undefined, boolean]> = []
    const injected: Array<[number | undefined, string]> = []
    g.browser = {
      runtime: { id: "browse@anoma.ly" },
      tabs: {
        sendMessage: async (_tabId: number, msg: { payload: { enabled: boolean } }, opts?: { frameId?: number }) => {
          if (opts?.frameId !== undefined && !listening.has(opts.frameId)) throw MISSING
          sent.push([opts?.frameId, msg.payload.enabled])
          return { ok: true }
        },
        executeScript: async (_tabId: number, details: { file: string; frameId?: number }) => {
          injected.push([details.frameId, details.file])
          onInject?.()
          if (details.file === "content-bundle.js" && details.frameId !== undefined) listening.add(details.frameId)
          return []
        },
      },
      webNavigation: { getAllFrames: async () => [{ frameId: 0, parentFrameId: -1 }, { frameId: 3, parentFrameId: 0 }] },
    }
    return { sent, injected }
  }

  const SCRIPTS = ["helpers-bundle.js", "content-bundle.js"]

  test("a frame with no content script yet (a tab open before the add-on loaded) gets one, then hooks", async () => {
    const { sent, injected } = stubBrowser(new Set([0]))
    await setConsoleHooks(SCRIPTS, () => true, 7, true)
    expect(injected).toEqual([
      [3, "helpers-bundle.js"],
      [3, "content-bundle.js"],
    ])
    expect(sent.sort()).toEqual([
      [0, true],
      [3, true],
    ])
  })

  test("unhooking never injects", async () => {
    const { sent, injected } = stubBrowser(new Set([0]))
    await setConsoleHooks(SCRIPTS, () => true, 7, false)
    expect(injected).toEqual([])
    expect(sent).toEqual([[undefined, false]])
  })

  test("a capture that stops during injection stops injecting and leaves the frame unhooked", async () => {
    let active = true
    const { sent, injected } = stubBrowser(new Set(), () => {
      active = false
    })
    await setConsoleHooks(SCRIPTS, () => active, 7, true, 0)
    expect(injected).toEqual([[0, "helpers-bundle.js"]])
    expect(sent).toEqual([])
  })
})

describe("Firefox reviewer source archive", () => {
  test("lists every source file of the add-on", () => {
    const root = path.join(import.meta.dir, "..")
    const walk = (dir: string): string[] =>
      fs.readdirSync(path.join(root, dir), { withFileTypes: true }).flatMap((entry) => {
        const rel = `${dir}/${entry.name}`
        return entry.isDirectory() ? walk(rel) : [rel]
      })
    const sources = walk("firefox-ext").filter((file) => !file.endsWith("README.md"))
    const missing = sources.filter((file) => !FIREFOX_SOURCE_FILES.includes(file))
    expect(missing).toEqual([])
  })
})
