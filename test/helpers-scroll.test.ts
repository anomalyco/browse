import { describe, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"

type Rect = { left: number; top: number; right: number; bottom: number; width: number; height: number }

function makeRect(left: number, top: number, width: number, height: number): Rect {
  return { left, top, right: left + width, bottom: top + height, width, height }
}

type FakeEl = {
  rect: Rect
  clientLeft: number
  clientTop: number
  clientWidth: number
  clientHeight: number
  parentElement: FakeEl | null
  style: { position: string; overflow: string; overflowX: string; overflowY: string }
  scrolled: number
  getBoundingClientRect: () => Rect
  getClientRects: () => Rect[]
  getRootNode: () => { nodeType: number }
  scrollIntoView: () => void
}

function makeElement(
  rect: Rect,
  opts: {
    parent?: FakeEl | null
    position?: string
    overflow?: string
    overflowX?: string
    overflowY?: string
  } = {},
): FakeEl {
  const el: FakeEl = {
    rect,
    clientLeft: 0,
    clientTop: 0,
    clientWidth: rect.width,
    clientHeight: rect.height,
    parentElement: opts.parent ?? null,
    style: {
      position: opts.position ?? "static",
      overflow: opts.overflow ?? "visible",
      overflowX: opts.overflowX ?? opts.overflow ?? "visible",
      overflowY: opts.overflowY ?? opts.overflow ?? "visible",
    },
    scrolled: 0,
    getBoundingClientRect: () => el.rect,
    getClientRects: () => [el.rect],
    getRootNode: () => ({ nodeType: 9 }),
    scrollIntoView: () => {
      el.scrolled++
    },
  }
  return el
}

function loadHelpers(
  visibilityState: "visible" | "hidden",
  viewport = { width: 1280, height: 800 },
  opts: { scripts?: unknown[]; captureResult?: Record<string, unknown>; noCancel?: boolean } = {},
) {
  const captureLiteral = JSON.stringify(opts.captureResult ?? {})
  const src = fs
    .readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/helpers.js"), "utf8")
    .replace("__NAMING__", "() => ({})")
    .replace("__CAPTURE__", `() => (${captureLiteral})`)

  const body = makeElement(makeRect(0, 0, viewport.width, 3000))
  const documentElement = makeElement(makeRect(0, 0, viewport.width, viewport.height))
  const fakeWindow: Record<string, unknown> = {
    innerWidth: viewport.width,
    innerHeight: viewport.height,
    scrollX: 0,
    scrollY: 0,
  }
  fakeWindow.top = fakeWindow

  const fakeDocument = {
    visibilityState,
    body,
    documentElement,
    scripts: opts.scripts ?? [],
  }

  let ioCalled = 0
  class FakeIntersectionObserver {
    private readonly cb: (entries: Array<{ intersectionRatio: number }>) => void
    constructor(cb: (entries: Array<{ intersectionRatio: number }>) => void) {
      this.cb = cb
    }
    observe(el: FakeEl) {
      ioCalled++
      const r = el.getBoundingClientRect()
      const inView = r.top >= 0 && r.left >= 0 && r.bottom <= viewport.height && r.right <= viewport.width
      queueMicrotask(() => this.cb([{ intersectionRatio: inView ? 1 : 0 }]))
    }
    disconnect() {}
  }

  const getComputedStyle = (el: FakeEl) => el.style
  let rafCalled = 0
  let rafCancelled = 0
  let mutCb: (() => void) | null = null
  let pendingRecords = 0
  class FakeMutationObserver {
    constructor(cb: () => void) {
      mutCb = cb
    }
    observe() {}
    disconnect() {
      mutCb = null
    }
    takeRecords() {
      const n = pendingRecords
      pendingRecords = 0
      return new Array(n).fill({})
    }
  }
  class FakeInput {
    type: string
    autocomplete: string
    constructor(type: string, autocomplete = "") {
      this.type = type
      this.autocomplete = autocomplete
    }
  }
  class FakeTextArea {}
  class FakeSelect {
    multiple: boolean
    constructor(multiple = false) {
      this.multiple = multiple
    }
  }
  class FakeHTMLElement {
    isContentEditable: boolean
    constructor(isContentEditable = false) {
      this.isContentEditable = isContentEditable
    }
  }
  class FakeLabel {
    control: unknown
    constructor(control: unknown) {
      this.control = control
    }
  }
  const factory = new Function(
    "window",
    "document",
    "innerWidth",
    "innerHeight",
    "scrollX",
    "scrollY",
    "getComputedStyle",
    "IntersectionObserver",
    "MutationObserver",
    "HTMLInputElement",
    "HTMLTextAreaElement",
    "HTMLSelectElement",
    "HTMLElement",
    "HTMLLabelElement",
    "requestAnimationFrame",
    "globalThis",
    `return (${src})`,
  )
  const helpers = factory(
    fakeWindow,
    fakeDocument,
    viewport.width,
    viewport.height,
    0,
    0,
    getComputedStyle,
    FakeIntersectionObserver,
    FakeMutationObserver,
    FakeInput,
    FakeTextArea,
    FakeSelect,
    FakeHTMLElement,
    FakeLabel,
    (cb: () => void) => {
      rafCalled++
      return setTimeout(cb, 16)
    },
    opts.noCancel ? {} : {
      cancelAnimationFrame(frame: ReturnType<typeof setTimeout>) {
        rafCancelled++
        clearTimeout(frame)
      },
    },
  ) as {
    inj: Record<string, unknown>
    nextFrame: (timeout: number) => Promise<boolean | "hidden">
    scrollIntoView: (el: FakeEl) => Promise<false | "called" | "moved">
    clickPoint: (el: FakeEl, position?: { x: number; y: number }) => { x: number; y: number; width?: number; height?: number; inViewport: boolean } | null
    checkStates: (el: FakeEl & { isConnected: boolean }, states: string[]) => Promise<string>
    capture: (settings: Record<string, unknown>) => { epoch: number; needsSettle?: boolean }
    domQuiet: (quietMs: number, maxMs: number) => Promise<{ epoch: number; hidden?: boolean; scripts?: boolean }>
    kind: (el: unknown) => string
    isFocused: (el: unknown, requireDocumentFocus?: boolean) => boolean
    isTextEntry: (el: unknown) => boolean
    pageScrollPoint: (preferred?: { x: number; y: number } | null, anchor?: [number, number]) => { x: number; y: number } | null
  }
  helpers.inj = {
    elementState: () => ({ matches: true }),
    retarget: (el: unknown) => el,
  }
  return {
    helpers,
    fakeDocument,
    body,
    FakeInput,
    FakeTextArea,
    FakeSelect,
    FakeHTMLElement,
    FakeLabel,
    getIoCalled: () => ioCalled,
    getRafCalled: () => rafCalled,
    getRafCancelled: () => rafCancelled,
    triggerMutation: () => {
      pendingRecords++
      mutCb?.()
    },
  }
}

describe("helpers.js nextFrame", () => {
  test("a frame beats the fallback timer", async () => {
    const { helpers, getRafCancelled } = loadHelpers("visible")
    expect(await helpers.nextFrame(500)).toBe(true)
    expect(getRafCancelled()).toBe(0)
  })

  test("the timer cancels a pending frame and distinguishes a hidden tab", async () => {
    for (const state of ["visible", "hidden"] as const) {
      const { helpers, getRafCancelled } = loadHelpers(state)
      expect(await helpers.nextFrame(0)).toBe(state === "visible" ? false : "hidden")
      expect(getRafCancelled()).toBe(1)
    }
  })

  test("the timer still resolves without cancelAnimationFrame", async () => {
    const { helpers } = loadHelpers("visible", undefined, { noCancel: true })
    expect(await helpers.nextFrame(0)).toBe(false)
  })
})

describe("helpers.js scrollIntoView and clickPoint (Wave 2 P0)", () => {
  test("hidden background tab skips instant center-scroll when element is already visible in viewport", async () => {
    const { helpers, body, getIoCalled } = loadHelpers("hidden")
    const inView = makeElement(makeRect(100, 200, 180, 40), { parent: body })
    expect(await helpers.scrollIntoView(inView)).toBe(false)
    expect(inView.scrolled).toBe(0)
    expect(getIoCalled()).toBe(0)

    const offscreen = makeElement(makeRect(100, 1200, 180, 40), { parent: body })
    expect(await helpers.scrollIntoView(offscreen)).toBe("called")
    expect(offscreen.scrolled).toBe(1)

    const shifting = makeElement(makeRect(100, 1200, 180, 40), { parent: body })
    shifting.scrollIntoView = () => {
      shifting.scrolled++
      shifting.rect = makeRect(100, 380, 180, 40)
    }
    expect(await helpers.scrollIntoView(shifting)).toBe("moved")
    expect(shifting.scrolled).toBe(1)
  })

  test("hidden background tab still scrolls an element clipped inside an overflow scroll container", async () => {
    const { helpers, body } = loadHelpers("hidden")
    const scroller = makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowY: "auto" })
    const clippedBelow = makeElement(makeRect(60, 340, 120, 30), { parent: scroller })
    await helpers.scrollIntoView(clippedBelow)
    expect(clippedBelow.scrolled).toBe(1)

    const visibleInside = makeElement(makeRect(60, 140, 120, 30), { parent: scroller })
    await helpers.scrollIntoView(visibleInside)
    expect(visibleInside.scrolled).toBe(0)
  })

  test("clickPoint returns visible box width and height alongside center coordinates", () => {
    const { helpers, body } = loadHelpers("visible")
    const btn = makeElement(makeRect(100, 200, 200, 40), { parent: body })
    const pt = helpers.clickPoint(btn)
    expect(pt).not.toBeNull()
    expect(pt!.x).toBe(200)
    expect(pt!.y).toBe(220)
    expect(pt!.width).toBe(200)
    expect(pt!.height).toBe(40)
    expect(pt!.inViewport).toBe(true)

    const off = makeElement(makeRect(100, 1400, 160, 32), { parent: body })
    const offPt = helpers.clickPoint(off)
    expect(offPt!.width).toBe(160)
    expect(offPt!.height).toBe(32)
    expect(offPt!.inViewport).toBe(false)
  })

  test("clickPoint aims inside the scroll box around an element taller than it", () => {
    const { helpers, body } = loadHelpers("visible")
    const scroller = makeElement(makeRect(10, 100, 600, 200), { parent: body, overflow: "auto" })
    const editor = makeElement(makeRect(10, 100, 600, 2000), { parent: scroller })
    const pt = helpers.clickPoint(editor)
    expect(pt).toMatchObject({ x: 310, y: 200, width: 600, height: 200, inViewport: true })

    // A box clipped away by its overflow parent but drawn in the viewport keeps the viewport-only point.
    const escaped = makeElement(makeRect(10, 400, 100, 40), { parent: scroller })
    expect(helpers.clickPoint(escaped)).toMatchObject({ x: 60, y: 420, width: 100, height: 40 })
  })

  test("hidden background tab checkStates(stable) yields one unthrottled task without rAF or 120 ms timer stall", async () => {
    const { helpers, body, getRafCalled } = loadHelpers("hidden")
    const el = Object.assign(makeElement(makeRect(100, 200, 120, 40), { parent: body }), { isConnected: true })
    const start = performance.now()
    const status = await helpers.checkStates(el, ["visible", "enabled", "stable"])
    const elapsed = performance.now() - start
    expect(status).toBe("ok")
    expect(getRafCalled()).toBe(0)
    expect(elapsed).toBeLessThan(80)
  })

  test("hidden background tab domQuiet arms the tail observer and returns immediately for Rust sleep", async () => {
    const { helpers, triggerMutation } = loadHelpers("hidden")
    const start = performance.now()
    const first = await helpers.domQuiet(120, 1000)
    expect(performance.now() - start).toBeLessThan(80)
    expect(first.hidden).toBe(true)
    expect(first.scripts).toBe(false)
    expect(first.epoch).toBe(0)

    triggerMutation()
    const second = await helpers.domQuiet(120, 0)
    expect(second.hidden).toBe(true)
    expect(second.scripts).toBe(false)
    expect(second.epoch).toBeGreaterThan(first.epoch)

    const withScript = loadHelpers("hidden", undefined, { scripts: [{}] })
    const scripted = await withScript.helpers.domQuiet(120, 1000)
    expect(scripted.hidden).toBe(true)
    expect(scripted.scripts).toBe(true)
  })

  test("needsSettle capture keeps the tail observer armed so mutations before domQuiet advance epoch", async () => {
    const { helpers, triggerMutation } = loadHelpers("hidden", undefined, {
      scripts: [{}],
      captureResult: { entries: [], needsSettle: true },
    })
    const initial = helpers.capture({})
    expect(initial.needsSettle).toBe(true)
    // Content renders in the gap between capture() returning and wait_needs_settle calling domQuiet().
    triggerMutation()
    const reply = await helpers.domQuiet(120, 550)
    expect(reply.hidden).toBe(true)
    expect(reply.scripts).toBe(true)
    expect(reply.epoch).toBeGreaterThan(initial.epoch)
  })

  test("an iframe can retain its active editor while the document lacks focus", () => {
    const { helpers, fakeDocument } = loadHelpers("visible")
    const editor = {}
    let focused = false
    Object.assign(fakeDocument, { activeElement: editor, hasFocus: () => focused })
    expect(helpers.isFocused(editor)).toBe(true)
    expect(helpers.isFocused(editor, true)).toBe(false)
    focused = true
    expect(helpers.isFocused(editor, true)).toBe(true)
  })

  test("kind classifies typable text inputs, number, checkboxes/radios/files, and value-set/non-text inputs", () => {
    const { helpers, fakeDocument, FakeInput, FakeTextArea, FakeSelect, FakeHTMLElement, FakeLabel } = loadHelpers("visible")
    for (const type of ["", "text", "search", "email", "password", "tel", "TEL", "url"]) {
      expect(helpers.kind(new FakeInput(type))).toBe("text-input")
    }
    for (const type of ["checkbox", "radio", "file", "number"]) {
      expect(helpers.kind(new FakeInput(type))).toBe(type)
    }
    for (const type of ["date", "time", "datetime-local", "month", "week", "color", "range", "button", "submit", "reset", "image", "hidden"]) {
      expect(helpers.kind(new FakeInput(type))).toBe("other")
    }
    expect(helpers.kind(new FakeTextArea())).toBe("textarea")
    expect(helpers.kind(new FakeSelect(false))).toBe("select")
    expect(helpers.kind(new FakeSelect(true))).toBe("select-multiple")
    expect(helpers.kind(new FakeHTMLElement(true))).toBe("contenteditable")
    expect(helpers.kind(new FakeHTMLElement(false))).toBe("other")
    const tel = Object.assign(new FakeInput("tel"), { contains: () => false })
    const telLabel = new FakeLabel(tel)
    expect(helpers.kind(telLabel)).toBe("text-input")
    expect(helpers.kind(new FakeLabel(new FakeInput("date")))).toBe("other")
    Object.assign(fakeDocument, { activeElement: tel })
    expect(helpers.isFocused(telLabel)).toBe(true)
    Object.assign(fakeDocument, { activeElement: {} })
    expect(helpers.isFocused(telLabel)).toBe(false)
  })

  test("isTextEntry is true for fields a person clicks into, false for controls a click would activate", () => {
    const { helpers, FakeInput, FakeTextArea } = loadHelpers("visible")
    for (const type of ["", "text", "search", "email", "password", "number", "tel", "url", "date"]) {
      expect(helpers.isTextEntry(new FakeInput(type))).toBe(true)
    }
    expect(helpers.isTextEntry(new FakeTextArea())).toBe(true)
    expect(helpers.isTextEntry({ isContentEditable: true })).toBe(true)
    for (const type of ["button", "submit", "reset", "image", "checkbox", "radio", "file", "color", "range"]) {
      expect(helpers.isTextEntry(new FakeInput(type))).toBe(false)
    }
    expect(helpers.isTextEntry({ tagName: "BUTTON", isContentEditable: false })).toBe(false)
    expect(helpers.isTextEntry({ tagName: "A" })).toBe(false)
  })

  test("pageScrollPoint defaults to center, reuses a valid preferred pointer, and honors anchor", () => {
    const { helpers, fakeDocument, body } = loadHelpers("visible", { width: 1000, height: 800 })
    const rootChild = Object.assign(makeElement(makeRect(0, 0, 1000, 800), { parent: body }), { localName: "div", scrollHeight: 800, scrollWidth: 1000 })
    const iframe = Object.assign(makeElement(makeRect(100, 100, 100, 100), { parent: body }), { localName: "iframe" })
    const scroller = Object.assign(makeElement(makeRect(300, 300, 100, 100), { parent: body, overflowY: "auto" }), { localName: "div", scrollHeight: 500, scrollWidth: 100 })
    Object.assign(fakeDocument, {
      elementFromPoint: (x: number, y: number) => {
        if (x >= 100 && x < 200 && y >= 100 && y < 200) return iframe
        if (x >= 300 && x < 400 && y >= 300 && y < 400) return scroller
        return rootChild
      },
    })

    // Deterministic center when called without arguments.
    expect(helpers.pageScrollPoint()).toEqual({ x: 500, y: 400 })
    // Reuses preferred pointer when comfortably inside the viewport and over the root scroller.
    expect(helpers.pageScrollPoint({ x: 720.4, y: 260.2 }, [0.42, 0.58])).toEqual({ x: 720, y: 260 })
    // Skips preferred pointer near edge, over an iframe, or over a nested scroller; uses anchor instead.
    expect(helpers.pageScrollPoint({ x: 10, y: 260 }, [0.42, 0.58])).toEqual({ x: 420, y: 464 })
    expect(helpers.pageScrollPoint({ x: 150, y: 150 }, [0.42, 0.58])).toEqual({ x: 420, y: 464 })
    expect(helpers.pageScrollPoint({ x: 350, y: 350 }, [0.42, 0.58])).toEqual({ x: 420, y: 464 })
    // Falls back to [0.5, 0.5] when anchor itself lands on a nested scroller.
    expect(helpers.pageScrollPoint(null, [0.35, 0.45])).toEqual({ x: 500, y: 400 })
    // Returns null when preferred, anchor, center, and every fallback grid candidate are rejected.
    Object.assign(fakeDocument, { elementFromPoint: () => scroller })
    expect(helpers.pageScrollPoint({ x: 200, y: 150 }, [0.42, 0.58])).toBeNull()
  })

  test("pageScrollPoint skips scrollers, slotted children, and iframes inside open shadow roots", () => {
    const { helpers, fakeDocument, body } = loadHelpers("visible", { width: 1000, height: 800 })
    const rootChild = Object.assign(makeElement(makeRect(0, 0, 1000, 800), { parent: body }), { localName: "div", scrollHeight: 800, scrollWidth: 1000 })

    // Off-center non-scrolling host containing an overflow: auto scroller, a slot, and an iframe in its open shadow root.
    const host = Object.assign(makeElement(makeRect(100, 100, 200, 200), { parent: body }), { localName: "x-panel", scrollHeight: 200, scrollWidth: 200 })
    const shadowRoot = {
      nodeType: 11,
      host,
      elementFromPoint: (x: number, y: number): unknown => {
        if (x < 200 && y < 200) return shadowLeaf
        if (x >= 200 && y < 200) return shadowIframe
        return shadowPlain
      },
    }
    const shadowScroller = Object.assign(makeElement(makeRect(100, 100, 100, 100), { overflowY: "auto" }), { localName: "div", parentNode: shadowRoot, scrollHeight: 500, scrollWidth: 100 })
    const shadowLeaf = Object.assign(makeElement(makeRect(100, 100, 100, 100), { parent: shadowScroller }), { localName: "span", scrollHeight: 100, scrollWidth: 100 })
    const slot = Object.assign(makeElement(makeRect(100, 100, 100, 100), { parent: shadowScroller }), { localName: "slot", scrollHeight: 100, scrollWidth: 100 })
    const slotted = Object.assign(makeElement(makeRect(100, 200, 100, 100), { parent: host }), { localName: "p", assignedSlot: slot, scrollHeight: 100, scrollWidth: 100 })
    const shadowIframe = Object.assign(makeElement(makeRect(200, 100, 100, 100)), { localName: "iframe", parentNode: shadowRoot })
    const shadowPlain = Object.assign(makeElement(makeRect(200, 200, 100, 100)), { localName: "div", parentNode: shadowRoot, scrollHeight: 100, scrollWidth: 100 })
    Object.assign(host, { shadowRoot })

    // Non-scrolling shadow child whose host lives inside a light-DOM scroller (exercises shadowRoot.host traversal).
    const outerScroller = Object.assign(makeElement(makeRect(700, 100, 100, 100), { parent: body, overflowY: "auto" }), { localName: "div", scrollHeight: 400, scrollWidth: 100 })
    const nestedHost = Object.assign(makeElement(makeRect(700, 100, 100, 100), { parent: outerScroller }), { localName: "x-badge", scrollHeight: 100, scrollWidth: 100 })
    const nestedRoot = { nodeType: 11, host: nestedHost, elementFromPoint: () => nestedLeaf }
    const nestedLeaf = Object.assign(makeElement(makeRect(700, 100, 100, 100)), { localName: "span", parentNode: nestedRoot, scrollHeight: 100, scrollWidth: 100 })
    Object.assign(nestedHost, { shadowRoot: nestedRoot })

    Object.assign(fakeDocument, {
      elementFromPoint: (x: number, y: number) => {
        if (x >= 100 && x < 200 && y >= 200 && y < 300) return slotted
        if (x >= 100 && x < 300 && y >= 100 && y < 300) return host
        if (x >= 700 && x < 800 && y >= 100 && y < 200) return nestedHost
        return rootChild
      },
    })

    expect(helpers.pageScrollPoint({ x: 150, y: 150 })).toEqual({ x: 500, y: 400 })
    expect(helpers.pageScrollPoint({ x: 150, y: 250 })).toEqual({ x: 500, y: 400 })
    expect(helpers.pageScrollPoint({ x: 250, y: 150 })).toEqual({ x: 500, y: 400 })
    expect(helpers.pageScrollPoint({ x: 750, y: 150 })).toEqual({ x: 500, y: 400 })
    // Non-scrolling content inside an open shadow root outside any scroller remains usable.
    expect(helpers.pageScrollPoint({ x: 250, y: 250 })).toEqual({ x: 250, y: 250 })
  })
})
