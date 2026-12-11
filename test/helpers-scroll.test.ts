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

function loadHelpers(visibilityState: "visible" | "hidden", viewport = { width: 1280, height: 800 }) {
  const src = fs
    .readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/helpers.js"), "utf8")
    .replace("__NAMING__", "() => ({})")
    .replace("__CAPTURE__", "() => ({})")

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
  const factory = new Function(
    "window",
    "document",
    "innerWidth",
    "innerHeight",
    "scrollX",
    "scrollY",
    "getComputedStyle",
    "IntersectionObserver",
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
  ) as {
    scrollIntoView: (el: FakeEl) => Promise<void>
    clickPoint: (el: FakeEl, position?: { x: number; y: number }) => { x: number; y: number; width?: number; height?: number; inViewport: boolean } | null
  }
  return { helpers, body, getIoCalled: () => ioCalled }
}

describe("helpers.js scrollIntoView and clickPoint (Wave 2 P0)", () => {
  test("hidden background tab skips instant center-scroll when element is already visible in viewport", async () => {
    const { helpers, body, getIoCalled } = loadHelpers("hidden")
    const inView = makeElement(makeRect(100, 200, 180, 40), { parent: body })
    await helpers.scrollIntoView(inView)
    expect(inView.scrolled).toBe(0)
    expect(getIoCalled()).toBe(0)

    const offscreen = makeElement(makeRect(100, 1200, 180, 40), { parent: body })
    await helpers.scrollIntoView(offscreen)
    expect(offscreen.scrolled).toBe(1)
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
})