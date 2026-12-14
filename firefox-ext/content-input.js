// JS-dispatched pointer, keyboard, editable text insertion, and drag input helpers for content.js.
(() => {
  const GUARD = Symbol.for("__browse_ffext_input_v1");
  if (globalThis[GUARD]) return;
  globalThis[GUARD] = true;

  let lastHoverEl = null;
  let buttonsMask = 0;

  function modFlags(bits) {
    const b = bits || 0;
    return { altKey: (b & 1) !== 0, ctrlKey: (b & 2) !== 0, metaKey: (b & 4) !== 0, shiftKey: (b & 8) !== 0 };
  }

  function buttonIndex(name) {
    switch (name) {
      case "left": return 0;
      case "middle": return 1;
      case "right": return 2;
      case "back": return 3;
      case "forward": return 4;
      default: return 0;
    }
  }

  function buttonBit(name) {
    switch (name) {
      case "left": return 1;
      case "right": return 2;
      case "middle": return 4;
      case "back": return 8;
      case "forward": return 16;
      default: return 0;
    }
  }

  function focusableAncestor(el) {
    let cur = el;
    while (cur && cur.nodeType === 1) {
      if (
        cur instanceof HTMLInputElement ||
        cur instanceof HTMLTextAreaElement ||
        cur instanceof HTMLSelectElement ||
        cur instanceof HTMLButtonElement ||
        cur instanceof HTMLAnchorElement ||
        cur.isContentEditable ||
        cur.tabIndex >= 0
      ) {
        return cur;
      }
      cur = cur.parentElement;
    }
    return null;
  }

  function hitElement(x, y) {
    return document.elementFromPoint(x, y) || document.body || document.documentElement;
  }

  function scrollNearest(el, dx, dy) {
    let cur = el;
    while (cur && cur !== document.body && cur !== document.documentElement) {
      const style = getComputedStyle(cur);
      const canY = dy !== 0 && (style.overflowY === "auto" || style.overflowY === "scroll") && cur.scrollHeight > cur.clientHeight;
      const canX = dx !== 0 && (style.overflowX === "auto" || style.overflowX === "scroll") && cur.scrollWidth > cur.clientWidth;
      if (canX || canY) {
        cur.scrollBy(dx, dy);
        return;
      }
      cur = cur.parentElement;
    }
    window.scrollBy(dx, dy);
  }

  function handlePointer(p) {
    const el = hitElement(p.x, p.y);
    if (!el) return { iframe: null };
    const mods = modFlags(p.modifiers);
    const screenX = (window.screenX || 0) + p.x;
    const screenY = (window.screenY || 0) + p.y;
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
    };

    if (p.kind === "move") {
      if (lastHoverEl && lastHoverEl !== el) {
        try {
          lastHoverEl.dispatchEvent(new PointerEvent("pointerout", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }));
          lastHoverEl.dispatchEvent(new MouseEvent("mouseout", { ...base, buttons: buttonsMask }));
          lastHoverEl.dispatchEvent(new PointerEvent("pointerleave", { ...base, bubbles: false, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }));
          lastHoverEl.dispatchEvent(new MouseEvent("mouseleave", { ...base, bubbles: false, buttons: buttonsMask }));
        } catch {}
      }
      if (el !== lastHoverEl) {
        el.dispatchEvent(new PointerEvent("pointerover", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }));
        el.dispatchEvent(new MouseEvent("mouseover", { ...base, buttons: buttonsMask }));
        el.dispatchEvent(new PointerEvent("pointerenter", { ...base, bubbles: false, pointerId: 1, pointerType: "mouse", buttons: buttonsMask }));
        el.dispatchEvent(new MouseEvent("mouseenter", { ...base, bubbles: false, buttons: buttonsMask }));
        lastHoverEl = el;
      }
      el.dispatchEvent(new PointerEvent("pointermove", { ...base, pointerId: 1, pointerType: "mouse", buttons: buttonsMask, pressure: buttonsMask ? 0.5 : 0 }));
      el.dispatchEvent(new MouseEvent("mousemove", { ...base, buttons: buttonsMask }));
      return { ok: true };
    }

    if (p.kind === "down") {
      const btn = buttonIndex(p.button);
      buttonsMask |= buttonBit(p.button);
      const detail = p.clickCount || 1;
      el.dispatchEvent(new PointerEvent("pointerdown", { ...base, pointerId: 1, pointerType: "mouse", button: btn, buttons: buttonsMask, pressure: 0.5 }));
      const md = new MouseEvent("mousedown", { ...base, button: btn, buttons: buttonsMask, detail });
      if (el.dispatchEvent(md)) {
        const focusTarget = focusableAncestor(el);
        if (focusTarget && typeof focusTarget.focus === "function") {
          try { focusTarget.focus({ preventScroll: true }); } catch {}
        }
      }
      return { ok: true };
    }

    if (p.kind === "up") {
      const btn = buttonIndex(p.button);
      buttonsMask &= ~buttonBit(p.button);
      const detail = p.clickCount || 1;
      el.dispatchEvent(new PointerEvent("pointerup", { ...base, pointerId: 1, pointerType: "mouse", button: btn, buttons: buttonsMask, pressure: 0 }));
      el.dispatchEvent(new MouseEvent("mouseup", { ...base, button: btn, buttons: buttonsMask, detail }));
      if (btn === 0) {
        el.dispatchEvent(new MouseEvent("click", { ...base, button: 0, buttons: buttonsMask, detail }));
        if (detail === 2) {
          el.dispatchEvent(new MouseEvent("dblclick", { ...base, button: 0, buttons: buttonsMask, detail: 2 }));
        }
      } else if (btn === 2) {
        el.dispatchEvent(new MouseEvent("contextmenu", { ...base, button: 2, buttons: buttonsMask }));
      }
      return { ok: true };
    }

    if (p.kind === "wheel") {
      const we = new WheelEvent("wheel", { ...base, deltaX: p.deltaX || 0, deltaY: p.deltaY || 0, deltaMode: 0 });
      if (el.dispatchEvent(we)) scrollNearest(el, p.deltaX || 0, p.deltaY || 0);
      return { ok: true };
    }
    return { ok: true };
  }

  function keyCodeFor(key) {
    switch (key) {
      case "Enter": return 13;
      case "Tab": return 9;
      case "Backspace": return 8;
      case "Escape": return 27;
      case "ArrowLeft": return 37;
      case "ArrowUp": return 38;
      case "ArrowRight": return 39;
      case "ArrowDown": return 40;
      case "Delete": return 46;
      case " ": return 32;
      default: return key && key.length === 1 ? key.toUpperCase().charCodeAt(0) : 0;
    }
  }

  function insertIntoEditable(target, text) {
    if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
      const bi = new InputEvent("beforeinput", { data: text, inputType: "insertText", bubbles: true, cancelable: true, composed: true });
      if (!target.dispatchEvent(bi)) return;
      let handled = false;
      try {
        const start = target.selectionStart;
        const end = target.selectionEnd;
        if (typeof start === "number" && typeof end === "number" && typeof target.setRangeText === "function") {
          target.setRangeText(text, start, end, "end");
          handled = true;
        }
      } catch {}
      if (!handled) target.value = (target.value || "") + text;
      target.dispatchEvent(new InputEvent("input", { data: text, inputType: "insertText", bubbles: true, composed: true }));
      return;
    }
    if (target && target.isContentEditable) {
      const bi = new InputEvent("beforeinput", { data: text, inputType: "insertText", bubbles: true, cancelable: true, composed: true });
      if (!target.dispatchEvent(bi)) return;
      try {
        document.execCommand("insertText", false, text);
      } catch {
        target.textContent = (target.textContent || "") + text;
        target.dispatchEvent(new InputEvent("input", { data: text, inputType: "insertText", bubbles: true, composed: true }));
      }
    }
  }

  function handleKey(k) {
    const target = document.activeElement || document.body || document.documentElement;
    if (!target) return { ok: true };
    const mods = modFlags(k.modifiers);
    const kc = keyCodeFor(k.key);
    const init = {
      key: k.key,
      code: k.code || "",
      keyCode: kc,
      which: kc,
      bubbles: true,
      cancelable: true,
      composed: true,
      ...mods,
    };
    if (!k.down) {
      target.dispatchEvent(new KeyboardEvent("keyup", init));
      return { ok: true };
    }
    if (!target.dispatchEvent(new KeyboardEvent("keydown", init))) return { ok: true };

    if ((mods.metaKey || mods.ctrlKey) && (k.key === "a" || k.key === "A")) {
      if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
        target.select();
      } else if (target.isContentEditable) {
        const range = document.createRange();
        range.selectNodeContents(target);
        const sel = window.getSelection();
        if (sel) { sel.removeAllRanges(); sel.addRange(range); }
      }
      return { ok: true };
    }

    if (k.key === "Backspace") {
      if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
        const bi = new InputEvent("beforeinput", { inputType: "deleteContentBackward", bubbles: true, cancelable: true, composed: true });
        if (target.dispatchEvent(bi)) {
          let handled = false;
          try {
            const start = target.selectionStart;
            const end = target.selectionEnd;
            if (typeof start === "number" && typeof end === "number" && typeof target.setRangeText === "function") {
              if (end > start) target.setRangeText("", start, end, "end");
              else if (start > 0) target.setRangeText("", start - 1, start, "end");
              handled = true;
            }
          } catch {}
          if (!handled) target.value = (target.value || "").slice(0, -1);
          target.dispatchEvent(new InputEvent("input", { inputType: "deleteContentBackward", bubbles: true, composed: true }));
        }
      } else if (target.isContentEditable) {
        try { document.execCommand("delete", false); } catch {}
      }
      return { ok: true };
    }

    if (k.key === "Delete") {
      if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
        const bi = new InputEvent("beforeinput", { inputType: "deleteContentForward", bubbles: true, cancelable: true, composed: true });
        if (target.dispatchEvent(bi)) {
          let handled = false;
          try {
            const start = target.selectionStart;
            const end = target.selectionEnd;
            if (typeof start === "number" && typeof end === "number" && typeof target.setRangeText === "function") {
              if (end > start) target.setRangeText("", start, end, "end");
              else if (start < target.value.length) target.setRangeText("", start, start + 1, "end");
              handled = true;
            }
          } catch {}
          if (!handled) target.value = "";
          target.dispatchEvent(new InputEvent("input", { inputType: "deleteContentForward", bubbles: true, composed: true }));
        }
      }
      return { ok: true };
    }

    if (k.key === "Enter") {
      if (target instanceof HTMLButtonElement || target instanceof HTMLAnchorElement) {
        target.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true, composed: true, view: window, detail: 1, ...mods }));
      } else if (target instanceof HTMLInputElement && target.form) {
        try { target.form.requestSubmit(); } catch {}
      } else if (target instanceof HTMLTextAreaElement) {
        insertIntoEditable(target, "\n");
      }
      return { ok: true };
    }

    if (k.text && k.text.length > 0 && !mods.ctrlKey && !mods.metaKey && !mods.altKey) {
      insertIntoEditable(target, k.text);
    }
    return { ok: true };
  }

  function handleDrag(d) {
    const src = hitElement(d.fromX, d.fromY);
    const dst = hitElement(d.toX, d.toY);
    if (!src) return { outcome: "not_draggable" };
    let draggable = src;
    while (draggable && draggable !== document.documentElement && !draggable.draggable) {
      draggable = draggable.parentElement;
    }
    if (!draggable || !draggable.draggable) {
      handlePointer({ kind: "move", x: d.fromX, y: d.fromY, modifiers: d.modifiers });
      handlePointer({ kind: "down", x: d.fromX, y: d.fromY, button: "left", clickCount: 1, modifiers: d.modifiers });
      for (const s of d.steps || []) handlePointer({ kind: "move", x: s.x, y: s.y, modifiers: d.modifiers });
      handlePointer({ kind: "move", x: d.toX, y: d.toY, modifiers: d.modifiers });
      handlePointer({ kind: "up", x: d.toX, y: d.toY, button: "left", clickCount: 1, modifiers: d.modifiers });
      return { outcome: "not_draggable" };
    }
    const dt = new DataTransfer();
    const mods = modFlags(d.modifiers);
    const ev = (type, x, y) => new DragEvent(type, { bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, dataTransfer: dt, ...mods });
    draggable.dispatchEvent(ev("dragstart", d.fromX, d.fromY));
    if (dst) {
      dst.dispatchEvent(ev("dragenter", d.toX, d.toY));
      dst.dispatchEvent(ev("dragover", d.toX, d.toY));
      dst.dispatchEvent(ev("drop", d.toX, d.toY));
    }
    draggable.dispatchEvent(ev("dragend", d.toX, d.toY));
    return { outcome: "dropped" };
  }

  globalThis.__browseFfextInput = { handlePointer, handleKey, insertIntoEditable, handleDrag };
})();