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
  style: {
    position: string
    overflow: string
    overflowX: string
    overflowY: string
    transform?: string
    scale?: string
    rotate?: string
    zoom?: string
    direction?: string
    writingMode?: string
  }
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
    transform?: string
    scale?: string
    rotate?: string
    zoom?: string
    direction?: string
    writingMode?: string
    clientWidth?: number
    clientHeight?: number
  } = {},
): FakeEl {
  const el: FakeEl = {
    rect,
    clientLeft: 0,
    clientTop: 0,
    clientWidth: opts.clientWidth ?? rect.width,
    clientHeight: opts.clientHeight ?? rect.height,
    parentElement: opts.parent ?? null,
    style: {
      position: opts.position ?? "static",
      overflow: opts.overflow ?? "visible",
      overflowX: opts.overflowX ?? opts.overflow ?? "visible",
      overflowY: opts.overflowY ?? opts.overflow ?? "visible",
      transform: opts.transform ?? "none",
      scale: opts.scale ?? "none",
      rotate: opts.rotate ?? "none",
      zoom: opts.zoom ?? "1",
      direction: opts.direction ?? "ltr",
      writingMode: opts.writingMode ?? "horizontal-tb",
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
  opts: {
    scripts?: unknown[]
    captureResult?: Record<string, unknown>
    noCancel?: boolean
    ioMode?: "auto" | "stall" | number
    isIframe?: boolean
  } = {},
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
  fakeWindow.top = opts.isIframe ? {} : fakeWindow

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
      if (opts.ioMode === "stall") return
      if (typeof opts.ioMode === "number") {
        const ratio = opts.ioMode
        queueMicrotask(() => this.cb([{ intersectionRatio: ratio }]))
        return
      }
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
    elementScrollPoint: (
      el: FakeEl,
      axis: "x" | "y",
      anchor?: [number, number],
      preferred?: { x: number; y: number } | null,
    ) => { x: number; y: number } | null
    scrollState: (el: FakeEl | null) => {
      x: number
      y: number
      width: number
      height: number
      clientWidth: number
      clientHeight: number
      hidden: boolean
      rtl: boolean
      vertical: boolean
    }
    scrollTo: (el: FakeEl | null, edge: "top" | "bottom" | "left" | "right") => void
    scrollChain: (
      el: FakeEl,
      includeTarget?: boolean,
      preferred?: { x: number; y: number } | null,
      anchor?: [number, number],
    ) => {
      x: number[]
      y: number[]
      visible?: boolean
      scroller?: {
        dx: number
        dy: number
        rect: { x: number; y: number; width: number; height: number }
        box: { x: number; y: number; width: number; height: number } | null
        point: { x: number; y: number } | null
        hidden: boolean
      } | null
    }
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

  test("visible tab falls back to synchronous visibility only when IntersectionObserver times out (null)", async () => {
    const { helpers, body, getIoCalled } = loadHelpers("visible", undefined, { ioMode: "stall" })
    const inView = makeElement(makeRect(100, 200, 180, 40), { parent: body })
    const offscreen = makeElement(makeRect(100, 1200, 180, 40), { parent: body })
    const scroller = makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowY: "auto" })
    const visibleInside = makeElement(makeRect(60, 140, 120, 30), { parent: scroller })
    const clippedBelow = makeElement(makeRect(60, 340, 120, 30), { parent: scroller })

    // Shadow-root child and slotted child clipped by a scrollable container still scroll on timeout.
    const host = makeElement(makeRect(50, 100, 300, 200), { parent: scroller })
    const shadowChild = makeElement(makeRect(60, 340, 120, 30))
    shadowChild.getRootNode = () => ({ nodeType: 11, host } as { nodeType: number })
    const slotHost = makeElement(makeRect(400, 100, 300, 200), { parent: body })
    const shadowScroller = makeElement(makeRect(400, 100, 300, 200), { overflowY: "auto" })
    shadowScroller.getRootNode = () => ({ nodeType: 11, host: slotHost } as { nodeType: number })
    const slot = makeElement(makeRect(400, 100, 300, 200), { parent: shadowScroller })
    const slottedClipped = Object.assign(makeElement(makeRect(410, 350, 120, 30), { parent: slotHost }), { assignedSlot: slot })

    const iframeEnv = loadHelpers("visible", undefined, { ioMode: "stall", isIframe: true })
    const inIframe = makeElement(makeRect(100, 200, 180, 40), { parent: iframeEnv.body })

    const results = await Promise.all([
      helpers.scrollIntoView(inView),
      helpers.scrollIntoView(offscreen),
      helpers.scrollIntoView(visibleInside),
      helpers.scrollIntoView(clippedBelow),
      helpers.scrollIntoView(shadowChild),
      helpers.scrollIntoView(slottedClipped),
      iframeEnv.helpers.scrollIntoView(inIframe),
    ])
    expect(getIoCalled()).toBe(6)
    expect(results).toEqual([false, "called", false, "called", "called", "called", "called"])
    expect([inView.scrolled, offscreen.scrolled, visibleInside.scrolled, clippedBelow.scrolled, shadowChild.scrolled, slottedClipped.scrolled, inIframe.scrolled])
      .toEqual([0, 1, 0, 1, 1, 1, 1])

    // Explicit 0 or partial ratios from IntersectionObserver must still scroll; 1 still skips.
    for (const [ratio, expected] of [[0, "called"], [0.5, "called"], [1, false]] as const) {
      const env = loadHelpers("visible", undefined, { ioMode: ratio })
      const el = makeElement(makeRect(100, 200, 180, 40), { parent: env.body })
      expect(await env.helpers.scrollIntoView(el)).toBe(expected)
      expect(el.scrolled).toBe(expected === false ? 0 : 1)
    }
  })

  test("scrollChain(el, true) reports visibility and nearest clipping scrollable ancestor while keeping 1-arg shape", () => {
    const { helpers, fakeDocument, body } = loadHelpers("visible", { width: 1000, height: 800 })
    const scroller = Object.assign(makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowY: "auto" }), {
      localName: "div",
      scrollLeft: 0,
      scrollTop: 0,
      scrollWidth: 300,
      scrollHeight: 1000,
    })
    Object.assign(fakeDocument, { elementFromPoint: () => scroller })
    const visibleRow = Object.assign(makeElement(makeRect(60, 140, 120, 30), { parent: scroller }), { scrollLeft: 0, scrollTop: 0 })
    const clippedRow = Object.assign(makeElement(makeRect(60, 450, 120, 30), { parent: scroller }), { scrollLeft: 0, scrollTop: 0 })

    expect(helpers.scrollChain(clippedRow)).toEqual({ x: [0, 0, 0], y: [0, 0, 0] })
    expect(helpers.scrollChain(visibleRow, true)).toEqual({ x: [0, 0, 0], y: [0, 0, 0], visible: true, scroller: null })

    const clipped = helpers.scrollChain(clippedRow, true)
    expect(clipped.visible).toBe(false)
    expect(clipped.scroller).toEqual({
      dx: 0,
      dy: 265,
      rect: { x: 50, y: 100, width: 300, height: 200 },
      box: { x: 50, y: 100, width: 300, height: 200 },
      point: { x: 200, y: 200 },
      hidden: false,
    })

    // Reuses a preferred pointer when it directly hits the scroller, skips it when covered, and returns point: null
    // when a scrollable overlay covers the entire nested box (even when the preferred pointer lies inside box).
    expect(helpers.scrollChain(clippedRow, true, { x: 120, y: 150 }, [0.5, 0.5]).scroller?.point).toEqual({ x: 120, y: 150 })
    const overlay = Object.assign(makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowY: "auto" }), {
      localName: "div",
      scrollWidth: 300,
      scrollHeight: 900,
    })
    Object.assign(fakeDocument, { elementFromPoint: (x: number, y: number) => (x === 120 && y === 150 ? overlay : scroller) })
    expect(helpers.scrollChain(clippedRow, true, { x: 120, y: 150 }, [0.5, 0.5]).scroller?.point).toEqual({ x: 200, y: 200 })
    Object.assign(fakeDocument, { elementFromPoint: () => overlay })
    const covered = helpers.scrollChain(clippedRow, true, { x: 120, y: 150 }, [0.5, 0.5])
    expect(covered.scroller?.box).toEqual({ x: 50, y: 100, width: 300, height: 200 })
    expect(covered.scroller?.point).toBeNull()
    Object.assign(fakeDocument, { elementFromPoint: () => scroller })

    // Offscreen nested scroller reports box: null and its own rect so the page can scroll toward it first.
    const offScroller = Object.assign(makeElement(makeRect(50, 1200, 300, 200), { parent: body, overflowY: "auto" }), {
      scrollLeft: 0,
      scrollTop: 0,
      scrollWidth: 300,
      scrollHeight: 1000,
    })
    const offRow = Object.assign(makeElement(makeRect(60, 1600, 120, 30), { parent: offScroller }), { scrollLeft: 0, scrollTop: 0 })
    const off = helpers.scrollChain(offRow, true)
    expect(off.visible).toBe(false)
    expect(off.scroller?.box).toBeNull()
    expect(off.scroller?.point).toBeNull()
    expect(off.scroller?.rect).toEqual({ x: 50, y: 1200, width: 300, height: 200 })

    // Doubly nested: inner scroller is clipped out of outer scroller, so the visible outer scroller is chosen first.
    const inner = Object.assign(makeElement(makeRect(60, 500, 200, 100), { parent: scroller, overflowY: "auto" }), {
      scrollLeft: 0,
      scrollTop: 0,
      scrollWidth: 200,
      scrollHeight: 600,
    })
    const deepRow = Object.assign(makeElement(makeRect(70, 750, 100, 20), { parent: inner }), { scrollLeft: 0, scrollTop: 0 })
    const deep = helpers.scrollChain(deepRow, true)
    expect(deep.scroller?.box).toEqual({ x: 50, y: 100, width: 300, height: 200 })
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

  test("elementScrollPoint requires wheel-eligible overflow, unclipped viewport bounds, and direct hit-test", () => {
    const { helpers, fakeDocument, body } = loadHelpers("visible", { width: 1000, height: 800 })
    const makeBox = (rect: Rect, opts: Parameters<typeof makeElement>[1], scrollWidth = rect.width, scrollHeight = rect.height) =>
      Object.assign(makeElement(rect, opts), { localName: "div", scrollWidth, scrollHeight })

    // Eligible overflow values on the requested axis succeed; hidden/clip/visible and wrong axis return null.
    for (const ov of ["auto", "scroll", "overlay"]) {
      const box = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowY: ov, overflowX: "hidden" }, 600, 600)
      Object.assign(fakeDocument, { elementFromPoint: () => box })
      expect(helpers.elementScrollPoint(box, "y", [0.5, 0.5])).toEqual({ x: 200, y: 200 })
      expect(helpers.elementScrollPoint(box, "x", [0.5, 0.5])).toBeNull()
    }
    for (const ov of ["hidden", "clip", "visible"]) {
      const box = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowY: ov }, 200, 600)
      Object.assign(fakeDocument, { elementFromPoint: () => box })
      expect(helpers.elementScrollPoint(box, "y")).toBeNull()
    }

    // No scroll range on the requested axis or vertical writing mode returns null.
    const noRange = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowY: "auto" }, 200, 200)
    const vertical = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowY: "auto", writingMode: "vertical-rl" }, 600, 600)
    Object.assign(fakeDocument, { elementFromPoint: () => noRange })
    expect(helpers.elementScrollPoint(noRange, "y")).toBeNull()
    Object.assign(fakeDocument, { elementFromPoint: () => vertical })
    expect(helpers.elementScrollPoint(vertical, "y")).toBeNull()

    // Fully clipped box (whose rect is still inside the viewport, so clickPoint says inViewport: true) returns null.
    const wrapper = makeBox(makeRect(100, 100, 200, 100), { parent: body, overflowY: "auto" }, 200, 600)
    const clipped = makeBox(makeRect(100, 300, 200, 100), { parent: wrapper, overflowY: "auto" }, 200, 600)
    Object.assign(fakeDocument, { elementFromPoint: () => body })
    expect(helpers.clickPoint(clipped)?.inViewport).toBe(true)
    expect(helpers.elementScrollPoint(clipped, "y")).toBeNull()
    // Even if elementFromPoint were called, clipToScrollers already rejects it.
    Object.assign(fakeDocument, { elementFromPoint: () => clipped })
    expect(helpers.elementScrollPoint(clipped, "y")).toBeNull()

    // Offscreen box and box covered by an overlay return null.
    const offscreen = makeBox(makeRect(100, 1200, 200, 200), { parent: body, overflowY: "auto" }, 200, 600)
    expect(helpers.elementScrollPoint(offscreen, "y")).toBeNull()
    const target = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowY: "auto" }, 200, 600)
    const overlay = makeBox(makeRect(100, 100, 200, 200), { parent: body })
    Object.assign(fakeDocument, { elementFromPoint: () => overlay })
    expect(helpers.elementScrollPoint(target, "y")).toBeNull()

    // Intervening nested scroller on the same axis is skipped (and rejected when covering all candidates);
    // a nested scroller only on the other axis is allowed.
    const innerY = makeBox(makeRect(100, 100, 200, 200), { parent: target, overflowY: "auto" }, 200, 500)
    const innerX = makeBox(makeRect(100, 100, 200, 200), { parent: target, overflowX: "auto" }, 500, 200)
    const iframe = Object.assign(makeElement(makeRect(100, 100, 200, 200), { parent: target }), { localName: "iframe" })
    Object.assign(fakeDocument, { elementFromPoint: () => innerY })
    expect(helpers.elementScrollPoint(target, "y")).toBeNull()
    Object.assign(fakeDocument, { elementFromPoint: (x: number, y: number) => (x === 200 && y === 200 ? innerY : target) })
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toEqual({ x: 200, y: 160 })
    Object.assign(fakeDocument, { elementFromPoint: () => innerX })
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toEqual({ x: 200, y: 200 })
    Object.assign(fakeDocument, { elementFromPoint: () => iframe })
    expect(helpers.elementScrollPoint(target, "y")).toBeNull()

    // Even a 1 px positive scroll range (201 vs 200) on an intervening scroller is rejected on the requested axis;
    // 200 vs 200 is allowed.
    const innerY201 = makeBox(makeRect(100, 100, 200, 200), { parent: target, overflowY: "auto" }, 200, 201)
    const innerY200 = makeBox(makeRect(100, 100, 200, 200), { parent: target, overflowY: "auto" }, 200, 200)
    Object.assign(fakeDocument, { elementFromPoint: () => innerY201 })
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toBeNull()
    Object.assign(fakeDocument, { elementFromPoint: () => innerY200 })
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toEqual({ x: 200, y: 200 })
    const targetX = makeBox(makeRect(100, 100, 200, 200), { parent: body, overflowX: "auto" }, 600, 200)
    const innerX201 = makeBox(makeRect(100, 100, 200, 200), { parent: targetX, overflowX: "auto" }, 201, 200)
    Object.assign(fakeDocument, { elementFromPoint: () => innerX201 })
    expect(helpers.elementScrollPoint(targetX, "x", [0.5, 0.5])).toBeNull()

    // Descends open shadow roots: allows plain shadow descendants, rejects shadow nested scrollers on the same axis.
    const host = makeBox(makeRect(100, 100, 200, 200), { parent: target })
    let shadowHit: unknown = null
    const shadowRoot = { nodeType: 11, host, elementFromPoint: () => shadowHit }
    const shadowPlain = Object.assign(makeBox(makeRect(100, 100, 200, 200), {}), { parentNode: shadowRoot })
    const shadowScroller = Object.assign(makeBox(makeRect(100, 100, 200, 200), { overflowY: "auto" }, 200, 500), { parentNode: shadowRoot })
    const shadowLeaf = makeBox(makeRect(100, 100, 200, 200), { parent: shadowScroller })
    Object.assign(host, { shadowRoot })
    Object.assign(fakeDocument, { elementFromPoint: () => host })
    shadowHit = shadowPlain
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toEqual({ x: 200, y: 200 })
    shadowHit = shadowLeaf
    expect(helpers.elementScrollPoint(target, "y", [0.5, 0.5])).toBeNull()
  })

  test("synchronous visibility rejects transformed/scaled/rotated/zoomed ancestors (e.g. scale(0.5) overflow:auto)", async () => {
    for (const [vis, ioMode] of [["hidden", undefined], ["visible", "stall"]] as const) {
      const { helpers, body } = loadHelpers(vis, { width: 1000, height: 800 }, { ioMode })
      // 200x200 local overflow:auto box with transform: scale(0.5) renders at 0..100 in viewport coordinates,
      // while clientWidth/clientHeight stay 200. A child at local y=260..300 renders at viewport y=130..150 (clipped!).
      const scaled = Object.assign(
        makeElement(makeRect(0, 0, 100, 100), {
          parent: body,
          overflowY: "auto",
          transform: "matrix(0.5, 0, 0, 0.5, 0, 0)",
          clientWidth: 200,
          clientHeight: 200,
        }),
        { scrollLeft: 0, scrollTop: 0, scrollWidth: 200, scrollHeight: 500 },
      )
      const clippedChild = Object.assign(makeElement(makeRect(0, 130, 80, 20), { parent: scaled }), { scrollLeft: 0, scrollTop: 0 })
      expect(helpers.scrollChain(clippedChild, true)).toMatchObject({ visible: false, scroller: null })
      expect(await helpers.scrollIntoView(clippedChild)).toBe("called")
      expect(clippedChild.scrolled).toBe(1)

      // A position: fixed child is still contained and clipped by a transformed overflow: auto ancestor.
      const fixedChild = Object.assign(
        makeElement(makeRect(0, 130, 80, 20), { parent: scaled, position: "fixed" }),
        { scrollLeft: 0, scrollTop: 0 },
      )
      expect(helpers.scrollChain(fixedChild, true)).toMatchObject({ visible: false, scroller: null })
      expect(await helpers.scrollIntoView(fixedChild)).toBe("called")
      expect(fixedChild.scrolled).toBe(1)
    }

    // Individual scale/rotate/zoom properties and a transformed grandparent also defer to scrolling.
    const { helpers, body } = loadHelpers("hidden", { width: 1000, height: 800 })
    for (const prop of [{ scale: "0.5" }, { rotate: "10deg" }, { zoom: "0.5" }]) {
      const grand = makeElement(makeRect(0, 0, 100, 100), { parent: body, ...prop })
      const box = makeElement(makeRect(0, 0, 100, 100), { parent: grand, overflowY: "auto", clientWidth: 200, clientHeight: 200 })
      const child = makeElement(makeRect(0, 130, 80, 20), { parent: box })
      expect(await helpers.scrollIntoView(child)).toBe("called")
      expect(child.scrolled).toBe(1)
    }
  })

  test("RTL horizontal scrolling uses signed [-max, 0] bounds at scrollLeft 0 and -100, and skips vertical writingMode", () => {
    const { helpers, body } = loadHelpers("visible", { width: 1000, height: 800 })
    const makeRtl = (scrollLeft: number) =>
      Object.assign(
        makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowX: "auto", direction: "rtl" }),
        { scrollLeft, scrollTop: 0, scrollWidth: 1000, scrollHeight: 200 },
      )

    // At scrollLeft = 0 (rightmost edge, range [-700, 0]): can scroll left (negative dx), cannot scroll right.
    const rtlAt0 = makeRtl(0)
    const leftChild0 = Object.assign(makeElement(makeRect(-200, 120, 100, 40), { parent: rtlAt0 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(leftChild0, true).scroller?.dx).toBe(-350)
    const farLeft0 = Object.assign(makeElement(makeRect(-1000, 120, 100, 40), { parent: rtlAt0 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(farLeft0, true).scroller?.dx).toBe(-700)
    const rightChild0 = Object.assign(makeElement(makeRect(360, 120, 80, 40), { parent: rtlAt0 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(rightChild0, true).scroller).toBeNull()

    // At scrollLeft = -100 (room: -600 left, +100 right).
    const rtlAtNeg100 = makeRtl(-100)
    const leftChild100 = Object.assign(makeElement(makeRect(-100, 120, 100, 40), { parent: rtlAtNeg100 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(leftChild100, true).scroller?.dx).toBe(-250)
    const farLeft100 = Object.assign(makeElement(makeRect(-1000, 120, 100, 40), { parent: rtlAtNeg100 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(farLeft100, true).scroller?.dx).toBe(-600)
    const rightChild100 = Object.assign(makeElement(makeRect(360, 120, 80, 40), { parent: rtlAtNeg100 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(rightChild100, true).scroller?.dx).toBe(100)
    const inView100 = Object.assign(makeElement(makeRect(100, 120, 80, 40), { parent: rtlAtNeg100 }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(inView100, true)).toMatchObject({ visible: true, scroller: null })

    // Vertical writing mode returns scroller: null so callers fall back to scrollIntoView/scrollTo.
    const vert = Object.assign(
      makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowX: "auto", writingMode: "vertical-rl" }),
      { scrollLeft: 0, scrollTop: 0, scrollWidth: 1000, scrollHeight: 200 },
    )
    const vertChild = Object.assign(makeElement(makeRect(-200, 120, 100, 40), { parent: vert }), { scrollLeft: 0, scrollTop: 0 })
    expect(helpers.scrollChain(vertChild, true).scroller).toBeNull()

    // scrollState reports rtl/vertical and scrollTo uses signed horizontal bounds.
    expect(helpers.scrollState(rtlAtNeg100)).toMatchObject({ x: -100, rtl: true, vertical: false })
    expect(helpers.scrollState(vert)).toMatchObject({ x: 0, rtl: false, vertical: true })

    const calls: Array<Record<string, unknown>> = []
    const record = (el: FakeEl) => Object.assign(el, { scrollTo: (opts: Record<string, unknown>) => calls.push(opts) })
    helpers.scrollTo(record(rtlAt0), "left")
    helpers.scrollTo(record(rtlAt0), "right")
    helpers.scrollTo(record(vert), "left")
    helpers.scrollTo(record(vert), "right")
    const ltr = Object.assign(
      makeElement(makeRect(50, 100, 300, 200), { parent: body, overflowX: "auto" }),
      { scrollLeft: 0, scrollTop: 0, scrollWidth: 1000, scrollHeight: 200 },
    )
    helpers.scrollTo(record(ltr), "left")
    helpers.scrollTo(record(ltr), "right")
    expect(calls).toEqual([
      { left: -700, behavior: "instant" },
      { left: 0, behavior: "instant" },
      { left: -700, behavior: "instant" },
      { left: 0, behavior: "instant" },
      { left: 0, behavior: "instant" },
      { left: 700, behavior: "instant" },
    ])
  })
})
