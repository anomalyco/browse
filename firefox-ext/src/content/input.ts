// Honest synthetic pointer, keyboard, editable text insertion, and drag input helpers for Firefox content script.
// Tracks press target and drag state so non-draggable drag fallback NEVER fires stray clicks on the drop target,
// reports actual HTML5 drop acceptance (dragover default-prevented), and checks edit/execCommand outcomes.

export type PointerPayload = {
  readonly kind: "move" | "down" | "up" | "wheel"
  readonly x: number
  readonly y: number
  readonly screenX?: number
  readonly screenY?: number
  readonly button?: string
  readonly clickCount?: number
  readonly modifiers?: number
  readonly deltaX?: number
  readonly deltaY?: number
  readonly suppressClick?: boolean
}

export type KeyPayload = {
  readonly down: boolean
  readonly key: string
  readonly code?: string
  readonly text?: string
  readonly modifiers?: number
}

export type DragPayload = {
  readonly fromX: number
  readonly fromY: number
  readonly toX: number
  readonly toY: number
  readonly frameScreenX?: number
  readonly frameScreenY?: number
  readonly steps?: Array<{ readonly x: number; readonly y: number }>
  readonly modifiers?: number
}

export type InputOutcome = {
  readonly ok: boolean
  readonly code?: string
  readonly reason?: string
}

let lastHoverEl: Element | null = null
let lastClientX: number | null = null
let lastClientY: number | null = null
let buttonsMask = 0
let pressedTarget: Element | null = null
let pressedButton: number | null = null
let dragging = false
let selectAllTarget: HTMLInputElement | HTMLTextAreaElement | null = null

/** Text-entry `<input>` types edited through the unified native value setter + post-write verification pipeline. */
const TEXT_INPUT_TYPES = new Set(["text", "search", "url", "tel", "password", "email", "number"])

function modFlags(bits?: number) {
  const b = bits || 0
  return {
    altKey: (b & 1) !== 0,
    ctrlKey: (b & 2) !== 0,
    metaKey: (b & 4) !== 0,
    shiftKey: (b & 8) !== 0,
  }
}

function buttonIndex(name?: string): number {
  switch (name) {
    case "left":
      return 0
    case "middle":
      return 1
    case "right":
      return 2
    case "back":
      return 3
    case "forward":
      return 4
    default:
      return 0
  }
}

function buttonBit(name?: string): number {
  switch (name) {
    case "left":
      return 1
    case "right":
      return 2
    case "middle":
      return 4
    case "back":
      return 8
    case "forward":
      return 16
    default:
      return 0
  }
}

function isInstance<T>(value: unknown, ctor: (new (...args: never[]) => T) | undefined): value is T {
  return typeof ctor === "function" && value instanceof ctor
}

function focusableAncestor(el: Element | null): HTMLElement | null {
  let cur: Element | null = el
  while (cur && cur.nodeType === 1) {
    const html = cur as HTMLElement
    if (
      isInstance(cur, globalThis.HTMLInputElement) ||
      isInstance(cur, globalThis.HTMLTextAreaElement) ||
      isInstance(cur, globalThis.HTMLSelectElement) ||
      isInstance(cur, globalThis.HTMLButtonElement) ||
      isInstance(cur, globalThis.HTMLAnchorElement) ||
      html.isContentEditable ||
      html.tabIndex >= 0
    ) {
      return html
    }
    cur = cur.parentElement
  }
  return null
}

function hitElement(x: number, y: number): Element | null {
  return document.elementFromPoint(x, y) || document.body || document.documentElement
}

export function deepActiveElement(): Element | null {
  let el: Element | null = document.activeElement
  const seen = new Set<Element>()
  while (el && !seen.has(el)) {
    seen.add(el)
    const next = (el as Element & { shadowRoot?: ShadowRoot | null }).shadowRoot?.activeElement ?? null
    if (!next) break
    el = next
  }
  return el || document.body || document.documentElement
}

function isTextInput(target: Element | null): target is HTMLInputElement | HTMLTextAreaElement {
  if (!target) return false
  if (isInstance(target, globalThis.HTMLTextAreaElement)) {
    return !target.disabled && !target.readOnly
  }
  if (isInstance(target, globalThis.HTMLInputElement)) {
    if (target.disabled || target.readOnly) return false
    const t = (target.type || "text").toLowerCase()
    return TEXT_INPUT_TYPES.has(t)
  }
  return false
}

function isEditableElement(target: Element | null): target is HTMLElement {
  if (!target) return false
  if (isTextInput(target)) return true
  if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
    return false
  }
  return Boolean((target as HTMLElement).isContentEditable)
}

function selectionRange(
  target: HTMLInputElement | HTMLTextAreaElement,
  prev: string,
): { start: number; end: number; hasSelection: boolean } {
  try {
    const start = target.selectionStart
    const end = target.selectionEnd
    if (
      typeof start === "number" &&
      typeof end === "number" &&
      Number.isInteger(start) &&
      Number.isInteger(end) &&
      start >= 0 &&
      end >= start
    ) {
      return { start: Math.min(start, prev.length), end: Math.min(end, prev.length), hasSelection: true }
    }
  } catch {}
  return selectAllTarget === target
    ? { start: 0, end: prev.length, hasSelection: false }
    : { start: prev.length, end: prev.length, hasSelection: false }
}

function setNativeControlValue(target: HTMLInputElement | HTMLTextAreaElement, nextValue: string) {
  const proto = isInstance(target, globalThis.HTMLTextAreaElement)
    ? globalThis.HTMLTextAreaElement?.prototype
    : globalThis.HTMLInputElement?.prototype
  const setter = proto ? Object.getOwnPropertyDescriptor(proto, "value")?.set : undefined
  if (typeof setter === "function") {
    setter.call(target, nextValue)
  } else {
    target.value = nextValue
  }
}

// Script-set values bypass maxlength, so trim insertions the way user typing is trimmed.
function clampToMaxLength(target: HTMLInputElement | HTMLTextAreaElement, text: string, keptLength: number): string {
  const max = target.maxLength
  if (typeof max !== "number" || !Number.isFinite(max) || max < 0) return text
  const room = max - keptLength
  if (room <= 0) return ""
  if (text.length <= room) return text
  let cut = text.slice(0, room)
  const last = cut.charCodeAt(cut.length - 1)
  if (last >= 0xd800 && last <= 0xdbff) cut = cut.slice(0, -1)
  return cut
}

function applyTextControlEdit(
  target: HTMLInputElement | HTMLTextAreaElement,
  inputType: string,
  data: string | null,
  plan: (prev: string, start: number, end: number) => { rangeStart: number; rangeEnd: number; replacement: string },
): InputOutcome {
  if (!isTextInput(target)) {
    return { ok: false, code: "unsupported", reason: "control does not support synthetic text editing" }
  }
  const bi = new InputEvent("beforeinput", {
    ...(data !== null ? { data } : {}),
    inputType,
    bubbles: true,
    cancelable: true,
    composed: true,
  })
  if (!target.dispatchEvent(bi)) {
    return { ok: false, code: "refused", reason: `${inputType} cancelled by beforeinput` }
  }
  if (!isTextInput(target)) {
    selectAllTarget = null
    return { ok: false, code: "refused", reason: `${inputType} blocked because control became non-editable` }
  }
  const prev = target.value ?? ""
  const { start, end, hasSelection } = selectionRange(target, prev)
  selectAllTarget = null
  const { rangeStart, rangeEnd, replacement } = plan(prev, start, end)
  const nextValue = prev.slice(0, rangeStart) + replacement + prev.slice(rangeEnd)
  if (nextValue === prev) {
    if (hasSelection && end > start) {
      const caret = rangeStart + replacement.length
      try {
        target.setSelectionRange?.(caret, caret)
      } catch {}
    }
    return { ok: true }
  }
  try {
    setNativeControlValue(target, nextValue)
  } catch {
    return { ok: false, code: "unsupported", reason: `control rejected ${inputType}` }
  }
  if (target.value !== nextValue) {
    // Browser sanitized, truncated, or rejected the mutation: revert to prev and fail honestly.
    try {
      setNativeControlValue(target, prev)
    } catch {}
    return { ok: false, code: "unsupported", reason: `control value did not match intended ${inputType}` }
  }
  if (hasSelection) {
    const caret = rangeStart + replacement.length
    try {
      target.setSelectionRange?.(caret, caret)
    } catch {}
  }
  target.dispatchEvent(
    new InputEvent("input", {
      ...(data !== null ? { data } : {}),
      inputType,
      bubbles: true,
      composed: true,
    }),
  )
  return { ok: true }
}

function scrollNearest(el: Element | null, dx: number, dy: number) {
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

function chromeOffsetFor(win: Partial<Window>): { readonly dx: number; readonly dy: number } {
  const outerW = Number(win.outerWidth) || 0
  const innerW = Number(win.innerWidth) || 0
  const outerH = Number(win.outerHeight) || 0
  const innerH = Number(win.innerHeight) || 0
  const chromeX = Math.max(0, (outerW - innerW) / 2)
  const chromeY = Math.max(0, outerH - innerH - chromeX)
  return { dx: Math.round(chromeX), dy: Math.round(chromeY) }
}

export function viewportScreenOrigin(): { readonly x: number; readonly y: number } {
  if (typeof window === "undefined") return { x: 0, y: 0 }
  const chrome = chromeOffsetFor(window)
  return {
    x: Math.round((Number(window.screenX) || 0) + chrome.dx),
    y: Math.round((Number(window.screenY) || 0) + chrome.dy),
  }
}

function screenCoordsFor(
  x: number,
  y: number,
  explicitX?: number,
  explicitY?: number,
): { readonly screenX: number; readonly screenY: number } {
  if (
    typeof explicitX === "number" &&
    Number.isFinite(explicitX) &&
    typeof explicitY === "number" &&
    Number.isFinite(explicitY)
  ) {
    return { screenX: Math.round(explicitX), screenY: Math.round(explicitY) }
  }
  let cur: Window = window
  let offsetX = 0
  let offsetY = 0
  let reachedTop = true
  for (let depth = 0; depth < 16; depth++) {
    let parent: Window | null = null
    try {
      parent = cur.parent ?? null
    } catch {
      reachedTop = false
      break
    }
    if (!parent || parent === cur) break
    try {
      const frameEl = cur.frameElement as (Element & { clientLeft?: number; clientTop?: number }) | null
      if (!frameEl || typeof frameEl.getBoundingClientRect !== "function") {
        reachedTop = false
        break
      }
      const rect = frameEl.getBoundingClientRect()
      const parentCs = typeof parent.getComputedStyle === "function" ? parent.getComputedStyle(frameEl) : null
      const borderLeft = parentCs ? parseFloat(parentCs.borderLeftWidth) || 0 : frameEl.clientLeft || 0
      const borderTop = parentCs ? parseFloat(parentCs.borderTopWidth) || 0 : frameEl.clientTop || 0
      const padLeft = parentCs ? parseFloat(parentCs.paddingLeft) || 0 : 0
      const padTop = parentCs ? parseFloat(parentCs.paddingTop) || 0 : 0
      offsetX += rect.left + borderLeft + padLeft
      offsetY += rect.top + borderTop + padTop
      // Confirm parent viewport metrics are readable (same-origin check).
      void parent.innerWidth
      cur = parent
    } catch {
      reachedTop = false
      break
    }
  }
  if (!reachedTop) {
    // Cross-origin frame without driver-supplied screen coords: never subtract iframe inner size from top outer size.
    return {
      screenX: Math.round((Number(window.screenX) || 0) + offsetX + x),
      screenY: Math.round((Number(window.screenY) || 0) + offsetY + y),
    }
  }
  const chrome = chromeOffsetFor(cur)
  return {
    screenX: Math.round((Number(cur.screenX) || 0) + chrome.dx + offsetX + x),
    screenY: Math.round((Number(cur.screenY) || 0) + chrome.dy + offsetY + y),
  }
}

export function markValueInputSelected(target: Element | null) {
  selectAllTarget = isTextInput(target) && !selectionRange(target, target.value ?? "").hasSelection ? target : null
}

export function clearSelectAllTarget() {
  selectAllTarget = null
}

export function resetInputState() {
  lastHoverEl = null
  lastClientX = null
  lastClientY = null
  buttonsMask = 0
  pressedTarget = null
  pressedButton = null
  dragging = false
  selectAllTarget = null
}

export function handlePointer(p: PointerPayload): { ok: true } | { iframe: null } {
  const el = hitElement(p.x, p.y)
  if (!el) return { iframe: null }
  const mods = modFlags(p.modifiers)
  const { screenX, screenY } = screenCoordsFor(p.x, p.y, p.screenX, p.screenY)
  const base = {
    bubbles: true,
    cancelable: true,
    composed: true,
    view: window,
    clientX: p.x,
    clientY: p.y,
    screenX,
    screenY,
    ...mods,
  }

  if (p.kind === "move") {
    const movementX = lastClientX === null ? 0 : Math.round(p.x - lastClientX)
    const movementY = lastClientY === null ? 0 : Math.round(p.y - lastClientY)
    lastClientX = p.x
    lastClientY = p.y
    const pressure = buttonsMask ? 0.5 : 0
    const hoverPtr = { ...base, pointerId: 1, pointerType: "mouse", isPrimary: true, button: -1, buttons: buttonsMask, pressure }
    if (lastHoverEl && lastHoverEl !== el) {
      try {
        lastHoverEl.dispatchEvent(new PointerEvent("pointerout", hoverPtr))
        lastHoverEl.dispatchEvent(new MouseEvent("mouseout", { ...base, buttons: buttonsMask }))
        lastHoverEl.dispatchEvent(new PointerEvent("pointerleave", { ...hoverPtr, bubbles: false }))
        lastHoverEl.dispatchEvent(new MouseEvent("mouseleave", { ...base, bubbles: false, buttons: buttonsMask }))
      } catch {}
    }
    if (el !== lastHoverEl) {
      el.dispatchEvent(new PointerEvent("pointerover", hoverPtr))
      el.dispatchEvent(new MouseEvent("mouseover", { ...base, buttons: buttonsMask }))
      el.dispatchEvent(new PointerEvent("pointerenter", { ...hoverPtr, bubbles: false }))
      el.dispatchEvent(new MouseEvent("mouseenter", { ...base, bubbles: false, buttons: buttonsMask }))
      lastHoverEl = el
    }
    el.dispatchEvent(new PointerEvent("pointermove", { ...hoverPtr, movementX, movementY }))
    el.dispatchEvent(new MouseEvent("mousemove", { ...base, buttons: buttonsMask, movementX, movementY }))
    return { ok: true }
  }

  if (p.kind === "down") {
    selectAllTarget = null
    const btn = buttonIndex(p.button)
    buttonsMask |= buttonBit(p.button)
    pressedTarget = el
    pressedButton = btn
    const detail = p.clickCount || 1
    el.dispatchEvent(new PointerEvent("pointerdown", { ...base, pointerId: 1, pointerType: "mouse", isPrimary: true, button: btn, buttons: buttonsMask, pressure: 0.5 }))
    const md = new MouseEvent("mousedown", { ...base, button: btn, buttons: buttonsMask, detail })
    if (el.dispatchEvent(md)) {
      const focusTarget = focusableAncestor(el)
      if (focusTarget && typeof focusTarget.focus === "function") {
        try {
          focusTarget.focus({ preventScroll: true })
        } catch {}
      }
    }
    return { ok: true }
  }

  if (p.kind === "up") {
    const btn = buttonIndex(p.button)
    buttonsMask &= ~buttonBit(p.button)
    const detail = p.clickCount || 1
    const samePress = pressedTarget === el && pressedButton === btn
    pressedTarget = null
    pressedButton = null
    el.dispatchEvent(new PointerEvent("pointerup", { ...base, pointerId: 1, pointerType: "mouse", isPrimary: true, button: btn, buttons: buttonsMask, pressure: 0 }))
    el.dispatchEvent(new MouseEvent("mouseup", { ...base, button: btn, buttons: buttonsMask, detail }))
    if (btn === 0) {
      // Only dispatch click when release lands on the pressed target and not during a drag sequence.
      if (!dragging && !p.suppressClick && samePress) {
        el.dispatchEvent(new MouseEvent("click", { ...base, button: 0, buttons: buttonsMask, detail }))
        if (detail === 2) {
          el.dispatchEvent(new MouseEvent("dblclick", { ...base, button: 0, buttons: buttonsMask, detail: 2 }))
        }
      }
    } else if (btn === 2 && !dragging && !p.suppressClick) {
      el.dispatchEvent(new MouseEvent("contextmenu", { ...base, button: 2, buttons: buttonsMask }))
    }
    return { ok: true }
  }

  if (p.kind === "wheel") {
    const we = new WheelEvent("wheel", { ...base, deltaX: p.deltaX || 0, deltaY: p.deltaY || 0, deltaMode: 0 })
    if (el.dispatchEvent(we)) scrollNearest(el, p.deltaX || 0, p.deltaY || 0)
    return { ok: true }
  }
  return { ok: true }
}

// Gecko DOM_VK_* values for US-layout punctuation (IntlBackslash is omitted because Gecko derives it from the layout).
const PUNCTUATION_KEY_CODES = new Map<string, number>([
  ["Backquote", 192],
  ["Minus", 173],
  ["Equal", 61],
  ["BracketLeft", 219],
  ["BracketRight", 221],
  ["Backslash", 220],
  ["Semicolon", 59],
  ["Quote", 222],
  ["Comma", 188],
  ["Period", 190],
  ["Slash", 191],
])

function keyCodeFor(key: string, code?: string): number {
  if (code) {
    if (/^Digit[0-9]$/.test(code)) return code.charCodeAt(5)
    const punct = PUNCTUATION_KEY_CODES.get(code)
    if (punct !== undefined) return punct
  }
  switch (key) {
    case "Enter":
      return 13
    case "Tab":
      return 9
    case "Backspace":
      return 8
    case "Escape":
      return 27
    case "ArrowLeft":
      return 37
    case "ArrowUp":
      return 38
    case "ArrowRight":
      return 39
    case "ArrowDown":
      return 40
    case "Delete":
      return 46
    case " ":
      return 32
    default:
      return key && key.length === 1 ? key.toUpperCase().charCodeAt(0) : 0
  }
}

export function insertIntoEditable(target: Element | null, text: string): InputOutcome {
  if (selectAllTarget && selectAllTarget !== target) {
    selectAllTarget = null
  }
  if (!isEditableElement(target)) {
    return { ok: false, code: "unsupported", reason: "focused element is not editable" }
  }
  if (isTextInput(target)) {
    return applyTextControlEdit(target, "insertText", text, (prev, start, end) => ({
      rangeStart: start,
      rangeEnd: end,
      replacement: clampToMaxLength(target, text, prev.length - (end - start)),
    }))
  }
  const bi = new InputEvent("beforeinput", { data: text, inputType: "insertText", bubbles: true, cancelable: true, composed: true })
  if (!target.dispatchEvent(bi)) {
    return { ok: false, code: "refused", reason: "text insertion cancelled by beforeinput" }
  }
  if (typeof document.execCommand !== "function") {
    return { ok: false, code: "unsupported", reason: "contentEditable insertText unavailable" }
  }
  try {
    const applied = document.execCommand("insertText", false, text)
    if (!applied) {
      return { ok: false, code: "unsupported", reason: "contentEditable insertText returned false" }
    }
    return { ok: true }
  } catch (err) {
    return { ok: false, code: "unsupported", reason: `contentEditable insertText failed: ${String(err)}` }
  }
}

function breakContentEditable(target: HTMLElement, inputType: "insertParagraph" | "insertLineBreak"): InputOutcome {
  const bi = new InputEvent("beforeinput", { inputType, bubbles: true, cancelable: true, composed: true })
  if (!target.dispatchEvent(bi)) {
    return { ok: false, code: "refused", reason: "line break cancelled by beforeinput" }
  }
  try {
    if (typeof document.execCommand !== "function" || !document.execCommand(inputType, false)) {
      return { ok: false, code: "unsupported", reason: `contentEditable ${inputType} failed` }
    }
  } catch (err) {
    return { ok: false, code: "unsupported", reason: `contentEditable ${inputType} failed: ${String(err)}` }
  }
  return { ok: true }
}

export function handleKey(k: KeyPayload): InputOutcome {
  const target = deepActiveElement()
  if (!target) return { ok: true }
  if (selectAllTarget && selectAllTarget !== target) {
    selectAllTarget = null
  }
  const mods = modFlags(k.modifiers)
  const kc = keyCodeFor(k.key, k.code)
  const init = {
    key: k.key,
    code: k.code || "",
    keyCode: kc,
    which: kc,
    bubbles: true,
    cancelable: true,
    composed: true,
    ...mods,
  }
  if (!k.down) {
    target.dispatchEvent(new KeyboardEvent("keyup", init))
    return { ok: true }
  }
  if (!target.dispatchEvent(new KeyboardEvent("keydown", init))) return { ok: true }

  if (k.key === "Tab") {
    selectAllTarget = null
    return { ok: false, code: "unsupported", reason: "Tab focus traversal requires native browser input" }
  }

  if ((mods.metaKey || mods.ctrlKey) && (k.key === "a" || k.key === "A")) {
    if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
      if (!isTextInput(target)) {
        return { ok: false, code: "unsupported", reason: "control does not support text selection" }
      }
      if (typeof target.select === "function") {
        try {
          target.select()
        } catch {}
      }
      selectAllTarget = selectionRange(target, target.value ?? "").hasSelection ? null : target
      return { ok: true }
    } else if ((target as HTMLElement).isContentEditable) {
      const range = document.createRange()
      range.selectNodeContents(target)
      const sel = window.getSelection()
      if (sel) {
        sel.removeAllRanges()
        sel.addRange(range)
      }
    }
    return { ok: true }
  }

  if (k.key === "Backspace") {
    if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
      if (target.disabled || target.readOnly) {
        return { ok: false, code: "unsupported", reason: "control is disabled or read-only" }
      }
      return applyTextControlEdit(target, "deleteContentBackward", null, (_prev, start, end) => ({
        rangeStart: end > start ? start : Math.max(0, start - 1),
        rangeEnd: end,
        replacement: "",
      }))
    } else if ((target as HTMLElement).isContentEditable) {
      try {
        if (typeof document.execCommand !== "function" || !document.execCommand("delete", false)) {
          return { ok: false, code: "unsupported", reason: "contentEditable delete failed" }
        }
      } catch (err) {
        return { ok: false, code: "unsupported", reason: `contentEditable delete failed: ${String(err)}` }
      }
    }
    return { ok: true }
  }

  if (k.key === "Delete") {
    if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
      if (target.disabled || target.readOnly) {
        return { ok: false, code: "unsupported", reason: "control is disabled or read-only" }
      }
      return applyTextControlEdit(target, "deleteContentForward", null, (prev, start, end) => ({
        rangeStart: start,
        rangeEnd: end > start ? end : Math.min(prev.length, start + 1),
        replacement: "",
      }))
    } else if ((target as HTMLElement).isContentEditable) {
      try {
        if (typeof document.execCommand !== "function" || !document.execCommand("forwardDelete", false)) {
          return { ok: false, code: "unsupported", reason: "contentEditable forwardDelete failed" }
        }
      } catch (err) {
        return { ok: false, code: "unsupported", reason: `contentEditable forwardDelete failed: ${String(err)}` }
      }
    }
    return { ok: true }
  }

  if (k.key === "Enter") {
    selectAllTarget = null
    if (isInstance(target, globalThis.HTMLButtonElement) || isInstance(target, globalThis.HTMLAnchorElement)) {
      target.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, composed: true, view: window, detail: 1, ...mods }))
    } else if (isInstance(target, globalThis.HTMLTextAreaElement)) {
      return insertIntoEditable(target, "\n")
    } else if (isEditableElement(target) && !isTextInput(target)) {
      return breakContentEditable(target, mods.shiftKey ? "insertLineBreak" : "insertParagraph")
    } else if (isInstance(target, globalThis.HTMLInputElement) && target.form) {
      try {
        target.form.requestSubmit()
      } catch {}
    }
    return { ok: true }
  }

  if (
    k.key === "ArrowLeft" ||
    k.key === "ArrowRight" ||
    k.key === "ArrowUp" ||
    k.key === "ArrowDown" ||
    k.key === "Home" ||
    k.key === "End" ||
    k.key === "Escape"
  ) {
    selectAllTarget = null
  }

  if (k.text && k.text.length > 0 && !mods.ctrlKey && !mods.metaKey && !mods.altKey) {
    if (isEditableElement(target)) {
      return insertIntoEditable(target, k.text)
    }
    if (isInstance(target, globalThis.HTMLTextAreaElement)) {
      return { ok: false, code: "unsupported", reason: "control is disabled or read-only" }
    }
    if (isInstance(target, globalThis.HTMLInputElement)) {
      const t = (target.type || "text").toLowerCase()
      if (target.disabled || target.readOnly || TEXT_INPUT_TYPES.has(t)) {
        return { ok: false, code: "unsupported", reason: "control is disabled or read-only" }
      }
      if (t !== "button" && t !== "submit" && t !== "reset" && t !== "checkbox" && t !== "radio" && t !== "image") {
        return { ok: false, code: "unsupported", reason: "control does not support synthetic text editing" }
      }
    }
  }
  return { ok: true }
}

export function handleDrag(d: DragPayload): { readonly outcome: "dropped" | "not_draggable" | "cancelled" | "not_accepted" } {
  const src = hitElement(d.fromX, d.fromY)
  const dst = hitElement(d.toX, d.toY)
  if (!src) return { outcome: "not_draggable" }
  let draggable: Element | null = src
  while (draggable && draggable !== document.documentElement && !(draggable as HTMLElement).draggable) {
    draggable = draggable.parentElement
  }
  if (!draggable || !(draggable as HTMLElement).draggable) {
    const hasFrameOrigin =
      typeof d.frameScreenX === "number" &&
      Number.isFinite(d.frameScreenX) &&
      typeof d.frameScreenY === "number" &&
      Number.isFinite(d.frameScreenY)
    const pt = (x: number, y: number) =>
      hasFrameOrigin ? { x, y, screenX: d.frameScreenX! + x, screenY: d.frameScreenY! + y } : { x, y }
    dragging = true
    try {
      handlePointer({ kind: "move", ...pt(d.fromX, d.fromY), modifiers: d.modifiers })
      handlePointer({ kind: "down", ...pt(d.fromX, d.fromY), button: "left", clickCount: 1, modifiers: d.modifiers })
      for (const s of d.steps || []) handlePointer({ kind: "move", ...pt(s.x, s.y), modifiers: d.modifiers })
      handlePointer({ kind: "move", ...pt(d.toX, d.toY), modifiers: d.modifiers })
      handlePointer({ kind: "up", ...pt(d.toX, d.toY), button: "left", clickCount: 1, modifiers: d.modifiers, suppressClick: true })
    } finally {
      dragging = false
    }
    return { outcome: "not_draggable" }
  }

  const dt = new DataTransfer()
  const mods = modFlags(d.modifiers)
  const ev = (type: string, x: number, y: number) =>
    new DragEvent(type, { bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, dataTransfer: dt, ...mods })

  // If dragstart is cancelled via preventDefault(), drag never starts.
  const startNotPrevented = draggable.dispatchEvent(ev("dragstart", d.fromX, d.fromY))
  if (!startNotPrevented) {
    return { outcome: "cancelled" }
  }

  let dropAccepted = false
  if (dst) {
    dst.dispatchEvent(ev("dragenter", d.toX, d.toY))
    // Per HTML5 DnD spec, a drop target accepts drops by calling preventDefault() on `dragover` (dispatchEvent === false).
    const dragoverNotPrevented = dst.dispatchEvent(ev("dragover", d.toX, d.toY))
    dropAccepted = !dragoverNotPrevented
    if (dropAccepted) {
      dst.dispatchEvent(ev("drop", d.toX, d.toY))
    }
  }
  draggable.dispatchEvent(ev("dragend", d.toX, d.toY))
  return { outcome: dropAccepted ? "dropped" : "not_accepted" }
}