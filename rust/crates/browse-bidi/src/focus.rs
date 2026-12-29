//! Focus behavior for documents that don't have focus (background tabs, windows Firefox didn't raise).
//!
//! Firefox moves `document.activeElement` in such a document but fires no `focus`, `blur` or `change`, and Enter and
//! Space don't activate the focused control, so a page that saves on blur or a button pressed from the keyboard does
//! nothing. Chromium tabs get this from focus emulation while a call runs; WebDriver BiDi has nothing like it short of
//! raising the tab over the user's. So browse's sandbox in each document an agent sends input to watches the input it
//! gets and, only while the document has no focus, fires what the browser would: `blur` and `focusout` on the element
//! losing focus (Firefox follows a text field's `blur` with its `change`), `focus` and `focusin` on the one gaining it,
//! and a click for Enter or Space on a button or `<summary>` (Space on a checkbox or radio) the page didn't cancel.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use browse_core::{DocumentId, FrameId, KeyEvent, Modifiers};
use serde_json::{Value, json};

use crate::tab::Shared;

/// Documents remembered as watched; the oldest is forgotten past this (watching again is harmless).
const REMEMBERED: usize = 64;

/// Process-wide monotonic token so each armed dispatch matches only its own key event, even across multiple
/// attachments sharing a document's sandbox or after a navigation.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Installed once per document in browse's sandbox (its state lives in the sandbox, out of the page's sight). Reacts
/// only to trusted input and only while `document.hasFocus()` is false. A synthetic `blur` is enough for `change`:
/// Firefox fires that itself when a text field it saw focused blurs with a new value. `mousedown` schedules a sync via
/// a reused `MessageChannel` so it runs right after the default action moves `activeElement` without background-tab
/// timer throttling; `mouseup` stays as a capture-phase backstop for batched clicks.
const WATCH: &str = r#"function () {
  if (globalThis.focusWatch) return;
  const st = globalThis.focusWatch = { el: null, space: null, expect: null, pending: null, queued: false };
  const deep = () => { let el = document.activeElement; while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement; return el === document.body || el === document.documentElement ? null : el; };
  st.deep = deep;
  const fire = (el, type, init) => el.dispatchEvent(new FocusEvent(type, { view: document.defaultView, ...init }));
  const sync = () => {
    const cur = deep();
    if (document.hasFocus() || cur !== st.el) st.space = null;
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
  const plain = (e) => !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && !e.isComposing;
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
    st.pending = null;
    if (st.expect && (st.expect.key !== "Enter" || e.key !== "Enter" || !plain(e))) st.expect = null;
    st.space = e.key === " " && plain(e) && activates(el, " ") ? { el, down: e, press: null } : null;
  });
  on("keypress", (e, el) => {
    if (e.key === "Enter") {
      const exp = st.expect;
      st.expect = null;
      st.pending = exp && exp.key === "Enter" && plain(e) && activates(el, "Enter") ? { token: exp.token, el, event: e } : null;
    } else if (e.key === " " && st.space) {
      if (plain(e) && st.space.el === el) st.space.press = e;
      else st.space = null;
    }
  });
  on("keyup", (e, el) => {
    sync();
    st.pending = null;
    const exp = st.expect;
    st.expect = null;
    if (e.key !== " ") return;
    const armed = st.space;
    st.space = null;
    if (exp && exp.key === " " && armed && armed.el === el && plain(e) && activates(el, " ") && !armed.down.defaultPrevented && (!armed.press || !armed.press.defaultPrevented)) {
      st.pending = { token: exp.token, el, event: e };
    }
  });
  on("click", () => {
    st.pending = null;
    st.space = null;
    st.expect = null;
  });
  const ch = typeof MessageChannel === "function" ? new MessageChannel() : null;
  if (ch) ch.port1.onmessage = () => { st.queued = false; sync(); };
  on("blur", () => { st.space = null; });
  on("mousedown", () => {
    if (ch && !st.queued && !document.hasFocus()) {
      st.queued = true;
      ch.port2.postMessage(0);
    }
  });
  on("mouseup", sync);
  on("beforeinput", sync);
  sync();
}"#;

/// Arms the watcher for one upcoming activating key dispatch, dropping any stale pending activation without disarming
/// a Space press that is currently held down.
const ARM: &str = r#"function (key, token) {
  const st = globalThis.focusWatch;
  if (!st) return false;
  st.pending = null;
  st.expect = { key, token };
  return true;
}"#;

/// Run once the armed key's events are dispatched: clicks the control Enter or Space activated only if it matches
/// `token`, the page did not cancel the key, and Firefox did not already dispatch a native click.
const ACTIVATE: &str = r#"function (token) {
  const st = globalThis.focusWatch;
  if (!st) return;
  if (st.expect && st.expect.token === token) st.expect = null;
  const pending = st.pending;
  if (!pending || pending.token !== token) return;
  st.pending = null;
  if (!pending.event.defaultPrevented && !pending.el.disabled && !document.hasFocus() && st.deep() === pending.el) pending.el.click();
}"#;

/// Which documents browse already watches.
#[derive(Debug, Default)]
pub(crate) struct Watched(VecDeque<(FrameId, DocumentId, u64)>);

/// The DOM key this event can activate in an unfocused document, if any: Enter activates on press, Space on release,
/// and modified shortcuts never activate.
fn activation_key(event: &KeyEvent) -> Option<&'static str> {
    if event.modifiers != Modifiers::NONE {
        return None;
    }
    match (event.down, event.key.as_str()) {
        (true, "Enter") => Some("Enter"),
        (false, " ") => Some(" "),
        _ => None,
    }
}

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
    if watched.contains(&key) {
        return;
    }
    if watched.len() >= REMEMBERED {
        watched.pop_front();
    }
    watched.push_back(key);
}

type KeyLockMap = HashMap<(usize, FrameId), Weak<tokio::sync::Mutex<()>>>;

static KEY_LOCKS: LazyLock<Mutex<KeyLockMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Serializes keyboard dispatches per `(transport, browsing context)` so overlapping calls — including across separate
/// attachments sharing a document's sandbox — cannot overwrite each other's armed `expect` slot or interleave
/// `insert_text` fallback keys between [`arm`] and [`activate`]. Entries are weak and pruned on miss so closed tabs
/// never leak.
pub(crate) async fn lock_keys(shared: &Shared, frame: &FrameId) -> tokio::sync::OwnedMutexGuard<()> {
    let transport_id = Arc::as_ptr(&shared.transport).cast::<()>() as usize;
    let lock = {
        let mut locks = KEY_LOCKS.lock().unwrap_or_else(|p| p.into_inner());
        let key = (transport_id, frame.clone());
        if let Some(existing) = locks.get(&key).and_then(Weak::upgrade) {
            existing
        } else {
            locks.retain(|_, weak| weak.strong_count() > 0);
            let created = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(key, Arc::downgrade(&created));
            created
        }
    };
    lock.lock_owned().await
}

#[cfg(test)]
pub(crate) fn key_lock_for(transport_id: usize, frame: &FrameId) -> Option<Arc<tokio::sync::Mutex<()>>> {
    KEY_LOCKS.lock().unwrap_or_else(|p| p.into_inner()).get(&(transport_id, frame.clone())).and_then(Weak::upgrade)
}

/// Before dispatching `event` to `frame`: if it can activate a control, arms the sandbox watcher with a fresh token.
/// Returns `None` when `event` cannot activate or when arming was not confirmed, so the caller skips [`activate`]
/// instead of risking a stale click.
pub(crate) async fn arm(shared: &Shared, frame: &FrameId, event: &KeyEvent) -> Option<String> {
    let key = activation_key(event)?;
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed).to_string();
    let outcome = tokio::time::timeout(
        crate::input::HIT_TIMEOUT,
        shared.sandbox_call(frame, ARM, &[json!(key), json!(&token)]),
    )
    .await;
    matches!(outcome, Ok(Ok(result)) if result.get("value") == Some(&Value::Bool(true))).then_some(token)
}

/// After an armed Enter press or Space release went to `frame`: does what the key would have done to a button,
/// `<summary>`, checkbox or radio in a document with focus, if that exact dispatch recorded a pending activation.
pub(crate) async fn activate(shared: &Shared, frame: &FrameId, token: &str) {
    let _ = tokio::time::timeout(crate::input::HIT_TIMEOUT, shared.sandbox_call(frame, ACTIVATE, &[json!(token)])).await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use async_trait::async_trait;
    use browse_core::{BrowserDriver, DriverInfo, TabDriver, TargetId};
    use tokio::sync::{Notify, broadcast};

    use super::*;
    use crate::{BiDiBrowserDriver, BiDiError, BiDiEvent, BiDiTabDriver, BiDiTransport};

    fn ev(down: bool, key: &str, code: &str, modifiers: Modifiers) -> KeyEvent {
        KeyEvent { down, key: key.into(), code: code.into(), text: String::new(), modifiers, mac: false }
    }

    #[derive(Default)]
    struct Sandbox {
        installed: bool,
        space_down: bool,
        space_armed: bool,
        expect: Option<(String, String)>,
        pending: Option<String>,
        space_keyups: usize,
        clicks: usize,
        clicked: Vec<String>,
        tokens: Vec<String>,
    }

    struct Recorder {
        events: broadcast::Sender<BiDiEvent>,
        log: Arc<Mutex<Vec<String>>>,
        sandbox: Arc<Mutex<Sandbox>>,
        exec_ok: AtomicBool,
        fail_arm: AtomicBool,
        hang_arm: AtomicBool,
        hang_perform: AtomicBool,
        pause_perform: AtomicBool,
        split_perform: AtomicBool,
        deferred: Mutex<Vec<Value>>,
        perform_entered: Notify,
        release_perform: Arc<Notify>,
    }

    impl Recorder {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(16).0,
                log: Arc::default(),
                sandbox: Arc::default(),
                exec_ok: AtomicBool::new(false),
                fail_arm: AtomicBool::new(false),
                hang_arm: AtomicBool::new(false),
                hang_perform: AtomicBool::new(false),
                pause_perform: AtomicBool::new(false),
                split_perform: AtomicBool::new(false),
                deferred: Mutex::default(),
                perform_entered: Notify::new(),
                release_perform: Arc::new(Notify::new()),
            })
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }

        fn clicks(&self) -> usize {
            self.sandbox.lock().unwrap().clicks
        }

        fn space_keyups(&self) -> usize {
            self.sandbox.lock().unwrap().space_keyups
        }

        fn apply_actions(sandbox: &Mutex<Sandbox>, actions: &[Value]) {
            let mut sb = sandbox.lock().unwrap();
            for action in actions {
                let kind = action["type"].as_str().unwrap_or("");
                let val = action["value"].as_str().unwrap_or("");
                match (kind, val) {
                    ("keyDown", "\u{E006}" | "\u{E007}") => {
                        sb.pending = None;
                        if sb.expect.as_ref().is_some_and(|(k, _)| k != "Enter") {
                            sb.expect = None;
                        }
                        sb.space_armed = false;
                        if let Some((k, token)) = sb.expect.take()
                            && k == "Enter"
                        {
                            sb.pending = Some(token);
                        }
                    }
                    ("keyDown", " ") => {
                        sb.pending = None;
                        sb.expect = None;
                        sb.space_down = true;
                        sb.space_armed = true;
                    }
                    ("keyDown", _) => {
                        sb.pending = None;
                        sb.expect = None;
                        sb.space_armed = false;
                    }
                    ("keyUp", " ") => {
                        // WebDriver returns success without dispatching keyup when Space is already up.
                        if sb.space_down {
                            sb.space_down = false;
                            sb.space_keyups += 1;
                            sb.pending = None;
                            let exp = sb.expect.take();
                            let armed = std::mem::take(&mut sb.space_armed);
                            if armed
                                && let Some((k, token)) = exp
                                && k == " "
                            {
                                sb.pending = Some(token);
                            }
                        }
                    }
                    ("keyUp", _) => {
                        sb.pending = None;
                        sb.expect = None;
                    }
                    _ => {}
                }
            }
        }

        /// Models Firefox finishing an already-queued `input.performActions` after its caller dropped: delivers the
        /// remaining key ticks regardless of whether the caller's `send` future was kept, then resolves the reply.
        fn finish_deferred(&self) {
            let rest = std::mem::take(&mut *self.deferred.lock().unwrap());
            assert!(!rest.is_empty(), "expected deferred key actions");
            Self::apply_actions(&self.sandbox, &rest);
            self.log.lock().unwrap().push("perform:rest".into());
            self.release_perform.notify_one();
        }
    }

    #[async_trait]
    impl BiDiTransport for Recorder {
        async fn send(&self, method: &str, params: Value) -> Result<Value, BiDiError> {
            self.send_detached(method, params)?.await
        }

        fn send_detached(
            &self,
            method: &str,
            params: Value,
        ) -> Result<crate::transport::BiDiReply, BiDiError> {
            let ready = |value: Value| -> Result<crate::transport::BiDiReply, BiDiError> {
                Ok(Box::pin(std::future::ready(Ok(value))))
            };
            match method {
                "session.subscribe" => ready(json!({ "subscription": "sub-1" })),
                "browsingContext.getTree" => {
                    ready(json!({ "contexts": [{ "context": "top", "url": "http://a/", "parent": null, "children": [] }] }))
                }
                "script.callFunction" => {
                    let decl = params["functionDeclaration"].as_str().unwrap_or("");
                    if decl == WATCH {
                        self.log.lock().unwrap().push("watch".into());
                        self.sandbox.lock().unwrap().installed = true;
                    } else if decl == ARM {
                        let key = params["arguments"][0]["value"].as_str().unwrap_or("?").to_string();
                        let token = params["arguments"][1]["value"].as_str().unwrap_or("?").to_string();
                        self.log.lock().unwrap().push(format!("arm:{key}"));
                        if self.fail_arm.swap(false, Ordering::SeqCst) {
                            return Err(BiDiError::Overloaded);
                        }
                        if self.hang_arm.swap(false, Ordering::SeqCst) {
                            return Ok(Box::pin(std::future::pending()));
                        }
                        let mut sb = self.sandbox.lock().unwrap();
                        let ok = sb.installed;
                        if ok {
                            sb.pending = None;
                            sb.expect = Some((key, token.clone()));
                            sb.tokens.push(token);
                        }
                        return ready(json!({ "type": "success", "result": { "type": "boolean", "value": ok } }));
                    } else if decl == ACTIVATE {
                        let token = params["arguments"][0]["value"].as_str().unwrap_or("?");
                        self.log.lock().unwrap().push("activate".into());
                        let mut sb = self.sandbox.lock().unwrap();
                        if sb.expect.as_ref().is_some_and(|(_, t)| t == token) {
                            sb.expect = None;
                        }
                        if sb.pending.as_deref() == Some(token) {
                            sb.pending = None;
                            sb.clicks += 1;
                            sb.clicked.push(token.to_string());
                        }
                    } else if decl.contains("execCommand") {
                        self.log.lock().unwrap().push("exec".into());
                        return ready(json!({
                            "type": "success",
                            "result": { "type": "boolean", "value": self.exec_ok.load(Ordering::SeqCst) }
                        }));
                    } else {
                        self.log.lock().unwrap().push(format!("script:{decl}"));
                    }
                    ready(json!({ "type": "success", "result": { "type": "undefined" } }))
                }
                "input.performActions" => {
                    if self.pause_perform.swap(false, Ordering::SeqCst) {
                        self.perform_entered.notify_one();
                        let release = self.release_perform.clone();
                        let log = self.log.clone();
                        let sandbox = self.sandbox.clone();
                        let actions = params["actions"][0]["actions"].as_array().cloned().unwrap_or_default();
                        return Ok(Box::pin(async move {
                            release.notified().await;
                            log.lock().unwrap().push("perform".into());
                            Self::apply_actions(&sandbox, &actions);
                            Ok(json!({}))
                        }));
                    }
                    self.log.lock().unwrap().push("perform".into());
                    let actions = params["actions"][0]["actions"].as_array().map(Vec::as_slice).unwrap_or(&[]);
                    if self.split_perform.swap(false, Ordering::SeqCst) {
                        let split = actions.len().saturating_sub(1).min(1);
                        Self::apply_actions(&self.sandbox, &actions[..split]);
                        *self.deferred.lock().unwrap() = actions[split..].to_vec();
                        self.perform_entered.notify_one();
                        let release = self.release_perform.clone();
                        return Ok(Box::pin(async move {
                            release.notified().await;
                            Ok(json!({}))
                        }));
                    }
                    Self::apply_actions(&self.sandbox, actions);
                    if self.hang_perform.swap(false, Ordering::SeqCst) {
                        let release = self.release_perform.clone();
                        return Ok(Box::pin(async move {
                            release.notified().await;
                            Ok(json!({}))
                        }));
                    }
                    ready(json!({}))
                }
                _ => ready(json!({})),
            }
        }

        fn events(&self) -> broadcast::Receiver<BiDiEvent> {
            self.events.subscribe()
        }
    }

    #[test]
    fn activation_key_only_matches_unmodified_enter_down_and_space_up() {
        assert_eq!(activation_key(&ev(true, "Enter", "Enter", Modifiers::NONE)), Some("Enter"));
        assert_eq!(activation_key(&ev(false, "Enter", "Enter", Modifiers::NONE)), None);
        assert_eq!(activation_key(&ev(true, " ", "Space", Modifiers::NONE)), None);
        assert_eq!(activation_key(&ev(false, " ", "Space", Modifiers::NONE)), Some(" "));
        assert_eq!(activation_key(&ev(true, "a", "KeyA", Modifiers::NONE)), None);
        assert_eq!(activation_key(&ev(false, "a", "KeyA", Modifiers::NONE)), None);
        for mods in [Modifiers::ALT, Modifiers::CONTROL, Modifiers::META, Modifiers::SHIFT] {
            assert_eq!(activation_key(&ev(true, "Enter", "Enter", mods)), None);
            assert_eq!(activation_key(&ev(false, " ", "Space", mods)), None);
        }
    }

    #[tokio::test]
    async fn arm_and_activate_rpcs_are_scoped_to_each_dispatch() {
        let rec = Recorder::new();
        let tab = BiDiTabDriver::attach(rec.clone(), TargetId::from("top")).await.unwrap();

        // Enter arms and activates only on keyDown; Space only on keyUp.
        tab.key(ev(true, "Enter", "Enter", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["watch", "arm:Enter", "perform", "activate"]);
        assert_eq!(rec.clicks(), 1);
        tab.key(ev(false, "Enter", "Enter", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["perform"]);
        tab.key(ev(true, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["perform"]);
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 2);

        // Modified Enter and Space skip both arm and activate.
        tab.key(ev(true, "Enter", "Enter", Modifiers::CONTROL)).await.unwrap();
        tab.key(ev(true, "Enter", "Enter", Modifiers::SHIFT)).await.unwrap();
        tab.key(ev(false, " ", "Space", Modifiers::CONTROL)).await.unwrap();
        assert_eq!(rec.take(), ["perform", "perform", "perform"]);
        assert_eq!(rec.clicks(), 2);

        // insert_text fallback never arms, and a later bare Space release does not click.
        tab.insert_text(" ").await.unwrap();
        assert_eq!(rec.take(), ["exec", "perform"]);
        assert_eq!(rec.space_keyups(), 2);
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 2);

        // When execCommand succeeds, insert_text sends no keys.
        rec.exec_ok.store(true, Ordering::SeqCst);
        tab.insert_text("\n ").await.unwrap();
        assert_eq!(rec.take(), ["exec"]);
        assert_eq!(rec.clicks(), 2);

        // A cancelled Space release leaves its token behind, and the next bare release uses a fresh token.
        tab.key(ev(true, " ", "Space", Modifiers::NONE)).await.unwrap();
        rec.take();
        rec.hang_perform.store(true, Ordering::SeqCst);
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), tab.key(ev(false, " ", "Space", Modifiers::NONE))).await;
        assert!(cancelled.is_err());
        assert_eq!(rec.take(), ["arm: ", "perform"]);
        assert!(rec.sandbox.lock().unwrap().pending.is_some());
        rec.release_perform.notify_one();
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 2);

        let tokens = rec.sandbox.lock().unwrap().tokens.clone();
        let mut unique = tokens.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(tokens.len(), unique.len());
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_arm_skips_activate_on_noop_release() {
        let rec = Recorder::new();
        let tab = BiDiTabDriver::attach(rec.clone(), TargetId::from("top")).await.unwrap();
        tab.insert_text(" ").await.unwrap();
        assert_eq!(rec.take(), ["watch", "exec", "perform"]);
        assert_eq!(rec.space_keyups(), 1);
        // Even if a stale pending activation is already sitting in the sandbox, a failed or timed-out arm must skip
        // activate while still letting the key release succeed.
        rec.sandbox.lock().unwrap().pending = Some("stale".into());

        rec.fail_arm.store(true, Ordering::SeqCst);
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform"]);
        assert_eq!(rec.clicks(), 0);

        rec.hang_arm.store(true, Ordering::SeqCst);
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform"]);
        assert_eq!(rec.clicks(), 0);

        // Once arm recovers, a bare no-op release clears the stale entry without clicking.
        tab.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 0);
        assert!(rec.sandbox.lock().unwrap().pending.is_none());
    }

    #[tokio::test]
    async fn two_attachments_do_not_leak_pending_space_across_shared_sandbox() {
        let rec = Recorder::new();
        let a = BiDiTabDriver::attach(rec.clone(), TargetId::from("top")).await.unwrap();
        let b = BiDiTabDriver::attach(rec.clone(), TargetId::from("top")).await.unwrap();

        // Warm both attachments on the same document so both cache it as watched.
        for tab in [&a, &b] {
            tab.key(ev(true, "a", "KeyA", Modifiers::NONE)).await.unwrap();
            tab.key(ev(false, "a", "KeyA", Modifiers::NONE)).await.unwrap();
        }
        rec.take();

        // A's insert_text fallback emits a real Space keyup; B's bare Space release must not click.
        a.insert_text(" ").await.unwrap();
        assert_eq!(rec.space_keyups(), 1);
        rec.take();
        b.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 0);

        // Even if A is cancelled after dispatching an armed Space keyup, B's bare Space release cannot consume it.
        a.key(ev(true, " ", "Space", Modifiers::NONE)).await.unwrap();
        rec.hang_perform.store(true, Ordering::SeqCst);
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), a.key(ev(false, " ", "Space", Modifiers::NONE))).await;
        assert!(cancelled.is_err());
        assert_eq!(rec.space_keyups(), 2);
        assert!(rec.sandbox.lock().unwrap().pending.is_some());
        rec.take();

        rec.release_perform.notify_one();
        b.key(ev(false, " ", "Space", Modifiers::NONE)).await.unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 0);
    }

    #[tokio::test]
    async fn overlapping_attachments_serialize_key_dispatch_on_shared_context() {
        let rec = Recorder::new();
        let info = DriverInfo {
            id: "bidi+ws".into(),
            name: "WebDriver BiDi".into(),
            protocol: "webdriver-bidi".into(),
            transport: "ws".into(),
            browser: "test".into(),
        };
        let driver = BiDiBrowserDriver::new(info, rec.clone()).await.unwrap();
        let target = TargetId::from("top");
        let a = driver.attach(&target).await.unwrap();
        let b = driver.attach(&target).await.unwrap();

        // Warm both attachments so neither emits a one-time watch RPC during the overlap.
        for tab in [&a, &b] {
            tab.key(ev(true, "a", "KeyA", Modifiers::NONE)).await.unwrap();
            tab.key(ev(false, "a", "KeyA", Modifiers::NONE)).await.unwrap();
        }
        rec.take();

        // Pause A right after ARM (before performActions executes), then run B's bare Space-up concurrently.
        rec.pause_perform.store(true, Ordering::SeqCst);
        let a_task = {
            let a = a.clone();
            tokio::spawn(async move { a.key(ev(true, "Enter", "Enter", Modifiers::NONE)).await })
        };
        rec.perform_entered.notified().await;
        assert_eq!(*rec.log.lock().unwrap(), ["arm:Enter"]);

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.key(ev(false, " ", "Space", Modifiers::NONE)).await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!b_task.is_finished(), "second attachment must wait for A's arm -> perform -> activate");
        assert_eq!(*rec.log.lock().unwrap(), ["arm:Enter"]);

        rec.release_perform.notify_one();
        a_task.await.unwrap().unwrap();
        b_task.await.unwrap().unwrap();

        assert_eq!(rec.take(), ["arm:Enter", "perform", "activate", "arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 1);
        assert_eq!(rec.space_keyups(), 0);
        {
            let sb = rec.sandbox.lock().unwrap();
            assert_eq!(sb.tokens.len(), 2);
            assert_eq!(sb.clicked, [sb.tokens[0].clone()]);
        }

        // insert_text's keyboard fallback also waits behind an in-flight armed key, without blocking execCommand.
        rec.pause_perform.store(true, Ordering::SeqCst);
        let a_task = {
            let a = a.clone();
            tokio::spawn(async move { a.key(ev(true, "Enter", "Enter", Modifiers::NONE)).await })
        };
        rec.perform_entered.notified().await;

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.insert_text("x").await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!b_task.is_finished(), "insert_text fallback must wait for A's arm -> perform -> activate");
        assert_eq!(*rec.log.lock().unwrap(), ["arm:Enter", "exec"]);

        rec.release_perform.notify_one();
        a_task.await.unwrap().unwrap();
        b_task.await.unwrap().unwrap();

        assert_eq!(rec.take(), ["arm:Enter", "exec", "perform", "activate", "perform"]);
        assert_eq!(rec.clicks(), 2);
    }

    #[tokio::test]
    async fn cancelled_perform_holds_key_lock_until_remaining_events_land() {
        let rec = Recorder::new();
        let info = DriverInfo {
            id: "bidi+ws".into(),
            name: "WebDriver BiDi".into(),
            protocol: "webdriver-bidi".into(),
            transport: "ws".into(),
            browser: "test".into(),
        };
        let driver = BiDiBrowserDriver::new(info, rec.clone()).await.unwrap();
        let target = TargetId::from("top");
        let a = driver.attach(&target).await.unwrap();
        let b = driver.attach(&target).await.unwrap();

        for tab in [&a, &b] {
            tab.key(ev(true, "a", "KeyA", Modifiers::NONE)).await.unwrap();
            tab.key(ev(false, "a", "KeyA", Modifiers::NONE)).await.unwrap();
        }
        rec.take();

        // A's multi-tick insert_text fallback is cancelled after keyDown("a"); its late keyUp("a") must land before B
        // can arm Enter, otherwise keyUp("a") would clear B's expectation and drop the click.
        rec.split_perform.store(true, Ordering::SeqCst);
        let a_task = {
            let a = a.clone();
            tokio::spawn(async move { a.insert_text("a").await })
        };
        rec.perform_entered.notified().await;
        a_task.abort();
        let _ = a_task.await;

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.key(ev(true, "Enter", "Enter", Modifiers::NONE)).await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!b_task.is_finished(), "B must wait for A's cancelled performActions to finish");
        assert_eq!(*rec.log.lock().unwrap(), ["exec", "perform"]);

        rec.finish_deferred();
        b_task.await.unwrap().unwrap();
        assert_eq!(rec.take(), ["exec", "perform", "perform:rest", "arm:Enter", "perform", "activate"]);
        assert_eq!(rec.clicks(), 1);

        // A's insert_text(" ") fallback is cancelled after keyDown(" "); its late keyUp(" ") must land before B arms
        // a bare Space release, otherwise it would consume B's token and trigger a stale click.
        rec.split_perform.store(true, Ordering::SeqCst);
        let a_task = {
            let a = a.clone();
            tokio::spawn(async move { a.insert_text(" ").await })
        };
        rec.perform_entered.notified().await;
        a_task.abort();
        let _ = a_task.await;
        assert_eq!(rec.space_keyups(), 0);

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.key(ev(false, " ", "Space", Modifiers::NONE)).await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!b_task.is_finished(), "B must wait for A's cancelled Space fallback to finish");
        assert_eq!(*rec.log.lock().unwrap(), ["exec", "perform"]);

        rec.finish_deferred();
        assert_eq!(rec.space_keyups(), 1);
        b_task.await.unwrap().unwrap();
        assert_eq!(rec.take(), ["exec", "perform", "perform:rest", "arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 1);

        // A's armed Space release is cancelled before keyUp(" ") lands; once delivered, it stays bound to A's dropped
        // token and neither A nor B's subsequent bare Space release clicks.
        a.key(ev(true, " ", "Space", Modifiers::NONE)).await.unwrap();
        rec.take();
        rec.split_perform.store(true, Ordering::SeqCst);
        let a_task = {
            let a = a.clone();
            tokio::spawn(async move { a.key(ev(false, " ", "Space", Modifiers::NONE)).await })
        };
        rec.perform_entered.notified().await;
        a_task.abort();
        let _ = a_task.await;
        assert_eq!(rec.space_keyups(), 1);

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.key(ev(false, " ", "Space", Modifiers::NONE)).await })
        };
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!b_task.is_finished(), "B must wait for A's cancelled Space release to finish");
        assert_eq!(*rec.log.lock().unwrap(), ["arm: ", "perform"]);

        rec.finish_deferred();
        assert_eq!(rec.space_keyups(), 2);
        b_task.await.unwrap().unwrap();
        assert_eq!(rec.take(), ["arm: ", "perform", "perform:rest", "arm: ", "perform", "activate"]);
        assert_eq!(rec.clicks(), 1);
    }
}
