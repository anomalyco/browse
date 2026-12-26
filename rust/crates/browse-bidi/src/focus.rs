//! Focus behavior for documents that don't have focus (background tabs, windows Firefox didn't raise).
//!
//! Firefox moves `document.activeElement` in such a document but fires no `focus`, `blur` or `change`, and Enter and
//! Space don't activate the focused control, so a page that saves on blur or a button pressed from the keyboard does
//! nothing. Chromium tabs get this from focus emulation while a call runs; WebDriver BiDi has nothing like it short of
//! raising the tab over the user's. So browse's sandbox in each document an agent sends input to watches the input it
//! gets and, only while the document has no focus, fires what the browser would: `blur` and `focusout` on the element
//! losing focus (Firefox follows a text field's `blur` with its `change`), `focus` and `focusin` on the one gaining it,
//! and a click for Enter or Space on a button or `<summary>` (Space on a checkbox or radio) the page didn't cancel.

use std::collections::VecDeque;

use browse_core::{DocumentId, FrameId};

use crate::tab::Shared;

/// Documents remembered as watched; the oldest is forgotten past this (watching again is harmless).
const REMEMBERED: usize = 64;

/// Installed once per document in browse's sandbox (its state lives in the sandbox, out of the page's sight). Reacts
/// only to trusted input and only while `document.hasFocus()` is false. A synthetic `blur` is enough for `change`:
/// Firefox fires that itself when a text field it saw focused blurs with a new value.
const WATCH: &str = r#"function () {
  if (globalThis.focusWatch) return;
  const st = globalThis.focusWatch = { el: null, space: null, pending: null };
  const deep = () => { let el = document.activeElement; while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement; return el === document.body || el === document.documentElement ? null : el; };
  st.deep = deep;
  const fire = (el, type, init) => el.dispatchEvent(new FocusEvent(type, init));
  const sync = () => {
    const cur = deep();
    if (document.hasFocus() || cur === st.el) { st.el = cur; return; }
    const old = st.el;
    st.el = cur;
    if (old && old.isConnected) {
      fire(old, "blur", { composed: true, relatedTarget: cur });
      fire(old, "focusout", { bubbles: true, composed: true, relatedTarget: cur });
    }
    if (cur) {
      fire(cur, "focus", { composed: true, relatedTarget: old });
      fire(cur, "focusin", { bubbles: true, composed: true, relatedTarget: old });
    }
  };
  const activates = (el, key) => {
    if (!el || el.disabled || document.hasFocus() || el !== deep()) return false;
    if (el.localName === "button" || el.localName === "summary") return true;
    if (el.localName !== "input") return false;
    if (/^(submit|reset|button|image)$/.test(el.type)) return true;
    return key === " " && (el.type === "checkbox" || el.type === "radio");
  };
  const on = (type, fn) => addEventListener(type, (e) => { if (e.isTrusted) fn(e, e.composedPath()[0]); }, true);
  on("keydown", (e, el) => {
    sync();
    if (e.key === " ") st.space = activates(el, " ") ? { el, down: e } : null;
  });
  on("keypress", (e, el) => {
    if (e.key === "Enter" && activates(el, "Enter")) st.pending = { el, event: e };
  });
  on("keyup", (e, el) => {
    sync();
    if (e.key !== " ") return;
    const armed = st.space;
    st.space = null;
    if (armed && armed.el === el && !armed.down.defaultPrevented) st.pending = { el, event: e };
  });
  on("mouseup", sync);
  on("beforeinput", sync);
  sync();
}"#;

/// Run once the key's events are dispatched: clicks the control Enter or Space activated unless the page cancelled
/// the key.
const ACTIVATE: &str = r#"function () {
  const st = globalThis.focusWatch;
  const pending = st && st.pending;
  if (!pending) return;
  st.pending = null;
  if (!pending.event.defaultPrevented && !document.hasFocus() && st.deep() === pending.el) pending.el.click();
}"#;

/// Which documents browse already watches.
#[derive(Debug, Default)]
pub(crate) struct Watched(VecDeque<(FrameId, DocumentId, u64)>);

/// Watches `frame`'s current document once, before input goes to it. A failure leaves it to the next input.
pub(crate) async fn watch(shared: &Shared, frame: &FrameId) {
    let Ok((document, epoch)) = shared.document_of(frame) else { return };
    let key = (frame.clone(), document, epoch);
    if shared.input.lock().unwrap().watched.0.contains(&key) {
        return;
    }
    let Ok(Ok(_)) = tokio::time::timeout(crate::input::HIT_TIMEOUT, shared.sandbox_call(frame, WATCH, &[])).await else {
        return;
    };
    let mut state = shared.input.lock().unwrap();
    let watched = &mut state.watched.0;
    if watched.len() >= REMEMBERED {
        watched.pop_front();
    }
    watched.push_back(key);
}

/// After an Enter or Space key event went to `frame`: does what the key would have done to a button, checkbox or
/// radio in a document with focus.
pub(crate) async fn activate(shared: &Shared, frame: &FrameId, key: &str) {
    if key != "Enter" && key != " " {
        return;
    }
    let _ = tokio::time::timeout(crate::input::HIT_TIMEOUT, shared.sandbox_call(frame, ACTIVATE, &[])).await;
}
