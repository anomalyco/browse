// Honest synthetic pointer, keyboard, editable text insertion, and drag input helpers for Firefox content script.
// Tracks press target and drag state so non-draggable drag fallback NEVER fires stray clicks on the drop target,
// reports actual HTML5 drop acceptance (dragover default-prevented), and checks edit/execCommand outcomes.

export type PointerPayload = {
  readonly kind: "move" | "down" | "up" | "wheel"
  readonly x: number
  readonly y: number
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
  readonly steps?: Array<{ readonly x: number; readonly y: number }>
  readonly modifiers?: number
}

export type InputOutcome = {
  readonly ok: boolean
  readonly code?: string
  readonly reason?: string
}

let lastHoverEl: Element | null = null
let buttonsMask = 0
let pressedTarget: Element | null = null
let pressedButton: number | null = null
let dragging = false

/** Per HTML Living Standard, only these `<input>` types support Selection API (`selectionStart`/`selectionEnd`/`setRangeText`)
 *  and plain un-sanitized string editing. Controls like `email`, `number`, `date`, `time`, `month`, `week`,
 *  `datetime-local`, `range`, `color`, `file`, etc. are explicitly rejected rather than silently sanitized. */
const SELECTION_TEXT_INPUT_TYPES = new Set(["text", "search", "url", "tel", "password"])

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

function isSelectionTextInput(target: Element | null): target is HTMLInputElement | HTMLTextAreaElement {
  if (!target) return false
  if (isInstance(target, globalThis.HTMLInputElement)) {
    if (target.disabled || target.readOnly) return false
    const t = (target.type || "text").toLowerCase()
    return SELECTION_TEXT_INPUT_TYPES.has(t)
  }
  if (isInstance(target, globalThis.HTMLTextAreaElement)) {
    return !target.disabled && !target.readOnly
  }
  return false
}

function isEditableElement(target: Element | null): target is HTMLElement {
  if (!target) return false
  if (isSelectionTextInput(target)) return true
  if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
    return false
  }
  return Boolean((target as HTMLElement).isContentEditable)
}

function applyTextControlEdit(
  target: HTMLInputElement | HTMLTextAreaElement,
  inputType: string,
  data: string | null,
  plan: (prev: string, start: number, end: number) => { rangeStart: number; rangeEnd: number; replacement: string },
): InputOutcome {
  if (!isSelectionTextInput(target)) {
    return { ok: false, code: "unsupported", reason: "control does not support synthetic text editing" }
  }
  let start: number | null
  let end: number | null
  try {
    start = target.selectionStart
    end = target.selectionEnd
  } catch {
    return { ok: false, code: "unsupported", reason: "control does not expose text selection range" }
  }
  if (
    typeof start !== "number" ||
    typeof end !== "number" ||
    !Number.isInteger(start) ||
    !Number.isInteger(end) ||
    start < 0 ||
    end < start ||
    typeof target.setRangeText !== "function"
  ) {
    return { ok: false, code: "unsupported", reason: "control does not support text selection editing" }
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
  const prev = target.value ?? ""
  const clampedStart = Math.min(start, prev.length)
  const clampedEnd = Math.min(end, prev.length)
  const { rangeStart, rangeEnd, replacement } = plan(prev, clampedStart, clampedEnd)
  const expected = prev.slice(0, rangeStart) + replacement + prev.slice(rangeEnd)
  if (rangeStart !== rangeEnd || replacement.length > 0) {
    try {
      target.setRangeText(replacement, rangeStart, rangeEnd, "end")
    } catch {
      return { ok: false, code: "unsupported", reason: `control rejected ${inputType}` }
    }
    if (target.value !== expected) {
      // Browser sanitized, truncated, or rejected the mutation: revert and fail honestly.
      try {
        target.value = prev
      } catch {}
      return { ok: false, code: "unsupported", reason: `control value did not match intended ${inputType}` }
    }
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

export function resetInputState() {
  lastHoverEl = null
  buttonsMask = 0
  pressedTarget = null
  pressedButton = null
  dragging = false
}

export function handlePointer(p: PointerPayload): { ok: true } | { iframe: null } {
  const el = hitElement(p.x, p.y)
  if (!el) return { iframe: null }
  const mods = modFlags(p.modifiers)
  const screenX = (window.screenX || 0) + p.x
  const screenY = (window.screenY || 0) + p.y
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
    if (lastHoverEl && lastHoverEl !== el) {
      try {
        lastHoverEl.dispatchEvent(new PointerEvent("pointerout", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }))
        lastHoverEl.dispatchEvent(new MouseEvent("mouseout", { ...base, buttons: buttonsMask }))
        lastHoverEl.dispatchEvent(new PointerEvent("pointerleave", { ...base, bubbles: false, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }))
        lastHoverEl.dispatchEvent(new MouseEvent("mouseleave", { ...base, bubbles: false, buttons: buttonsMask }))
      } catch {}
    }
    if (el !== lastHoverEl) {
      el.dispatchEvent(new PointerEvent("pointerover", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }))
      el.dispatchEvent(new MouseEvent("mouseover", { ...base, buttons: buttonsMask }))
      el.dispatchEvent(new PointerEvent("pointerenter", { ...base, bubbles: false, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }))
      el.dispatchEvent(new MouseEvent("mouseenter", { ...base, bubbles: false, buttons: buttonsMask }))
      lastHoverEl = el
    }
    el.dispatchEvent(new PointerEvent("pointermove", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask, pressure: buttonsMask ? 0.5 : 0 }))
    el.dispatchEvent(new MouseEvent("mousemove", { ...base, buttons: buttonsMask }))
    return { ok: true }
  }

  if (p.kind === "down") {
    const btn = buttonIndex(p.button)
    buttonsMask |= buttonBit(p.button)
    pressedTarget = el
    pressedButton = btn
    const detail = p.clickCount || 1
    el.dispatchEvent(new PointerEvent("pointerdown", { ...base, pointerId: 1, pointerType: "mouse", button: btn, buttons: buttonsMask, pressure: 0.5 }))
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
    el.dispatchEvent(new PointerEvent("pointerup", { ...base, pointerId: 1, pointerType: "mouse", button: btn, buttons: buttonsMask, pressure: 0 }))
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

function keyCodeFor(key: string): number {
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
  if (!isEditableElement(target)) {
    return { ok: false, code: "unsupported", reason: "focused element is not editable" }
  }
  if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
    return applyTextControlEdit(target, "insertText", text, (_prev, start, end) => ({
      rangeStart: start,
      rangeEnd: end,
      replacement: text,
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

export function handleKey(k: KeyPayload): InputOutcome {
  const target = document.activeElement || document.body || document.documentElement
  if (!target) return { ok: true }
  const mods = modFlags(k.modifiers)
  const kc = keyCodeFor(k.key)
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
    return { ok: false, code: "unsupported", reason: "Tab focus traversal requires native browser input" }
  }

  if ((mods.metaKey || mods.ctrlKey) && (k.key === "a" || k.key === "A")) {
    if (isInstance(target, globalThis.HTMLInputElement) || isInstance(target, globalThis.HTMLTextAreaElement)) {
      if (!isSelectionTextInput(target)) {
        return { ok: false, code: "unsupported", reason: "control does not support text selection" }
      }
      target.select()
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
      if (target.disabled || target.readOnly) return { ok: true }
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
      if (target.disabled || target.readOnly) return { ok: true }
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
    if (isInstance(target, globalThis.HTMLButtonElement) || isInstance(target, globalThis.HTMLAnchorElement)) {
      target.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, composed: true, view: window, detail: 1, ...mods }))
    } else if (isInstance(target, globalThis.HTMLInputElement) && target.form) {
      try {
        target.form.requestSubmit()
      } catch {}
    } else if (isInstance(target, globalThis.HTMLTextAreaElement)) {
      return insertIntoEditable(target, "\n")
    }
    return { ok: true }
  }

  if (k.text && k.text.length > 0 && !mods.ctrlKey && !mods.metaKey && !mods.altKey && isEditableElement(target)) {
    return insertIntoEditable(target, k.text)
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
    dragging = true
    try {
      handlePointer({ kind: "move", x: d.fromX, y: d.fromY, modifiers: d.modifiers })
      handlePointer({ kind: "down", x: d.fromX, y: d.fromY, button: "left", clickCount: 1, modifiers: d.modifiers })
      for (const s of d.steps || []) handlePointer({ kind: "move", x: s.x, y: s.y, modifiers: d.modifiers })
      handlePointer({ kind: "move", x: d.toX, y: d.toY, modifiers: d.modifiers })
      handlePointer({ kind: "up", x: d.toX, y: d.toY, button: "left", clickCount: 1, modifiers: d.modifiers, suppressClick: true })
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