import { afterEach, beforeEach, describe, expect, test } from "bun:test"
import { handleKey, insertIntoEditable, resetInputState } from "../firefox-ext/src/content/input"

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

class FakeElement {
  nodeType = 1
  tagName = "DIV"
  parentElement: FakeElement | null = null
  events: string[] = []
  onEvent?: (ev: FakeEvent) => void
  dispatchEvent(ev: FakeEvent) {
    this.events.push(ev.type)
    this.onEvent?.(ev)
    return !ev.defaultPrevented
  }
}

class FakeInput extends FakeElement {
  override tagName = "INPUT"
  type: string
  value: string
  name = ""
  form = null
  disabled = false
  readOnly = false
  checked = false
  selectionStart: number | null
  selectionEnd: number | null
  selectionDirection: string | null = "none"
  constructor(type: string, value = "", withSelection = true) {
    super()
    this.type = type
    this.value = value
    this.selectionStart = withSelection ? value.length : null
    this.selectionEnd = withSelection ? value.length : null
  }
  setSelectionRange(start: number, end: number, direction = "none") {
    this.selectionStart = start
    this.selectionEnd = end
    this.selectionDirection = direction
  }
}

class FakeButton extends FakeElement {
  override tagName = "BUTTON"
  disabled = false
}

class FakeSelect extends FakeElement {
  override tagName = "SELECT"
  disabled = false
  multiple = false
  selectedIndex = 0
  options: Array<{ disabled: boolean; hidden: boolean; parentElement: unknown }>
  constructor(options: Array<{ disabled?: boolean; hidden?: boolean }>) {
    super()
    this.options = options.map((o) => ({ disabled: !!o.disabled, hidden: !!o.hidden, parentElement: this }))
  }
}

const g = globalThis as Record<string, unknown>
const names = ["document", "window", "HTMLInputElement", "HTMLTextAreaElement", "HTMLButtonElement", "HTMLSelectElement", "KeyboardEvent", "InputEvent", "MouseEvent", "Event", "getComputedStyle"]
const saved: Record<string, unknown> = {}
let scrolled: Array<[number, number]> = []

function focus(el: unknown) {
  g.document = { activeElement: el, body: null, documentElement: null }
}

function press(key: string, extra: { code?: string; text?: string; modifiers?: number } = {}) {
  const down = handleKey({ down: true, key, ...extra })
  handleKey({ down: false, key, ...extra })
  return down
}

beforeEach(() => {
  for (const n of names) saved[n] = g[n]
  scrolled = []
  g.HTMLInputElement = FakeInput
  g.HTMLTextAreaElement = class FakeTextarea extends FakeInput {}
  g.HTMLButtonElement = FakeButton
  g.HTMLSelectElement = FakeSelect
  g.KeyboardEvent = FakeEvent
  g.InputEvent = FakeEvent
  g.MouseEvent = FakeEvent
  g.Event = FakeEvent
  g.getComputedStyle = () => ({ overflowX: "visible", overflowY: "visible" })
  g.window = { innerHeight: 800, scrollBy: (dx: number, dy: number) => scrolled.push([dx, dy]) }
  resetInputState()
})

afterEach(() => {
  resetInputState()
  for (const n of names) g[n] = saved[n]
})

describe("Firefox WebExtension navigation and activation keys", () => {
  test("Space clicks a checkbox or button on keyup, unless the page cancels the key", () => {
    const box = new FakeInput("checkbox", "on", false)
    box.onEvent = (ev) => {
      if (ev.type === "click") box.checked = !box.checked
    }
    focus(box)
    expect(press(" ", { code: "Space", text: " " })).toEqual({ ok: true })
    expect(box.events).toEqual(["keydown", "keyup", "click"])
    expect(box.checked).toBe(true)

    const button = new FakeButton()
    focus(button)
    press(" ", { code: "Space", text: " " })
    expect(button.events).toEqual(["keydown", "keyup", "click"])

    const cancelled = new FakeButton()
    cancelled.onEvent = (ev) => {
      if (ev.type === "keydown") ev.preventDefault()
    }
    focus(cancelled)
    press(" ", { code: "Space", text: " " })
    expect(cancelled.events).toEqual(["keydown", "keyup"])
  })

  test("arrow keys, Home and End change a select's option and fire input and change", () => {
    const select = new FakeSelect([{}, { disabled: true }, {}, { hidden: true }])
    focus(select)
    expect(press("ArrowDown")).toEqual({ ok: true })
    expect(select.selectedIndex).toBe(2)
    expect(select.events).toEqual(["keydown", "input", "change", "keyup"])
    press("ArrowDown")
    expect(select.selectedIndex).toBe(2)
    press("Home")
    expect(select.selectedIndex).toBe(0)
    press("End")
    expect(select.selectedIndex).toBe(2)
    expect(press("PageDown").ok).toBe(false)
  })

  test("arrow keys, Home and End move the caret, so the next typed text lands there", () => {
    const field = new FakeInput("text", "abc")
    focus(field)
    expect(press("ArrowLeft")).toEqual({ ok: true })
    expect(insertIntoEditable(field as unknown as Element, "X")).toEqual({ ok: true })
    expect(field.value).toBe("abXc")
    press("Home")
    expect([field.selectionStart, field.selectionEnd]).toEqual([0, 0])
    press("End", { modifiers: 8 })
    expect([field.selectionStart, field.selectionEnd, field.selectionDirection]).toEqual([0, 4, "forward"])
    press("ArrowRight")
    expect([field.selectionStart, field.selectionEnd]).toEqual([4, 4])

    const area = new (g.HTMLTextAreaElement as typeof FakeInput)("textarea", "one\ntwo")
    focus(area)
    press("ArrowUp")
    expect(area.selectionStart).toBe(3)
    press("Home")
    expect(area.selectionStart).toBe(0)
  })

  test("keys with no reproducible default action fail instead of reporting success", () => {
    focus(new FakeInput("email", "a@b.co", false))
    expect(press("ArrowLeft")).toMatchObject({ ok: false, code: "unsupported" })
    focus(new FakeInput("text", "abc"))
    expect(press("ArrowLeft", { modifiers: 2 })).toMatchObject({ ok: false, code: "unsupported" })
    focus(new FakeSelect([{}, {}]))
    expect(press(" ", { code: "Space", text: " " })).toMatchObject({ ok: false, code: "unsupported" })
  })

  test("PageDown and Space scroll the page when no control has focus", () => {
    focus(new FakeElement())
    expect(press("PageDown")).toEqual({ ok: true })
    expect(press(" ", { code: "Space", text: " ", modifiers: 8 })).toEqual({ ok: true })
    expect(scrolled).toEqual([
      [0, 700],
      [0, -700],
    ])
  })
})
