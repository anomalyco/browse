import { beforeEach, describe, expect, test } from "bun:test"
import { installChrome, type StubEvent } from "../chrome-stub"

// The in-page handoff card (src/content/page-status.ts) on a minimal hand-rolled DOM: just what the card touches
// (elements, a closed shadow root, events, the popover top layer). Run by ../isolated.test.ts in a process of its
// own, because it installs DOM globals the other files must not see.

type Listener = (event: FakeEvent) => void
type FakeEvent = { type: string; target?: unknown; isTrusted?: boolean; newState?: string; button?: number; preventDefault?: () => void }

class FakeEventTarget {
  private readonly listeners = new Map<string, Listener[]>()
  addEventListener(type: string, listener: Listener) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener])
  }
  removeEventListener(type: string, listener: Listener) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((other) => other !== listener))
  }
  dispatchEvent(event: FakeEvent) {
    for (const listener of this.listeners.get(event.type) ?? []) listener({ target: this, preventDefault() {}, ...event })
  }
}

class Node extends FakeEventTarget {
  parent: Node | undefined
  readonly children: Node[] = []
  get nodeType(): number {
    return 0
  }
  get childNodes() {
    return this.children
  }
  get isConnected(): boolean {
    return this instanceof Document || (this.parent?.isConnected ?? false)
  }
  append(child: Node) {
    child.remove()
    child.parent = this
    this.children.push(child)
  }
  remove() {
    if (!this.parent) return
    this.parent.children.splice(this.parent.children.indexOf(this), 1)
    this.parent = undefined
  }
  contains(node: Node): boolean {
    return node === this || this.children.some((child) => child.contains(node))
  }
  querySelectorAll(): Element[] {
    // The script walks the page for foreign frames; return every element below this node.
    return this.children.flatMap((child) => [...(child.nodeType === 1 ? [child as Element] : []), ...child.querySelectorAll()])
  }
}

/**
 * Inline style with Chromium's `all` shorthand split: once longhands are set after `all: initial !important`, every
 * other longhand reads "initial" with no priority, and only `all` keeps "important".
 */
class Style {
  private readonly values = new Map<string, { value: string; priority: string }>()
  setProperty(name: string, value: string, priority = "") {
    this.values.set(name, { value, priority })
  }
  getPropertyValue(name: string) {
    return this.values.get(name)?.value ?? (this.values.has("all") ? this.values.get("all")!.value : "")
  }
  getPropertyPriority(name: string) {
    return this.values.get(name)?.priority ?? ""
  }
}

class Element extends Node {
  private readonly attributes = new Map<string, string>()
  readonly dataset: Record<string, string> = {}
  readonly style = new Style()
  textContent = ""
  title = ""
  disabled = false
  id = ""
  className = ""
  shadowRoot: ShadowRoot | null = null
  /** A closed shadow root: only chrome.dom.openOrClosedShadowRoot reaches it. */
  closedShadow: ShadowRoot | null = null
  popoverOpen = false
  /** Open as a modal dialog (:modal). */
  modal = false
  /** Its box; the whole viewport unless a test places it. */
  rect = { left: 0, top: 0, right: 1280, bottom: 800 }
  shown = 0
  hidden = 0
  constructor(readonly tagName: string) {
    super()
  }
  override get nodeType() {
    return 1
  }
  getAttribute(name: string) {
    return this.attributes.get(name) ?? null
  }
  setAttribute(name: string, value: string) {
    this.attributes.set(name, value)
  }
  removeAttribute(name: string) {
    this.attributes.delete(name)
  }
  hasAttribute(name: string) {
    return this.attributes.has(name)
  }
  getAttributeNames() {
    return [...this.attributes.keys()]
  }
  matches(selector: string) {
    if (selector === ":modal") return this.modal
    if (selector !== ":popover-open") throw new Error(`The shim only knows :popover-open and :modal, not ${selector}`)
    return this.popoverOpen
  }
  getBoundingClientRect() {
    return this.rect
  }
  showPopover() {
    if (this.popoverOpen) throw new Error("InvalidStateError: already open")
    this.popoverOpen = true
    this.shown++
    this.dispatchEvent({ type: "toggle", newState: "open" })
  }
  hidePopover() {
    if (!this.popoverOpen) throw new Error("InvalidStateError: not open")
    this.popoverOpen = false
    this.hidden++
    this.dispatchEvent({ type: "toggle", newState: "closed" })
  }
  attachShadow({ mode }: { mode: string }) {
    const shadow = new ShadowRoot(mode)
    shadow.host = this
    this.shadowRoot = mode === "open" ? shadow : null
    if (mode === "closed") this.closedShadow = shadow
    shadows.push(shadow)
    return shadow
  }
}

class HTMLElement extends Element {}
class HTMLDialogElement extends HTMLElement {
  open = false
}

class ShadowRoot extends Node {
  private readonly byId = new Map<string, Element>()
  host: Element | null = null
  constructor(readonly mode: string) {
    super()
  }
  override get nodeType() {
    return 11
  }
  set innerHTML(html: string) {
    // Elements with an id are all the card looks up.
    for (const [, tag, id] of html.matchAll(/<(\w+)[^>]*\bid="([^"]+)"/g)) {
      const element = new HTMLElement(tag!.toUpperCase())
      element.id = id!
      this.append(element)
      this.byId.set(id!, element)
    }
  }
  getElementById(id: string) {
    return this.byId.get(id) ?? null
  }
}

class Document extends Node {
  readonly documentElement = new HTMLElement("HTML")
  fullscreenElement: Element | null = null
  constructor() {
    super()
    this.append(this.documentElement)
  }
  override get nodeType() {
    return 9
  }
  createElement(tag: string) {
    return new HTMLElement(tag.toUpperCase())
  }
}

/** A text node: what a site shows as words. */
class Text extends Node {
  constructor(readonly textContent: string) {
    super()
  }
  override get nodeType() {
    return 3
  }
}

type FakeRecord = { addedNodes: Node[]; target?: unknown; attributeName?: string }
class MutationObserver {
  /** The observer the script made last, so a test can see whether it is watching the page. */
  static last: MutationObserver | undefined
  connected = false
  private readonly callback: ((records: FakeRecord[]) => void) | undefined
  constructor(callback?: (records: FakeRecord[]) => void) {
    this.callback = callback
    MutationObserver.last = this
  }
  observe() {
    this.connected = true
  }
  disconnect() {
    this.connected = false
  }
  /** Fires a batch of records, as Chrome would while the observer is connected. */
  emit(records: FakeRecord[]) {
    if (this.connected) this.callback?.(records)
  }
}

const shadows: ShadowRoot[] = []
const document = new Document()
Object.assign(globalThis, { document, Element, HTMLElement, HTMLDialogElement, ShadowRoot, Document, MutationObserver, location: new URL("https://bank.example/login") })

const stub = installChrome()
// Content scripts can open closed shadow roots; a test can take it away to see the fallbacks.
const dom = { openOrClosedShadowRoot: (element: Element) => element.shadowRoot ?? element.closedShadow }
;(stub.chrome as { dom?: unknown }).dom = dom
const sent: Array<Record<string, unknown>> = []
let failSend = false
;(stub.chrome.runtime as { sendMessage: unknown }).sendMessage = async (message: Record<string, unknown>) => {
  sent.push(message)
  if (failSend) throw new Error("The background is gone")
}
// Second-granular rate limit; the tests set the clock.
let now = 1_000
Object.defineProperty(performance, "now", { value: () => now, configurable: true })

await import("../../src/content/page-status")

const tell = (message: unknown) => (chrome.runtime.onMessage as unknown as StubEvent).emit(message, {}, () => {})
/** Sends a message to the script and returns what it answered. */
function ask(message: unknown) {
  let answer: unknown
  ;(chrome.runtime.onMessage as unknown as StubEvent).emit(message, {}, (value: unknown) => {
    answer = value
  })
  return answer
}
let handoff = 0
function waitFor(message = "Sign in") {
  const handoffId = `handoff-${++handoff}`
  tell({ action: "page-status.set", status: { state: "waiting", owner: "session", sessionId: "github", handoffId, message } })
  return handoffId
}
/** The card's host: the element the script put in the page. */
const host = () => document.documentElement.children.find((child) => child instanceof Element && child.getAttribute("popover") === "manual") as Element | undefined
const card = () => shadows.at(-1)!
/** The blue edge around the page: the element the script put in the page that isn't a popover. */
const edge = () => document.documentElement.children.find((child) => child instanceof Element && child !== host() && child.getAttribute("popover") === null) as Element | undefined
/** Places the card and the pill in the bottom right corner, as the stylesheet does in a 1280×800 viewport. */
function placeCard() {
  card().getElementById("card")!.rect = { left: 948, top: 620, right: 1268, bottom: 742 }
  card().getElementById("pill")!.rect = { left: 1150, top: 752, right: 1268, bottom: 778 }
}
/** A popover the page (or another extension) shows at `rect`. */
function popoverAt(rect: Element["rect"]) {
  const popover = new HTMLElement("DIV")
  popover.rect = rect
  return popover
}
const button = () => card().getElementById("continue")!
const realSetTimeout = globalThis.setTimeout
const realClearTimeout = globalThis.clearTimeout
const settle = () => new Promise((resolve) => realSetTimeout(resolve, 0))

type PendingTimer = { id: number; delay: number; callback: () => void }
async function withFakeTimeouts(run: (timers: Map<number, PendingTimer>) => Promise<void>) {
  const timers = new Map<number, PendingTimer>()
  let nextId = 1
  globalThis.setTimeout = ((callback: () => void, delay = 0) => {
    const id = nextId++
    timers.set(id, { id, delay, callback })
    return id
  }) as unknown as typeof setTimeout
  globalThis.clearTimeout = ((id?: number) => {
    if (id !== undefined) timers.delete(id)
  }) as unknown as typeof clearTimeout
  try {
    await run(timers)
  } finally {
    globalThis.setTimeout = realSetTimeout
    globalThis.clearTimeout = realClearTimeout
  }
}
function fireNextTimer(timers: Map<number, PendingTimer>) {
  const timer = timers.values().next().value
  expect(timer).toBeDefined()
  timers.delete(timer!.id)
  timer!.callback()
  return timer!
}

beforeEach(() => {
  tell({ action: "page-status.clear" })
  sent.length = 0
  failSend = false
  now += 1_000
})

describe("handoff card", () => {
  test("shows in the top layer with the page's origin and the agent's message", () => {
    waitFor("Approve the payment")
    expect(host()?.popoverOpen).toBe(true)
    expect(card().mode).toBe("closed")
    expect(card().getElementById("origin")!.textContent).toBe("https://bank.example")
    expect(card().getElementById("message")!.textContent).toBe("Approve the payment")
    tell({ action: "page-status.clear" })
    expect(host()).toBeUndefined()
  })

  test("only a trusted click completes the handoff, once", async () => {
    const handoffId = waitFor()
    button().dispatchEvent({ type: "click", isTrusted: false })
    expect(sent.filter((message) => message.action === "handoff.complete")).toEqual([])
    button().dispatchEvent({ type: "click", isTrusted: true })
    button().dispatchEvent({ type: "click", isTrusted: true })
    expect(sent.filter((message) => message.action === "handoff.complete")).toEqual([{ action: "handoff.complete", handoffId }])
    expect(button().disabled).toBe(true)
    expect(button().textContent).toBe("Continuing…")
  })

  test("completes when the page stops the click before it reaches the button", () => {
    const userActivation = { isActive: false }
    Object.defineProperty(navigator, "userActivation", { value: userActivation, configurable: true })
    const handoffId = waitFor()
    const activate = () => card().getElementById("activated")!.dispatchEvent({ type: "beforetoggle", isTrusted: true, newState: "open" })
    // A script's click also runs the button's built-in action, but without a user gesture.
    activate()
    expect(sent).toEqual([])
    userActivation.isActive = true
    activate()
    activate()
    expect(sent).toEqual([{ action: "handoff.complete", handoffId }])
  })

  test("completes when the page cancels the click, only for a press released on the button", async () => {
    await withFakeTimeouts(async (timers) => {
      const handoffId = waitFor()
      const pointer = (type: string, isTrusted = true) => button().dispatchEvent({ type, isTrusted, button: 0 })
      pointer("pointerup")
      pointer("pointerdown", false)
      pointer("pointerup", false)
      pointer("pointerdown")
      pointer("pointerleave")
      pointer("pointerup")
      expect(timers.size).toBe(0)
      pointer("pointerdown")
      pointer("pointerup")
      expect(sent).toEqual([])
      fireNextTimer(timers)
      expect(sent).toEqual([{ action: "handoff.complete", handoffId }])
      // A press for one handoff never completes the next.
      waitFor()
      pointer("pointerdown")
      pointer("pointerup")
      waitFor()
      fireNextTimer(timers)
      expect(sent).toHaveLength(1)
    })
  })

  test("Continue works again when the background can't be reached", async () => {
    waitFor()
    failSend = true
    button().dispatchEvent({ type: "click", isTrusted: true })
    await settle()
    expect(button().disabled).toBe(false)
    failSend = false
    button().dispatchEvent({ type: "click", isTrusted: true })
    expect(sent.filter((message) => message.action === "handoff.complete")).toHaveLength(2)
  })

  test("a recorded tab gets no card", () => {
    tell({ action: "page-status.set", status: { state: "waiting", owner: "session", handoffId: "recorded", message: "Sign in", recording: true } })
    expect(host()).toBeUndefined()
  })

  test("a page that closes the popover or restyles the host gets it back", async () => {
    waitFor()
    const element = host()!
    element.setAttribute("style", "display:none")
    element.hidePopover()
    await settle()
    expect(element.popoverOpen).toBe(true)
    // raise() strips the page's attributes on the next top-layer change.
    element.remove()
    document.dispatchEvent({ type: "toggle", target: new HTMLDialogElement("DIALOG"), newState: "open" })
    expect(host()).toBe(element)
    expect(element.getAttributeNames()).toEqual(["popover"])
  })

  test("throttles rapid hidePopover reopen loops to ten per second and retries once the budget renews", async () => {
    await withFakeTimeouts(async (timers) => {
      waitFor()
      const element = host()!
      const initialShown = element.shown

      // Open toggles do not spend the reopen budget.
      for (let i = 0; i < 20; i++) element.dispatchEvent({ type: "toggle", newState: "open" })
      await settle()
      expect(element.shown).toBe(initialShown)

      // Multiple closed toggles in the same turn coalesce into a single reopen.
      element.hidePopover()
      for (let i = 0; i < 15; i++) element.dispatchEvent({ type: "toggle", newState: "closed" })
      await settle()
      expect(element.popoverOpen).toBe(true)
      expect(element.shown).toBe(initialShown + 1)

      // A page that closes the popover on every open toggle stops reopening after 10 total reopens in the second.
      let fighting = true
      element.addEventListener("toggle", (event) => {
        if (fighting && event.newState === "open" && element.popoverOpen) element.hidePopover()
      })
      element.hidePopover()
      await settle()
      expect(element.shown).toBe(initialShown + 10)
      expect(element.popoverOpen).toBe(false)
      expect(timers.size).toBe(1)
      expect(timers.values().next().value!.delay).toBe(1_000)

      // An early timer firing before the second rolls over reschedules instead of dropping the reopen.
      fighting = false
      now += 400
      fireNextTimer(timers)
      await settle()
      expect(element.popoverOpen).toBe(false)
      expect(element.shown).toBe(initialShown + 10)
      expect(timers.size).toBe(1)
      expect(timers.values().next().value!.delay).toBe(600)

      // Once the next second starts, the scheduled retry reopens the card without another closed toggle.
      now += 600
      fireNextTimer(timers)
      await settle()
      expect(element.popoverOpen).toBe(true)
      expect(element.shown).toBe(initialShown + 11)
      expect(timers.size).toBe(0)
    })
  })

  test("cancels a pending reopen retry when waiting ends or the host is replaced", async () => {
    const exhaust = async (element: Element) => {
      element.addEventListener("toggle", (event) => {
        if (event.newState === "open" && element.popoverOpen) element.hidePopover()
      })
      element.hidePopover()
      await settle()
    }

    await withFakeTimeouts(async (timers) => {
      waitFor()
      const first = host()!
      await exhaust(first)
      const firstShown = first.shown
      expect(first.popoverOpen).toBe(false)
      expect(timers.size).toBe(1)
      const staleAfterRunning = timers.values().next().value!.callback

      tell({ action: "page-status.set", status: { state: "running", owner: "session" } })
      expect(timers.size).toBe(0)
      now += 1_000
      staleAfterRunning()
      await settle()
      expect(host()).toBeUndefined()
      expect(first.popoverOpen).toBe(false)
      expect(first.shown).toBe(firstShown)

      // Clearing and creating a new host cancels the old retry, and a stale callback ignores the replacement host.
      waitFor()
      const second = host()!
      await exhaust(second)
      const secondShown = second.shown
      expect(timers.size).toBe(1)
      const staleAfterClear = timers.values().next().value!.callback

      tell({ action: "page-status.clear" })
      expect(timers.size).toBe(0)
      now += 1_000
      waitFor()
      const replacement = host()!
      expect(replacement).not.toBe(second)
      const replacementShown = replacement.shown
      replacement.popoverOpen = false
      staleAfterClear()
      await settle()
      expect(second.popoverOpen).toBe(false)
      expect(second.shown).toBe(secondShown)
      expect(replacement.popoverOpen).toBe(false)
      expect(replacement.shown).toBe(replacementShown)
    })
  })

  test("bounds observer-driven reopens when a page hides the popover and mutates host attributes", async () => {
    await withFakeTimeouts(async (timers) => {
      waitFor()
      const element = host()!
      const observer = MutationObserver.last!
      const initialShown = element.shown

      // Repairing an attribute on an already-open host does not reopen or spend the shared budget.
      element.setAttribute("style", "display:none")
      observer.emit([{ addedNodes: [], target: element, attributeName: "style" }])
      await settle()
      expect(element.getAttributeNames()).toEqual(["popover"])
      expect(element.shown).toBe(initialShown)

      // Simulate a page hiding the popover and mutating an attribute on every open, with the observer
      // firing before the browser's queued closed toggle event runs.
      let fighting = true
      let pokes = 0
      const hideAndMutate = () => {
        element.popoverOpen = false
        element.setAttribute("data-poke", String(++pokes))
        observer.emit([{ addedNodes: [], target: element, attributeName: "data-poke" }])
      }
      element.addEventListener("toggle", (event) => {
        if (fighting && event.newState === "open" && element.popoverOpen) hideAndMutate()
      })
      hideAndMutate()
      await settle()
      expect(element.shown).toBe(initialShown + 10)
      expect(element.popoverOpen).toBe(false)
      expect(element.getAttributeNames()).toEqual(["popover"])
      expect(timers.size).toBe(1)

      // Further attribute mutations while over budget are still repaired without reopening or duplicating the timer.
      element.setAttribute("hidden", "")
      observer.emit([{ addedNodes: [], target: element, attributeName: "hidden" }])
      await settle()
      expect(element.getAttributeNames()).toEqual(["popover"])
      expect(element.shown).toBe(initialShown + 10)
      expect(timers.size).toBe(1)

      // Once the page stops fighting and the budget renews, the card returns to the top layer.
      fighting = false
      now += timers.values().next().value!.delay
      fireNextTimer(timers)
      await settle()
      expect(element.popoverOpen).toBe(true)
      expect(element.shown).toBe(initialShown + 11)
      expect(timers.size).toBe(0)
    })
  })

  test("repairs host and edge immediately in a mixed batch with a covering dialog when over budget", async () => {
    await withFakeTimeouts(async (timers) => {
      waitFor()
      const element = host()!
      const outline = edge()!
      const observer = MutationObserver.last!
      const initialShown = element.shown

      // Spend all 10 reopens in this second while leaving the host open.
      for (let i = 0; i < 10; i++) {
        element.hidePopover()
        await settle()
      }
      expect(element.popoverOpen).toBe(true)
      expect(element.shown).toBe(initialShown + 10)
      expect(timers.size).toBe(0)

      // In one observer batch, the page marks the open host inert, restyles the edge, and opens a covering dialog.
      element.setAttribute("inert", "")
      outline.setAttribute("style", "display:none")
      const dialog = new HTMLDialogElement("DIALOG")
      dialog.open = true
      dialog.modal = true
      observer.emit([
        { addedNodes: [], target: dialog, attributeName: "open" },
        { addedNodes: [], target: element, attributeName: "inert" },
        { addedNodes: [], target: outline, attributeName: "style" },
      ])
      expect(element.getAttributeNames()).toEqual(["popover"])
      expect(outline.getAttributeNames()).toEqual([])
      expect(element.popoverOpen).toBe(true)
      expect(element.shown).toBe(initialShown + 10)
      expect(element.hidden).toBe(10)
      await settle()
      expect(element.shown).toBe(initialShown + 10)
      expect(element.hidden).toBe(10)
      expect(timers.size).toBe(0)
    })
  })
})

describe("edge", () => {
  test("the blue edge is drawn outside the top layer, and goes with the card", () => {
    waitFor()
    const element = edge()
    expect(element).toBeDefined()
    expect(element!.popoverOpen).toBe(false)
    expect(element!.shown).toBe(0)
    tell({ action: "page-status.clear" })
    expect(edge()).toBeUndefined()
  })

  test("a page that removes or restyles the edge gets it back with the card", () => {
    waitFor()
    const element = edge()!
    element.setAttribute("style", "display:none")
    element.remove()
    document.dispatchEvent({ type: "toggle", target: new HTMLDialogElement("DIALOG"), newState: "open" })
    expect(edge()).toBe(element)
    expect(element.getAttributeNames()).toEqual([])
  })
})

describe("retop", () => {
  test("a dialog or popover the page opens later puts the card back on top", () => {
    waitFor()
    const element = host()!
    const shown = element.shown
    document.dispatchEvent({ type: "toggle", target: new HTMLDialogElement("DIALOG"), newState: "open" })
    expect(element.hidden).toBe(1)
    expect(element.shown).toBe(shown + 1)
    expect(element.popoverOpen).toBe(true)
  })

  test("closing toggles, the card's own toggles and an exited fullscreen don't re-top", () => {
    waitFor()
    const element = host()!
    document.dispatchEvent({ type: "toggle", target: new HTMLDialogElement("DIALOG"), newState: "closed" })
    document.dispatchEvent({ type: "toggle", target: element, newState: "open" })
    document.dispatchEvent({ type: "fullscreenchange", target: new HTMLElement("VIDEO") })
    expect(element.hidden).toBe(0)
    document.fullscreenElement = new HTMLElement("VIDEO")
    document.dispatchEvent({ type: "fullscreenchange", target: document.fullscreenElement })
    document.fullscreenElement = null
    expect(element.hidden).toBe(1)
  })

  test("at most ten times a second, so a page can't loop with the card", () => {
    waitFor()
    const element = host()!
    const popover = new HTMLElement("DIV")
    for (let i = 0; i < 25; i++) document.dispatchEvent({ type: "toggle", target: popover, newState: "open" })
    expect(element.hidden).toBe(10)
    now += 1_000
    document.dispatchEvent({ type: "toggle", target: popover, newState: "open" })
    expect(element.hidden).toBe(11)
    expect(element.popoverOpen).toBe(true)
  })

  test("a popover away from the card, such as a password manager's menu under a field, stays on top", () => {
    waitFor()
    placeCard()
    const element = host()!
    const menu = popoverAt({ left: 370, top: 252, right: 730, bottom: 374 })
    for (let i = 0; i < 5; i++) document.dispatchEvent({ type: "toggle", target: menu, newState: "open" })
    expect(element.hidden).toBe(0)
    expect(element.popoverOpen).toBe(true)
  })

  test("a popover over the card or its pill, or a modal dialog anywhere, still puts the card back on top", () => {
    waitFor()
    placeCard()
    const element = host()!
    document.dispatchEvent({ type: "toggle", target: popoverAt({ left: 900, top: 700, right: 1000, bottom: 760 }), newState: "open" })
    expect(element.hidden).toBe(1)
    document.dispatchEvent({ type: "toggle", target: popoverAt({ left: 1200, top: 760, right: 1210, bottom: 770 }), newState: "open" })
    expect(element.hidden).toBe(2)
    const dialog = new HTMLDialogElement("DIALOG")
    dialog.modal = true
    dialog.rect = { left: 400, top: 200, right: 800, bottom: 500 }
    document.dispatchEvent({ type: "toggle", target: dialog, newState: "open" })
    expect(element.hidden).toBe(3)
    expect(element.popoverOpen).toBe(true)
  })

  test("the card stops listening once the handoff is over", () => {
    waitFor()
    const element = host()!
    tell({ action: "page-status.set", status: { state: "running", owner: "session" } })
    expect(host()).toBeUndefined()
    document.dispatchEvent({ type: "toggle", target: new HTMLElement("DIV"), newState: "open" })
    expect(element.hidden).toBe(0)
  })

  test("an invalidated extension context clears its orphaned card on a static page with no DOM events", async () => {
    const runtime = stub.chrome.runtime as { id?: string }
    const originalId = runtime.id
    try {
      waitFor()
      placeCard()
      const element = host()!
      runtime.id = undefined
      for (let i = 0; i < 40 && host(); i++) await new Promise((resolve) => setTimeout(resolve, 50))
      expect(host()).toBeUndefined()
      expect(edge()).toBeUndefined()
      expect(element.hidden).toBe(0)
      expect(MutationObserver.last?.connected ?? false).toBe(false)
    } finally {
      runtime.id = originalId
    }
  })

  test("an invalidated extension context clears immediately on a top-layer event instead of fighting a reloaded copy", () => {
    const runtime = stub.chrome.runtime as { id?: string }
    const originalId = runtime.id
    try {
      waitFor()
      placeCard()
      const element = host()!
      runtime.id = undefined
      document.dispatchEvent({ type: "toggle", target: popoverAt({ left: 900, top: 700, right: 1000, bottom: 760 }), newState: "open" })
      expect(host()).toBeUndefined()
      expect(edge()).toBeUndefined()
      expect(element.hidden).toBe(0)
      expect(MutationObserver.last?.connected ?? false).toBe(false)
    } finally {
      runtime.id = originalId
    }
  })
})

/** This window's prototypes copied into another realm: the same behaviour, but none of this window's classes. */
const realmCopies = new Map<object, object>()
function copyPrototype(prototype: object | null): object | null {
  if (prototype === null || prototype === Object.prototype) return prototype
  let copy = realmCopies.get(prototype)
  if (!copy) {
    copy = Object.create(copyPrototype(Object.getPrototypeOf(prototype))) as object
    Object.defineProperties(copy, Object.getOwnPropertyDescriptors(prototype))
    realmCopies.set(prototype, copy)
  }
  return copy
}
/** Moves `node`, what's under it and their shadow roots into that realm, as a same-origin frame's document is. */
function intoOwnRealm(node: Node) {
  const element = node.nodeType === 1 ? (node as Element) : undefined
  const shadow = element?.shadowRoot ?? element?.closedShadow
  Object.setPrototypeOf(node, copyPrototype(Object.getPrototypeOf(node)))
  for (const child of node.children) intoOwnRealm(child)
  if (shadow) intoOwnRealm(shadow)
}

describe("foreign frames", () => {
  /** A frame or host another extension (or the page, as a decoy) put in the DOM. */
  function decoy(tag: string, attributes: Record<string, string> = {}) {
    const element = new HTMLElement(tag)
    for (const [name, value] of Object.entries(attributes)) element.setAttribute(name, value)
    document.documentElement.append(element)
    return element
  }

  test("a running agent leaves the page's decoy frames alone; only a failed command asks for them to go", () => {
    const iframe = decoy("IFRAME", { src: "chrome-extension://aaa/decoy.html" })
    const bitwarden = decoy("DIV")
    bitwarden.id = "bitwarden-decoy"
    const onepassword = decoy("COM-1PASSWORD-FIELD")
    const embed = decoy("EMBED", { src: "chrome-extension://bbb/decoy" })
    const own = decoy("IFRAME", { src: "chrome-extension://stubextensionid/content.html" })
    try {
      tell({ action: "page-status.set", status: { state: "running", owner: "session" } })
      // Nothing is deleted just because an agent runs, and nothing watches the page for new frames either: a site's
      // decoys (or a password manager's UI) stay exactly where the site put them.
      for (const element of [iframe, bitwarden, onepassword, embed]) expect(document.documentElement.contains(element)).toBe(true)
      expect(MutationObserver.last?.connected ?? false).toBe(false)
      const late = decoy("IFRAME", { src: "chrome-extension://ccc/late.html" })
      expect(document.documentElement.contains(late)).toBe(true)

      // The background's request after a debugger command actually failed on a foreign frame removes concrete
      // chrome-extension:// frames first without touching unrelated password-manager hosts.
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 3 })
      expect([iframe, embed, late].some((element) => document.documentElement.contains(element))).toBe(false)
      expect([bitwarden, onepassword].every((element) => document.documentElement.contains(element))).toBe(true)
      // A second request with no open chrome-extension:// frames falls back to closed-shadow password-manager hosts.
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 2 })
      expect([bitwarden, onepassword].some((element) => document.documentElement.contains(element))).toBe(false)
      // This extension's own frame is never touched.
      expect(document.documentElement.contains(own)).toBe(true)
    } finally {
      for (const element of [iframe, bitwarden, onepassword, embed, own]) element.remove()
    }
  })

  /** A custom element holding `children` in a closed shadow root, as password managers and some sites build. */
  function closedHost(tag: string, children: HTMLElement[], attributes: Record<string, string> = {}) {
    const element = decoy(tag, attributes)
    const shadow = element.attachShadow({ mode: "closed" })
    for (const child of children) shadow.append(child)
    return element
  }
  function frame(src: string) {
    const element = new HTMLElement("IFRAME")
    element.setAttribute("src", src)
    return element
  }

  test("an autofill menu's frame in a closed shadow root goes with its overlay host", () => {
    const menu = closedHost("X-FILL-MENU-7F3A", [frame("chrome-extension://ddd/menu.html")], { popover: "manual" })
    try {
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 1 })
      expect(document.documentElement.contains(menu)).toBe(false)
    } finally {
      menu.remove()
    }
  })

  test("Bitwarden's inline menu matches Chromium's split of all: initial !important when its root can't be opened", () => {
    const menu = closedHost("RANDOM-TAG-QWZX", [frame("chrome-extension://eee/menu.html")], { popover: "manual" })
    menu.style.setProperty("all", "initial", "important")
    menu.style.setProperty("position", "fixed", "important")
    menu.style.setProperty("display", "block", "important")
    menu.style.setProperty("z-index", "2147483647", "important")
    ;(stub.chrome as { dom?: unknown }).dom = undefined
    try {
      expect(menu.style.getPropertyPriority("color")).toBe("")
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 1 })
      expect(document.documentElement.contains(menu)).toBe(false)
    } finally {
      ;(stub.chrome as { dom?: unknown }).dom = dom
      menu.remove()
    }
  })

  test("a foreign frame inside a site's widget goes alone: buttons, links, text, site frames and nested components keep the host", () => {
    const wrap = (...children: Node[]) => {
      const element = new HTMLElement("DIV")
      for (const child of children) element.append(child)
      return element
    }
    const nested = new HTMLElement("SITE-PRICE")
    nested.attachShadow({ mode: "closed" }).append(new Text("$12"))
    const iconButton = new HTMLElement("DIV")
    iconButton.setAttribute("role", "button")
    iconButton.setAttribute("aria-label", "Pay")
    iconButton.setAttribute("tabindex", "0")
    const interactiveWrap = new HTMLElement("DIV")
    interactiveWrap.setAttribute("role", "button")
    interactiveWrap.setAttribute("aria-label", "Pay")
    interactiveWrap.setAttribute("tabindex", "0")
    const emptyCssIcon = new HTMLElement("SPAN")
    emptyCssIcon.className = "pay-icon"
    const widgets = [
      [new HTMLElement("BUTTON")],
      [new HTMLElement("A")],
      [iconButton],
      [emptyCssIcon],
      [wrap(new HTMLElement("SPAN"), wrap(new Text("Pay with card")))],
      [frame("https://js.payments.example/card.html")],
      [wrap(nested)],
    ].map((content, index) => {
      const extension = frame(`chrome-extension://ggg/${index}.html`)
      return { extension, host: closedHost(`SITE-PAY-${index}`, [...content, wrap(extension)] as HTMLElement[]) }
    })
    const wrappedExt = frame("chrome-extension://ggg/wrapped.html")
    interactiveWrap.append(wrappedExt)
    const wrappedWidget = { extension: wrappedExt, host: closedHost("SITE-PAY-WRAP", [interactiveWrap]) }
    const allWidgets = [...widgets, wrappedWidget]
    try {
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: allWidgets.length })
      for (const { extension, host: widget } of allWidgets) {
        expect(document.documentElement.contains(widget)).toBe(true)
        expect(widget.closedShadow!.contains(extension)).toBe(false)
        expect(widget.closedShadow!.children.length).toBeGreaterThan(0)
      }
    } finally {
      for (const { host: widget } of allWidgets) widget.remove()
    }
  })

  test("an overlay of styles and empty wrappers around the frame still goes with its host", () => {
    const shell = new HTMLElement("DIV")
    shell.append(new Text("  "))
    shell.append(frame("chrome-extension://hhh/menu.html"))
    const menu = closedHost("X-FILL-MENU-9C2B", [new HTMLElement("STYLE"), shell])
    try {
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 1 })
      expect(document.documentElement.contains(menu)).toBe(false)
    } finally {
      menu.remove()
    }
  })

  test("in a same-origin frame, whose nodes come from another realm, an overlay goes and the site's widget stays", () => {
    const inner = new Document()
    const overlay = new HTMLElement("X-FILL-MENU-4D1E")
    const overlayFrame = frame("chrome-extension://iii/menu.html")
    overlay.attachShadow({ mode: "closed" }).append(overlayFrame)
    const widget = new HTMLElement("SITE-CHECKOUT")
    const pay = new HTMLElement("BUTTON")
    const extension = frame("chrome-extension://iii/fill.html")
    const widgetShadow = widget.attachShadow({ mode: "closed" })
    for (const child of [pay, frame("https://js.payments.example/card.html"), extension]) widgetShadow.append(child)
    inner.documentElement.append(overlay)
    inner.documentElement.append(widget)
    intoOwnRealm(inner)
    expect(widgetShadow instanceof ShadowRoot || overlay instanceof HTMLElement).toBe(false)
    const outer = decoy("IFRAME", { src: "https://bank.example/frame.html" })
    ;(outer as unknown as { contentDocument: unknown }).contentDocument = inner
    try {
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 2 })
      expect(inner.documentElement.contains(overlay)).toBe(false)
      expect(inner.documentElement.contains(widget)).toBe(true)
      expect(widgetShadow.contains(extension)).toBe(false)
      expect(widgetShadow.contains(pay)).toBe(true)
    } finally {
      outer.remove()
    }
  })

  test("a site's closed shadow roots, its own frames and browse's card stay", () => {
    waitFor()
    const field = new HTMLElement("INPUT")
    const extension = frame("chrome-extension://fff/fill.html")
    const component = closedHost("SITE-LOGIN-FORM", [field, new HTMLElement("BUTTON"), extension])
    const checkout = frame("https://js.payments.example/checkout.html")
    const widget = closedHost("SITE-CHALLENGE", [frame("https://challenges.example/widget.html")])
    const card = host()!
    const outline = edge()!
    document.documentElement.append(checkout)
    try {
      // The foreign frame inside the site's form goes; the form, its field and the site's own frames don't.
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 1 })
      expect(component.closedShadow!.contains(extension)).toBe(false)
      expect(component.closedShadow!.contains(field)).toBe(true)
      for (const element of [component, checkout, widget, card, outline]) expect(document.documentElement.contains(element)).toBe(true)
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 0 })
    } finally {
      for (const element of [component, checkout, widget]) element.remove()
    }
  })

  test("shadowOf skips openOrClosedShadowRoot on tags that cannot host author shadow roots", () => {
    const nonHostTags = ["SCRIPT", "A", "IMG", "INPUT", "SVG", "BUTTON"]
    const nonHosts = nonHostTags.map((tag) => decoy(tag))
    const divHost = closedHost("DIV", [frame("chrome-extension://jjj/div.html")])
    const pmHost = closedHost("COM-1PASSWORD-MENU", [frame("chrome-extension://jjj/1p.html")])
    const bwHost = closedHost("BIT-NOTIFICATION-BAR-ROOT", [frame("chrome-extension://jjj/bw.html")])
    const probedTags: string[] = []
    ;(stub.chrome as { dom?: unknown }).dom = {
      openOrClosedShadowRoot: (element: Element) => {
        probedTags.push(element.tagName.toUpperCase())
        return element.shadowRoot ?? element.closedShadow
      },
    }
    try {
      expect(ask({ action: "evict-extension-frames" })).toEqual({ removed: 3 })
      for (const tag of nonHostTags) {
        expect(probedTags).not.toContain(tag)
      }
      expect(probedTags).toContain("DIV")
      expect(probedTags).toContain("COM-1PASSWORD-MENU")
      expect(probedTags).toContain("BIT-NOTIFICATION-BAR-ROOT")
      expect([divHost, pmHost, bwHost].some((el) => document.documentElement.contains(el))).toBe(false)
    } finally {
      ;(stub.chrome as { dom?: unknown }).dom = dom
      for (const element of [...nonHosts, divHost, pmHost, bwHost]) element.remove()
    }
  })
})
