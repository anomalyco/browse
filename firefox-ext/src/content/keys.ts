// Default actions for navigation and activation keys in the Firefox content script.
// A synthetic keydown never moves a caret, changes a select, ticks a checkbox, or scrolls the page, so these keys do
// it by hand after the page saw the key events. A key whose default action can't be reproduced fails instead of
// reporting success.

export type KeyMods = {
  readonly altKey: boolean
  readonly ctrlKey: boolean
  readonly metaKey: boolean
  readonly shiftKey: boolean
}

export type KeyOutcome = {
  readonly ok: boolean
  readonly code?: string
  readonly reason?: string
}

export const NAVIGATION_KEYS = new Set(["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End", "PageUp", "PageDown"])

const SCROLL_LINE = 40
const SCROLL_FAR = 1e9
const CARET_INPUT_TYPES = new Set(["text", "search", "url", "tel", "password", "email", "number"])
const SPACE_ACTIVATED_INPUT_TYPES = new Set(["checkbox", "radio", "button", "submit", "reset", "image"])
const FIELD_INPUT_TYPES = new Set(["date", "time", "datetime-local", "month", "week"])

const OK: KeyOutcome = { ok: true }

let spaceTarget: Element | null = null

function isInstance<T>(value: unknown, ctor: (new (...args: never[]) => T) | undefined): value is T {
  return typeof ctor === "function" && value instanceof ctor
}

function unsupported(key: string): KeyOutcome {
  return { ok: false, code: "unsupported", reason: `${key === " " ? "Space" : key} key without native browser input` }
}

function inputType(el: HTMLInputElement): string {
  return (el.type || "text").toLowerCase()
}

export function resetKeyState() {
  spaceTarget = null
}

export function scrollNearest(el: Element | null, dx: number, dy: number) {
  let cur = el
  while (cur && cur !== document.body && cur !== document.documentElement) {
    const style = getComputedStyle(cur)
    const canY = dy !== 0 && (style.overflowY === "auto" || style.overflowY === "scroll") && cur.scrollHeight > cur.clientHeight
    const canX = dx !== 0 && (style.overflowX === "auto" || style.overflowX === "scroll") && cur.scrollWidth > cur.clientWidth
    if (canX || canY) {
      cur.scrollBy(dx, dy)
      return
    }
    cur = cur.parentElement
  }
  window.scrollBy(dx, dy)
}

function dispatchClick(target: Element, mods: KeyMods) {
  target.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, composed: true, view: window, detail: 0, ...mods }))
}

function dispatchValueEvents(target: Element) {
  target.dispatchEvent(new Event("input", { bubbles: true, composed: true }))
  target.dispatchEvent(new Event("change", { bubbles: true }))
}

function isSpaceActivated(target: Element): boolean {
  if (isInstance(target, globalThis.HTMLButtonElement)) return !target.disabled
  if (isInstance(target, globalThis.HTMLInputElement)) return SPACE_ACTIVATED_INPUT_TYPES.has(inputType(target)) && !target.disabled
  return target.tagName === "SUMMARY"
}

/**
 * Space on a control that isn't a text field: arms a button, checkbox, radio or summary so keyup activates it, as a
 * browser does, and scrolls the page by a screen elsewhere. Returns null for text fields and inputs, which the printable
 * text path handles.
 */
export function spaceKeyDown(target: Element, mods: KeyMods): KeyOutcome | null {
  spaceTarget = null
  if (isSpaceActivated(target)) {
    spaceTarget = target
    return OK
  }
  if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) return null
  if (isInstance(target, globalThis.HTMLSelectElement)) return unsupported(" ")
  return scrollKey(target, mods.shiftKey ? "PageUp" : "PageDown", mods)
}

/** Space keyup: clicks the control Space was pressed on, unless the page cancelled the keyup. */
export function spaceKeyUp(target: Element, notCancelled: boolean, mods: KeyMods) {
  const armed = spaceTarget
  spaceTarget = null
  if (armed === target && notCancelled && isSpaceActivated(target)) dispatchClick(target, mods)
}

/** Arrow keys, Home, End, PageUp and PageDown: the default action for the focused element. */
export function navigationKey(target: Element, key: string, mods: KeyMods): KeyOutcome {
  if (isInstance(target, globalThis.HTMLSelectElement)) return selectKey(target, key, mods)
  if (isInstance(target, globalThis.HTMLTextAreaElement)) return caretKey(target, key, mods, true)
  if (isInstance(target, globalThis.HTMLInputElement)) {
    const t = inputType(target)
    if (t === "radio") return radioKey(target, key, mods)
    if (t === "range") return stepKey(target, key, mods)
    if (t === "number" && (key === "ArrowUp" || key === "ArrowDown")) return stepKey(target, key, mods)
    if (CARET_INPUT_TYPES.has(t)) return caretKey(target, key, mods, false)
    if (FIELD_INPUT_TYPES.has(t)) return unsupported(key)
    return scrollKey(target, key, mods)
  }
  if ((target as HTMLElement).isContentEditable && key !== "PageUp" && key !== "PageDown") return editableKey(key, mods)
  return scrollKey(target, key, mods)
}

function scrollKey(target: Element, key: string, mods: KeyMods): KeyOutcome {
  // Alt and Meta with arrows go back or forward in history, or jump, depending on the platform.
  if (mods.altKey || mods.metaKey) return unsupported(key)
  const page = Math.max(SCROLL_LINE, Math.round((Number(window.innerHeight) || 0) * 0.875))
  const deltas: Record<string, readonly [number, number]> = {
    ArrowLeft: [-SCROLL_LINE, 0],
    ArrowRight: [SCROLL_LINE, 0],
    ArrowUp: [0, -SCROLL_LINE],
    ArrowDown: [0, SCROLL_LINE],
    PageUp: [0, -page],
    PageDown: [0, page],
    Home: [0, -SCROLL_FAR],
    End: [0, SCROLL_FAR],
  }
  const delta = deltas[key]
  if (!delta) return unsupported(key)
  scrollNearest(target, delta[0], delta[1])
  return OK
}

function selectKey(target: HTMLSelectElement, key: string, mods: KeyMods): KeyOutcome {
  if (target.disabled) return OK
  // Alt+ArrowDown opens the list, and a multiple select moves a focus ring the page can't see.
  if (target.multiple || mods.altKey || mods.metaKey || key === "PageUp" || key === "PageDown") return unsupported(key)
  const options = Array.from(target.options)
  const reachable = options
    .map((option, index) => ({ option, index }))
    .filter(({ option }) => {
      const group = option.parentElement
      const groupDisabled = isInstance(group, globalThis.HTMLOptGroupElement) && group.disabled
      return !option.disabled && !option.hidden && !groupDisabled
    })
    .map(({ index }) => index)
  if (reachable.length === 0) return OK
  const current = target.selectedIndex
  let next = current
  if (key === "Home") next = reachable[0]
  else if (key === "End") next = reachable[reachable.length - 1]
  else if (key === "ArrowDown" || key === "ArrowRight") next = reachable.find((index) => index > current) ?? current
  else if (key === "ArrowUp" || key === "ArrowLeft") {
    const before = reachable.filter((index) => index < current)
    next = before.length > 0 ? before[before.length - 1] : current < 0 ? reachable[0] : current
  }
  if (next !== current) {
    target.selectedIndex = next
    dispatchValueEvents(target)
  }
  return OK
}

function radioKey(target: HTMLInputElement, key: string, mods: KeyMods): KeyOutcome {
  if (key !== "ArrowLeft" && key !== "ArrowRight" && key !== "ArrowUp" && key !== "ArrowDown") return scrollKey(target, key, mods)
  if (mods.altKey || mods.metaKey) return unsupported(key)
  if (!target.name) return OK
  const root = target.getRootNode() as Document | ShadowRoot
  const group = Array.from(root.querySelectorAll<HTMLInputElement>('input[type="radio" i]')).filter(
    (radio) => radio.name === target.name && radio.form === target.form && (radio === target || !radio.disabled),
  )
  const at = group.indexOf(target)
  if (at < 0 || group.length < 2) return OK
  const step = key === "ArrowLeft" || key === "ArrowUp" ? -1 : 1
  const next = group[(at + step + group.length) % group.length]
  try {
    next.focus()
  } catch {}
  dispatchClick(next, mods)
  return OK
}

function stepKey(target: HTMLInputElement, key: string, mods: KeyMods): KeyOutcome {
  if (target.disabled || target.readOnly) return OK
  if (mods.altKey || mods.metaKey) return unsupported(key)
  if (key === "PageUp" || key === "PageDown") return unsupported(key)
  const prev = target.value
  try {
    if (key === "Home" || key === "End") {
      const edge = key === "Home" ? target.min : target.max
      if (!edge) return unsupported(key)
      target.value = edge
    } else if (key === "ArrowUp" || key === "ArrowRight") {
      target.stepUp()
    } else {
      target.stepDown()
    }
  } catch {
    return unsupported(key)
  }
  if (target.value !== prev) dispatchValueEvents(target)
  return OK
}

function prevPos(value: string, pos: number): number {
  if (pos <= 0) return 0
  const low = value.charCodeAt(pos - 1)
  const high = pos >= 2 ? value.charCodeAt(pos - 2) : 0
  return low >= 0xdc00 && low <= 0xdfff && high >= 0xd800 && high <= 0xdbff ? pos - 2 : pos - 1
}

function nextPos(value: string, pos: number): number {
  if (pos >= value.length) return value.length
  const high = value.charCodeAt(pos)
  const low = value.charCodeAt(pos + 1)
  return high >= 0xd800 && high <= 0xdbff && low >= 0xdc00 && low <= 0xdfff ? pos + 2 : pos + 1
}

function lineStart(value: string, pos: number): number {
  return value.lastIndexOf("\n", pos - 1) + 1
}

function lineEnd(value: string, pos: number): number {
  const end = value.indexOf("\n", pos)
  return end < 0 ? value.length : end
}

function verticalPos(value: string, pos: number, down: boolean): number {
  const start = lineStart(value, pos)
  const column = pos - start
  if (!down) {
    if (start === 0) return 0
    const above = lineStart(value, start - 1)
    return Math.min(above + column, start - 1)
  }
  const end = lineEnd(value, pos)
  if (end === value.length) return value.length
  return Math.min(end + 1 + column, lineEnd(value, end + 1))
}

function caretKey(target: HTMLInputElement | HTMLTextAreaElement, key: string, mods: KeyMods, multiline: boolean): KeyOutcome {
  if (!multiline && (key === "PageUp" || key === "PageDown")) return scrollKey(target, key, mods)
  const boundary = key === "Home" || key === "End"
  // Word jumps (Ctrl/Alt+arrow) and platform line jumps (Meta+arrow) follow layout this can't see.
  if (mods.altKey || mods.metaKey || (mods.ctrlKey && !boundary)) return unsupported(key)
  let start: number | null = null
  let end: number | null = null
  let direction: string | null = null
  try {
    start = target.selectionStart
    end = target.selectionEnd
    direction = target.selectionDirection
  } catch {}
  // Inputs such as email and number have no selection API, so their caret can't be read or moved.
  if (typeof start !== "number" || typeof end !== "number") return unsupported(key)
  const value = target.value ?? ""
  const anchor = direction === "backward" ? end : start
  const focus = direction === "backward" ? start : end
  const collapse = !mods.shiftKey && start !== end
  let next: number
  switch (key) {
    case "ArrowLeft":
      next = collapse ? start : prevPos(value, focus)
      break
    case "ArrowRight":
      next = collapse ? end : nextPos(value, focus)
      break
    case "ArrowUp":
      next = multiline ? verticalPos(value, focus, false) : 0
      break
    case "ArrowDown":
      next = multiline ? verticalPos(value, focus, true) : value.length
      break
    case "Home":
      next = multiline && !mods.ctrlKey ? lineStart(value, focus) : 0
      break
    case "End":
      next = multiline && !mods.ctrlKey ? lineEnd(value, focus) : value.length
      break
    case "PageUp":
      next = 0
      break
    case "PageDown":
      next = value.length
      break
    default:
      return unsupported(key)
  }
  try {
    if (mods.shiftKey) {
      target.setSelectionRange(Math.min(anchor, next), Math.max(anchor, next), next < anchor ? "backward" : "forward")
    } else {
      target.setSelectionRange(next, next)
    }
  } catch {
    return unsupported(key)
  }
  return OK
}

function editableKey(key: string, mods: KeyMods): KeyOutcome {
  if (mods.altKey || mods.metaKey) return unsupported(key)
  const sel = typeof window.getSelection === "function" ? window.getSelection() : null
  if (!sel || typeof sel.modify !== "function" || sel.rangeCount === 0) return unsupported(key)
  const alter = mods.shiftKey ? "extend" : "move"
  const unit = mods.ctrlKey ? "word" : "character"
  try {
    switch (key) {
      case "ArrowLeft":
        if (!mods.shiftKey && !sel.isCollapsed) sel.collapseToStart()
        else sel.modify(alter, "backward", unit)
        break
      case "ArrowRight":
        if (!mods.shiftKey && !sel.isCollapsed) sel.collapseToEnd()
        else sel.modify(alter, "forward", unit)
        break
      case "ArrowUp":
      case "ArrowDown":
        if (mods.ctrlKey) return unsupported(key)
        sel.modify(alter, key === "ArrowUp" ? "backward" : "forward", "line")
        break
      case "Home":
      case "End":
        if (mods.ctrlKey) return unsupported(key)
        sel.modify(alter, key === "Home" ? "backward" : "forward", "lineboundary")
        break
      default:
        return unsupported(key)
    }
  } catch {
    return unsupported(key)
  }
  return OK
}
