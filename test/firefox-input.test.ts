import { describe, expect, test } from "bun:test"
import { handleKey, handlePointer, insertIntoEditable, resetInputState } from "../firefox-ext/src/content/input"
import { createContentDispatcher } from "../firefox-ext/src/content/main"

describe("Firefox WebExtension input blockers: fill replace, disabled/readOnly, beforeinput mutation, iframe screen coords", () => {
  test("callHelper fill/selectText replaces value on number/email inputs instead of appending or leaving stale text", async () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevWin = g.window
    const prevInputCtor = g.HTMLInputElement
    const prevTextareaCtor = g.HTMLTextAreaElement
    const prevKey = g.KeyboardEvent
    const prevInputEv = g.InputEvent
    const prevCreateHelpers = g.__browseFfextCreateHelpers

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }

    let activeEl: unknown = null
    class FakeInput {
      nodeType = 1
      tagName = "INPUT"
      type: string
      disabled = false
      readOnly = false
      #value: string
      events: FakeEvent[] = []
      constructor(type: string, value = "") {
        this.type = type
        this.#value = value
      }
      get value() {
        return this.#value
      }
      set value(v: string) {
        this.#value = v
      }
      select() {}
      focus() {
        activeEl = this
      }
      dispatchEvent(ev: FakeEvent) {
        this.events.push(ev)
        return !ev.defaultPrevented
      }
    }

    g.HTMLInputElement = FakeInput
    g.HTMLTextAreaElement = class FakeTextarea {}
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent
    g.window = { screenX: 0, screenY: 0, outerWidth: 1280, innerWidth: 1280, outerHeight: 800, innerHeight: 800 }
    g.document = {
      get activeElement() {
        return activeEl
      },
      body: null,
      documentElement: null,
    }

    const num = new FakeInput("number", "42")
    const email = new FakeInput("email", "old@a.com")
    g.__browseFfextCreateHelpers = () => ({
      first(sel: string) {
        return sel === "#num" ? num : email
      },
      fill(el: FakeInput) {
        el.select()
        el.focus()
        return "needsinput"
      },
      selectText(el: FakeInput) {
        el.select()
        el.focus()
        return "done"
      },
      caretToEnd() {},
    })

    try {
      resetInputState()
      const dispatcher = createContentDispatcher()
      const installed = (await dispatcher.dispatch("installHelpers", {})) as { token: string }
      const numHandle = (await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "first",
        specJson: JSON.stringify([{ v: "#num" }]),
        handleTokens: [],
        returnsRef: true,
      })) as { token: string }
      const emailHandle = (await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "first",
        specJson: JSON.stringify([{ v: "#email" }]),
        handleTokens: [],
        returnsRef: true,
      })) as { token: string }

      // 1. fill("42" -> "7") replaces instead of appending "427"
      await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "fill",
        specJson: JSON.stringify([{ h: 0 }, { v: "7" }]),
        handleTokens: [numHandle.token],
      })
      await expect(dispatcher.dispatch("insertText", { text: "7" })).resolves.toEqual({ ok: true })
      expect(num.value).toBe("7")

      // 2. fill("7" -> "") via Delete clears to "" instead of leaving "7" unchanged
      await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "fill",
        specJson: JSON.stringify([{ h: 0 }, { v: "" }]),
        handleTokens: [numHandle.token],
      })
      await expect(dispatcher.dispatch("key", { down: true, key: "Delete" })).resolves.toEqual({ ok: true })
      expect(num.value).toBe("")

      // 3. fill("old@a.com" -> "new@b.com") via typed_fill keystrokes replaces instead of appending
      await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "fill",
        specJson: JSON.stringify([{ h: 0 }, { v: "new@b.com" }]),
        handleTokens: [emailHandle.token],
      })
      for (const ch of "new@b.com") {
        await expect(dispatcher.dispatch("key", { down: true, key: ch, text: ch })).resolves.toEqual({ ok: true })
      }
      expect(email.value).toBe("new@b.com")

      // 4. caretToEnd clears selectAllTarget so subsequent typing appends
      await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "selectText",
        specJson: JSON.stringify([{ h: 0 }]),
        handleTokens: [emailHandle.token],
      })
      await dispatcher.dispatch("callHelper", {
        receiverToken: installed.token,
        method: "caretToEnd",
        specJson: JSON.stringify([{ h: 0 }]),
        handleTokens: [emailHandle.token],
      })
      await expect(dispatcher.dispatch("insertText", { text: "!" })).resolves.toEqual({ ok: true })
      expect(email.value).toBe("new@b.com!")
    } finally {
      resetInputState()
      g.document = prevDoc
      g.window = prevWin
      g.HTMLInputElement = prevInputCtor
      g.HTMLTextAreaElement = prevTextareaCtor
      g.KeyboardEvent = prevKey
      g.InputEvent = prevInputEv
      g.__browseFfextCreateHelpers = prevCreateHelpers
    }
  })

  test("disabled/readOnly controls fail honestly on Backspace, Delete, printable keys, and beforeinput readOnly flip", () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevInputCtor = g.HTMLInputElement
    const prevTextareaCtor = g.HTMLTextAreaElement
    const prevKey = g.KeyboardEvent
    const prevInputEv = g.InputEvent

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }

    class FakeInput {
      nodeType = 1
      tagName = "INPUT"
      type: string
      disabled = false
      readOnly = false
      selectionStart: number | null
      selectionEnd: number | null
      #value: string
      events: FakeEvent[] = []
      onBeforeInput?: () => void
      setSelectionRange?: (start: number, end: number) => void

      constructor(type: string, value: string, withSelection: boolean) {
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
        this.#value = v
      }
      dispatchEvent(ev: FakeEvent) {
        this.events.push(ev)
        if (ev.type === "beforeinput" && this.onBeforeInput) this.onBeforeInput()
        return !ev.defaultPrevented
      }
    }

    class FakeTextarea extends FakeInput {
      override tagName = "TEXTAREA"
      constructor(value: string) {
        super("textarea", value, true)
      }
    }

    g.HTMLInputElement = FakeInput
    g.HTMLTextAreaElement = FakeTextarea
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent

    try {
      resetInputState()
      // 1. Disabled and read-only email, number, text, and textarea fail honestly on Backspace, Delete, and printable keys
      for (const flag of ["disabled", "readOnly"] as const) {
        for (const el of [
          new FakeInput("email", "a@b.co", false),
          new FakeInput("number", "42", false),
          new FakeInput("text", "abc", true),
          new FakeTextarea("notes"),
        ]) {
          el[flag] = true
          const initial = el.value
          g.document = { activeElement: el, body: null, documentElement: null }
          expect(handleKey({ down: true, key: "Backspace" }).ok, `${el.type} ${flag} Backspace`).toBe(false)
          expect(handleKey({ down: true, key: "Delete" }).ok, `${el.type} ${flag} Delete`).toBe(false)
          expect(handleKey({ down: true, key: "7", text: "7" }).ok, `${el.type} ${flag} printable`).toBe(false)
          expect(insertIntoEditable(el as unknown as Element, "7").ok, `${el.type} ${flag} insert`).toBe(false)
          expect(el.value).toBe(initial)
        }
      }

      // 2. Non-editable non-text input (date) also fails on printable key, while non-input DIV still allows key shortcuts
      const dateInput = new FakeInput("date", "2026-12-15", false)
      g.document = { activeElement: dateInput, body: null, documentElement: null }
      expect(handleKey({ down: true, key: "5", text: "5" }).ok).toBe(false)
      expect(dateInput.value).toBe("2026-12-15")

      const div = { nodeType: 1, tagName: "DIV", dispatchEvent: () => true }
      g.document = { activeElement: div, body: div, documentElement: div }
      expect(handleKey({ down: true, key: "j", text: "j" })).toEqual({ ok: true })

      // 3. beforeinput listener flipping readOnly=true blocks mutation on both value-text (email/number) and selection-text controls
      const numFlip = new FakeInput("number", "42", false)
      numFlip.onBeforeInput = () => {
        numFlip.readOnly = true
      }
      g.document = { activeElement: numFlip, body: null, documentElement: null }
      const numRes = insertIntoEditable(numFlip as unknown as Element, "9")
      expect(numRes).toMatchObject({ ok: false, code: "refused" })
      expect(numFlip.value).toBe("42")
      expect(numFlip.events.map((e) => e.type)).toEqual(["beforeinput"])

      const textFlip = new FakeInput("text", "abc", true)
      textFlip.onBeforeInput = () => {
        textFlip.readOnly = true
      }
      g.document = { activeElement: textFlip, body: null, documentElement: null }
      const textRes = insertIntoEditable(textFlip as unknown as Element, "Z")
      expect(textRes).toMatchObject({ ok: false, code: "refused" })
      expect(textFlip.value).toBe("abc")
      expect(textFlip.events.map((e) => e.type)).toEqual(["beforeinput"])

      // 4. Replacing a selected value whose first typed character matches prev collapses selection so the next key appends
      const tel = new FakeInput("tel", "5", true)
      tel.setSelectionRange!(0, 1)
      g.document = { activeElement: tel, body: null, documentElement: null }
      for (const ch of "5551234") {
        expect(handleKey({ down: true, key: ch, text: ch })).toEqual({ ok: true })
      }
      expect(tel.value).toBe("5551234")
    } finally {
      resetInputState()
      g.document = prevDoc
      g.HTMLInputElement = prevInputCtor
      g.HTMLTextAreaElement = prevTextareaCtor
      g.KeyboardEvent = prevKey
      g.InputEvent = prevInputEv
    }
  })

  test("iframe pointer screen coordinates reflect top-level chrome + iframe position instead of iframe inner dimensions", () => {
    const g = globalThis as Record<string, unknown>
    const prevDoc = g.document
    const prevWin = g.window
    const prevMouse = g.MouseEvent
    const prevPointer = g.PointerEvent

    class FakeEvent {
      type: string
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
    }

    g.MouseEvent = FakeEvent
    g.PointerEvent = FakeEvent

    const makeTarget = () => {
      const events: FakeEvent[] = []
      return {
        nodeType: 1,
        tagName: "DIV",
        tabIndex: -1,
        parentElement: null,
        events,
        dispatchEvent(ev: FakeEvent) {
          events.push(ev)
          return true
        },
      }
    }

    try {
      // Top-level window: screenX=100, screenY=50, outer=1296x893, inner=1280x800 -> chrome=(8, 85), viewportOrigin=(108, 135)
      const topWin: Record<string, unknown> = {
        screenX: 100,
        screenY: 50,
        outerWidth: 1296,
        innerWidth: 1280,
        outerHeight: 893,
        innerHeight: 800,
        scrollBy: () => {},
        getComputedStyle: () => ({ borderLeftWidth: "2px", borderTopWidth: "3px", paddingLeft: "4px", paddingTop: "5px" }),
      }
      topWin.parent = topWin

      // Two identically sized same-origin iframes (300x200) at different positions in topWin
      const iframeAWin = {
        screenX: 100,
        screenY: 50,
        outerWidth: 1296,
        innerWidth: 300,
        outerHeight: 893,
        innerHeight: 200,
        parent: topWin,
        frameElement: {
          getBoundingClientRect: () => ({ left: 50, top: 40, width: 300, height: 200 }),
          clientLeft: 2,
          clientTop: 3,
        },
        scrollBy: () => {},
      }
      const iframeBWin = {
        screenX: 100,
        screenY: 50,
        outerWidth: 1296,
        innerWidth: 300,
        outerHeight: 893,
        innerHeight: 200,
        parent: topWin,
        frameElement: {
          getBoundingClientRect: () => ({ left: 400, top: 300, width: 300, height: 200 }),
          clientLeft: 2,
          clientTop: 3,
        },
        scrollBy: () => {},
      }

      // Local point (10, 20) in iframe A: origin(108, 135) + iframe(50+2+4, 40+3+5) + local(10, 20) = (174, 203)
      resetInputState()
      const elA = makeTarget()
      g.window = iframeAWin
      g.document = { activeElement: elA, body: elA, documentElement: elA, elementFromPoint: () => elA }
      handlePointer({ kind: "move", x: 10, y: 20 })
      expect(elA.events.find((e) => e.type === "pointermove")!.init).toMatchObject({
        clientX: 10,
        clientY: 20,
        screenX: 174,
        screenY: 203,
      })

      // Same local point (10, 20) in iframe B: origin(108, 135) + iframe(400+2+4, 300+3+5) + local(10, 20) = (524, 463)
      resetInputState()
      const elB = makeTarget()
      g.window = iframeBWin
      g.document = { activeElement: elB, body: elB, documentElement: elB, elementFromPoint: () => elB }
      handlePointer({ kind: "move", x: 10, y: 20 })
      expect(elB.events.find((e) => e.type === "pointermove")!.init).toMatchObject({
        clientX: 10,
        clientY: 20,
        screenX: 524,
        screenY: 463,
      })

      // Cross-origin iframe (frameElement === null) with driver-supplied screenX/screenY uses exact driver coords
      resetInputState()
      const elX = makeTarget()
      g.window = {
        screenX: 100,
        screenY: 50,
        outerWidth: 1296,
        innerWidth: 300,
        outerHeight: 893,
        innerHeight: 200,
        parent: {},
        frameElement: null,
        scrollBy: () => {},
      }
      g.document = { activeElement: elX, body: elX, documentElement: elX, elementFromPoint: () => elX }
      handlePointer({ kind: "move", x: 10, y: 20, screenX: 612, screenY: 444 })
      expect(elX.events.find((e) => e.type === "pointermove")!.init).toMatchObject({
        clientX: 10,
        clientY: 20,
        screenX: 612,
        screenY: 444,
      })

      // Cross-origin iframe WITHOUT driver-supplied screen coords must NOT subtract iframe innerWidth from top outerWidth
      elX.events.length = 0
      handlePointer({ kind: "move", x: 10, y: 20 })
      expect(elX.events.find((e) => e.type === "pointermove")!.init).toMatchObject({
        screenX: 110,
        screenY: 70,
      })
    } finally {
      resetInputState()
      g.document = prevDoc
      g.window = prevWin
      g.MouseEvent = prevMouse
      g.PointerEvent = prevPointer
    }
  })

  test("Enter in a contenteditable inserts a paragraph (Shift+Enter a line break) and fails honestly when it can't", () => {
    const g = globalThis as Record<string, unknown>
    const prev = { document: g.document, HTMLInputElement: g.HTMLInputElement, HTMLTextAreaElement: g.HTMLTextAreaElement, KeyboardEvent: g.KeyboardEvent, InputEvent: g.InputEvent }

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }
    const editor = {
      nodeType: 1,
      tagName: "DIV",
      isContentEditable: true,
      events: [] as FakeEvent[],
      cancel: "",
      dispatchEvent(ev: FakeEvent) {
        this.events.push(ev)
        if (ev.type === this.cancel) ev.preventDefault()
        return !ev.defaultPrevented
      },
    }
    const commands: string[] = []
    let applied = true
    g.HTMLInputElement = class {}
    g.HTMLTextAreaElement = class {}
    g.KeyboardEvent = FakeEvent
    g.InputEvent = FakeEvent
    g.document = {
      activeElement: editor,
      execCommand(cmd: string) {
        commands.push(cmd)
        return applied
      },
    }

    try {
      resetInputState()
      expect(handleKey({ down: true, key: "Enter" })).toEqual({ ok: true })
      expect(handleKey({ down: true, key: "Enter", modifiers: 8 })).toEqual({ ok: true })
      expect(commands).toEqual(["insertParagraph", "insertLineBreak"])
      expect(editor.events.filter((e) => e.type === "beforeinput").map((e) => e.init?.inputType)).toEqual([
        "insertParagraph",
        "insertLineBreak",
      ])

      applied = false
      expect(handleKey({ down: true, key: "Enter" }).ok).toBe(false)

      applied = true
      commands.length = 0
      editor.cancel = "beforeinput"
      expect(handleKey({ down: true, key: "Enter" })).toMatchObject({ ok: false, code: "refused" })
      editor.cancel = "keydown"
      expect(handleKey({ down: true, key: "Enter" })).toEqual({ ok: true })
      expect(commands).toEqual([])
    } finally {
      resetInputState()
      Object.assign(g, prev)
    }
  })

  test("handleKey derives legacy keyCode and which from code for shifted digits and punctuation on down and up", () => {
    const g = globalThis as Record<string, unknown>
    const prev = { document: g.document, HTMLInputElement: g.HTMLInputElement, HTMLTextAreaElement: g.HTMLTextAreaElement, KeyboardEvent: g.KeyboardEvent }

    class FakeEvent {
      type: string
      defaultPrevented = false
      constructor(public eventType: string, public init?: Record<string, unknown>) {
        this.type = eventType
      }
      preventDefault() {
        this.defaultPrevented = true
      }
    }
    const target = {
      nodeType: 1,
      tagName: "DIV",
      events: [] as FakeEvent[],
      dispatchEvent(ev: FakeEvent) {
        this.events.push(ev)
        return !ev.defaultPrevented
      },
    }
    g.HTMLInputElement = class {}
    g.HTMLTextAreaElement = class {}
    g.KeyboardEvent = FakeEvent
    g.document = { activeElement: target }

    const cases: Array<[string, string, number]> = [
      [")", "Digit0", 48],
      ["!", "Digit1", 49],
      ["@", "Digit2", 50],
      ["#", "Digit3", 51],
      ["$", "Digit4", 52],
      ["%", "Digit5", 53],
      ["^", "Digit6", 54],
      ["&", "Digit7", 55],
      ["*", "Digit8", 56],
      ["(", "Digit9", 57],
      ["~", "Backquote", 192],
      ["_", "Minus", 173],
      ["-", "Minus", 173],
      ["+", "Equal", 61],
      ["=", "Equal", 61],
      ["{", "BracketLeft", 219],
      ["}", "BracketRight", 221],
      ["|", "Backslash", 220],
      [":", "Semicolon", 59],
      [";", "Semicolon", 59],
      ['"', "Quote", 222],
      ["<", "Comma", 188],
      [">", "Period", 190],
      ["?", "Slash", 191],
      ["/", "Slash", 191],
    ]

    try {
      resetInputState()
      const unshifted = new Set(["/", "-", "=", ";"])
      for (const [key, code, expected] of cases) {
        target.events.length = 0
        const modifiers = unshifted.has(key) ? 0 : 8
        expect(handleKey({ down: true, key, code, modifiers })).toEqual({ ok: true })
        expect(handleKey({ down: false, key, code, modifiers })).toEqual({ ok: true })
        expect(target.events.map((e) => e.type)).toEqual(["keydown", "keyup"])
        for (const ev of target.events) {
          expect(ev.init).toMatchObject({ key, code, keyCode: expected, which: expected, shiftKey: modifiers === 8 })
        }
      }

      // Without a code, legacy glyph fallback stays intact.
      target.events.length = 0
      handleKey({ down: true, key: "a" })
      handleKey({ down: false, key: "a" })
      expect(target.events.map((e) => [e.type, e.init?.keyCode, e.init?.which])).toEqual([
        ["keydown", 65, 65],
        ["keyup", 65, 65],
      ])
    } finally {
      resetInputState()
      Object.assign(g, prev)
    }
  })
})
