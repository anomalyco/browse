// A hidden Firefox tab hands wheel and pointer events to the page without scrolling or moving a range slider:
// helpers.js scrolls for an uncancelled wheel and sets a dragged slider's value, only while the document is hidden.
import { describe, expect, test } from "bun:test"
import fs from "node:fs"
import path from "node:path"

type Box = { scrollTop: number; scrollLeft: number; scrollHeight: number; scrollWidth: number; clientHeight: number; clientWidth: number }
type Node = Box & {
  parentElement: Node | null
  style: { overflowX: string; overflowY: string; writingMode: string; direction: string }
  scrollBy: (opts: { left: number; top: number }) => void
  getRootNode: () => object
}

function node(parent: Node | null, overflow = "visible", box: Partial<Box> = {}): Node {
  const n: Node = {
    scrollTop: 0,
    scrollLeft: 0,
    scrollHeight: 100,
    scrollWidth: 100,
    clientHeight: 100,
    clientWidth: 100,
    ...box,
    parentElement: parent,
    style: { overflowX: overflow, overflowY: overflow, writingMode: "horizontal-tb", direction: "ltr" },
    scrollBy: ({ left, top }) => {
      n.scrollLeft += left
      n.scrollTop += top
    },
    getRootNode: () => ({}),
  }
  return n
}

class FakeInput {
  type = "range"
  value = "0"
  min = ""
  max = ""
  disabled = false
  events: string[] = []
  style = { writingMode: "horizontal-tb", direction: "ltr" }
  getBoundingClientRect() {
    return { left: 0, top: 100, right: 200, bottom: 120, width: 200, height: 20 }
  }
  dispatchEvent(event: { type: string }) {
    this.events.push(event.type)
  }
}

function load(visibilityState: "visible" | "hidden", at: unknown) {
  const src = fs
    .readFileSync(path.resolve(import.meta.dir, "../rust/crates/browse-page/js/helpers.js"), "utf8")
    .replace("__NAMING__", "() => ({})")
    .replace("__CAPTURE__", "() => ({})")
  const documentElement = node(null)
  const body = node(documentElement)
  const page = { x: 0, y: 0 }
  let listener: ((event: unknown) => void) | null = null
  const document = { visibilityState, documentElement, body, elementFromPoint: () => at }
  const helpers = new Function(
    "document",
    "getComputedStyle",
    "addEventListener",
    "scrollBy",
    "HTMLInputElement",
    "Event",
    `return (${src})`,
  )(
    document,
    (element: { style: unknown }) => element.style,
    (_type: string, fn: (event: unknown) => void) => (listener = fn),
    ({ left, top }: { left: number; top: number }) => {
      page.x += left
      page.y += top
    },
    FakeInput,
    class {
      type: string
      constructor(type: string) {
        this.type = type
      }
    },
  )
  return { helpers, body, page, wheel: (defaultPrevented = false) => listener?.({ defaultPrevented }) }
}

describe("helpers.js in a hidden tab", () => {
  test("scrolls the page for a wheel it got but didn't scroll for", () => {
    const { helpers, page, wheel } = load("hidden", null)
    helpers.wheelWatch()
    wheel()
    expect(helpers.scrollIgnoredWheel(null, 10, 10, 0, 600)).toBe(true)
    expect(page).toEqual({ x: 0, y: 600 })
  })

  test("scrolls the nearest scroller with room under the pointer", () => {
    const { body, page, wheel, helpers } = load("hidden", null)
    const list = node(body, "auto", { scrollHeight: 500 })
    const row = node(list)
    helpers.wheelWatch()
    wheel()
    expect(helpers.scrollIgnoredWheel(row, 10, 10, 0, 50)).toBe(true)
    expect(list.scrollTop).toBe(50)
    expect(page.y).toBe(0)
  })

  test("leaves a wheel alone that never arrived, was cancelled, or landed in a visible tab", () => {
    for (const [state, arrived, cancelled] of [["hidden", false, false], ["hidden", true, true], ["visible", true, false]] as const) {
      const { helpers, page, wheel } = load(state, null)
      helpers.wheelWatch()
      if (arrived) wheel(cancelled)
      expect(helpers.scrollIgnoredWheel(null, 10, 10, 0, 600)).toBe(false)
      expect(page.y).toBe(0)
    }
  })

  test("moves a dragged range slider to the drop point and fires input and change", () => {
    const slider = new FakeInput()
    const { helpers } = load("hidden", slider)
    expect(helpers.hiddenRangeAt(10, 108)).toEqual({ value: "0" })
    expect(helpers.dragRange(10, 108, 100, 108, "0")).toBe(true)
    expect(slider.value).toBe("50")
    expect(slider.events).toEqual(["input", "change"])
  })

  test("leaves a slider alone that the drag moved, or in a visible tab", () => {
    const slider = new FakeInput()
    slider.value = "30"
    expect(load("hidden", slider).helpers.dragRange(10, 108, 100, 108, "0")).toBe(false)
    expect(slider.value).toBe("30")
    expect(load("visible", slider).helpers.hiddenRangeAt(10, 108)).toBeNull()
  })
})
