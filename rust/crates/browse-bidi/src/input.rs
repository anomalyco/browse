//! Input over `input.performActions`.
//!
//! - Pointer and wheel input goes to the browsing context under the pointer: Firefox delivers actions sent to a page
//!   no further than the `<iframe>` element of a cross-origin frame, so the driver hit-tests and re-targets them into
//!   the frame (in its own coordinates). While a button is held, the route chosen by the press is kept.
//! - Keys and text go to the context holding focus (following focused `<iframe>`s down).
//! - A press is held back until its release, and both go out in one `input.performActions` (with the time between
//!   them as a pause): Firefox only counts consecutive clicks (`dblclick`) within one action sequence.
//! - A release with a click count of n repeats the click n times in that same `input.performActions`: Firefox resets
//!   its click count at the start of every command, so clicks sent one command each never count past 2.

use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{DragDelivery, DragOutcome, DriverError, DriverResult, FrameId, KeyEvent, Modifiers, MouseButton, PointerEvent, PointerStep};
use serde_json::{Value, json};

use crate::BiDiError;
use crate::tab::Shared;

pub(crate) const HIT_TIMEOUT: Duration = Duration::from_secs(2);
/// A press with no release by then is sent on its own, so the page sees it.
const LONE_PRESS: Duration = Duration::from_millis(1_000);
const MAX_HOLD_MS: u128 = 10_000;
const MIN_VARIED_HOLD_MS: u64 = 20;
/// Pause between consecutive clicks when `hold > 0`, matching `browse-page` and well below Firefox's 500 ms threshold.
const INTER_CLICK_MS: (u64, u64) = (70, 140);
const MAX_FRAME_DEPTH: usize = 8;

/// Where pointer input goes: a browsing context and the offset of its viewport in the page's.
#[derive(Debug, Clone)]
pub(crate) struct Route {
    context: FrameId,
    dx: f64,
    dy: f64,
    width: f64,
    height: f64,
}

impl Route {
    fn top(top: &FrameId) -> Route {
        Route { context: top.clone(), dx: 0.0, dy: 0.0, width: f64::INFINITY, height: f64::INFINITY }
    }

    /// Page coordinates in this context's viewport, kept inside it (Firefox refuses moves outside the viewport).
    fn local(&self, x: f64, y: f64) -> (f64, f64) {
        (clamp(x - self.dx, self.width), clamp(y - self.dy, self.height))
    }

    /// Page coordinates relative to this context's viewport, unclamped for synthetic events whose point may lie
    /// outside the frame (such as cross-frame `dragend`).
    fn local_unclamped(&self, x: f64, y: f64) -> (f64, f64) {
        (x - self.dx, y - self.dy)
    }
}

fn clamp(value: f64, extent: f64) -> f64 {
    let max = if extent.is_finite() { (extent - 1.0).max(0.0) } else { f64::MAX };
    let value = if value.is_finite() { value } else { 0.0 };
    value.max(0.0).min(max)
}

#[derive(Debug)]
struct Press {
    seq: u64,
    at: Instant,
    route: Route,
    button: u8,
    x: f64,
    y: f64,
}

#[derive(Debug, Default)]
pub(crate) struct InputState {
    press: Option<Press>,
    held: Option<Route>,
    wheel: (f64, f64),
    seq: u64,
    /// Where the pointer last went: a move to the same spot would reset Firefox's click count.
    at: Option<(FrameId, f64, f64)>,
    /// Cached top-frame viewport dimensions on frameless tabs so moves skip per-step `HIT_TEST` evals.
    viewport: Option<(f64, f64)>,
    /// Documents whose focus behavior browse's sandbox fills in while they have no focus.
    pub(crate) watched: crate::focus::Watched,
}

impl InputState {
    /// Clears cached top-frame viewport bounds (on navigation, resize emulation, or OOB error).
    pub(crate) fn clear_viewport(&mut self) {
        self.viewport = None;
    }

    /// A move to `(x, y)` in `context`, unless the pointer is already there.
    fn move_to(&mut self, context: &FrameId, x: f64, y: f64) -> Option<Value> {
        let here = Some((context.clone(), x, y));
        if self.at == here {
            return None;
        }
        self.at = here;
        Some(move_to(x, y, 0))
    }
}

pub(crate) fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Back => Some(3),
        MouseButton::Forward => Some(4),
        MouseButton::None => None,
    }
}

fn mouse(actions: Vec<Value>) -> Value {
    json!({ "type": "pointer", "id": "mouse", "parameters": { "pointerType": "mouse" }, "actions": actions })
}

fn move_to(x: f64, y: f64, duration: u64) -> Value {
    json!({ "type": "pointerMove", "x": x, "y": y, "duration": duration, "origin": "viewport" })
}

fn button_action(kind: &str, button: u8) -> Value {
    json!({ "type": kind, "button": button })
}

fn rand_range(min: u64, max: u64) -> u64 {
    if min >= max {
        return min;
    }
    let span = max - min + 1;
    min + u64::from_le_bytes(browse_core::rand::random_bytes::<8>()) % span
}

/// `count` clicks of `button` for one action sequence (so Firefox counts them up to `count`). When `hold > 0`,
/// inserts a jittered pause between clicks and varies each subsequent hold around `hold` (±25%, at least 20 ms);
/// `hold == 0` stays immediate and deterministic.
fn clicks(button: u8, hold: u64, count: u32) -> Vec<Value> {
    let count = count.max(1) as usize;
    let mut actions = Vec::with_capacity(if hold > 0 { count * 4 - 1 } else { count * 3 });
    for i in 0..count {
        let dwell = if i > 0 && hold > 0 {
            actions.push(json!({ "type": "pause", "duration": rand_range(INTER_CLICK_MS.0, INTER_CLICK_MS.1) }));
            let spread = hold / 4;
            let low = hold.saturating_sub(spread).clamp(MIN_VARIED_HOLD_MS, MAX_HOLD_MS as u64);
            let high = hold.saturating_add(spread).clamp(low, MAX_HOLD_MS as u64);
            rand_range(low, high)
        } else {
            hold
        };
        actions.extend([
            button_action("pointerDown", button),
            json!({ "type": "pause", "duration": dwell }),
            button_action("pointerUp", button),
        ]);
    }
    actions
}

fn keyboard(actions: Vec<Value>) -> Value {
    json!({ "type": "key", "id": "keyboard", "actions": actions })
}

fn window_context(value: &Value) -> Option<&str> {
    (value.get("type").and_then(Value::as_str) == Some("window"))
        .then(|| value.pointer("/value/context").and_then(Value::as_str))
        .flatten()
}

async fn perform_raw(shared: &Shared, context: &FrameId, actions: Vec<Value>) -> Result<(), BiDiError> {
    shared
        .transport
        .send("input.performActions", json!({ "context": context.as_str(), "actions": actions }))
        .await
        .map(|_| ())
}

fn map_perform_error(shared: &Shared, context: &FrameId, error: BiDiError) -> DriverError {
    if error.code() == Some("move target out of bounds") {
        shared.input.lock().unwrap().clear_viewport();
        DriverError::Protocol(format!("the pointer can't go there: {}", error.message()))
    } else {
        shared.frame_error(error, context)
    }
}

async fn perform(shared: &Shared, context: &FrameId, actions: Vec<Value>) -> DriverResult<()> {
    perform_raw(shared, context, actions)
        .await
        .map_err(|error| map_perform_error(shared, context, error))
}

/// Sends keyboard `actions` while keeping `guard` held until the transport finishes the command, even if the caller
/// drops its future. An already-queued `input.performActions` cannot be retracted, so releasing `guard` early would
/// let a later caller arm the sandbox before the remaining key ticks land. The detached waiter holds only the reply
/// future, `guard`, and `tx`, so a stalled command never keeps the transport alive past its last caller.
async fn perform_keys(
    shared: &Shared,
    context: &FrameId,
    actions: Vec<Value>,
    guard: tokio::sync::OwnedMutexGuard<()>,
) -> DriverResult<tokio::sync::OwnedMutexGuard<()>> {
    let reply = shared
        .transport
        .send_detached("input.performActions", json!({ "context": context.as_str(), "actions": actions }))
        .map_err(|error| map_perform_error(shared, context, error))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = reply.await;
        let _ = tx.send((result, guard));
    });
    let (result, guard) = rx
        .await
        .map_err(|_| DriverError::Protocol("keyboard input task ended unexpectedly".into()))?;
    result.map(|_| guard).map_err(|error| map_perform_error(shared, context, error))
}

const VIEWPORT_SIZE: &str = "function () { return [innerWidth, innerHeight]; }";

const HIT_TEST: &str = "function (x, y) { const w = innerWidth, h = innerHeight; const cx = Math.min(Math.max(x, 0), Math.max(w - 1, 0)), cy = Math.min(Math.max(y, 0), Math.max(h - 1, 0)); let el = document.elementFromPoint(cx, cy); while (el && el.shadowRoot) { const inner = el.shadowRoot.elementFromPoint(cx, cy); if (!inner || inner === el) break; el = inner; } if (el && (el.localName === \"iframe\" || el.localName === \"frame\") && el.contentWindow) { const r = el.getBoundingClientRect(), s = getComputedStyle(el); return [w, h, el.contentWindow, r.left + el.clientLeft + (parseFloat(s.paddingLeft) || 0), r.top + el.clientTop + (parseFloat(s.paddingTop) || 0)]; } return [w, h]; }";

const FOCUSED: &str = "function () { let el = document.activeElement; while (el && el.shadowRoot && el.shadowRoot.activeElement) el = el.shadowRoot.activeElement; return el && (el.localName === \"iframe\" || el.localName === \"frame\") ? el.contentWindow : null; }";

const INSERT_TEXT: &str = "function (text) { return document.execCommand(\"insertText\", false, text); }";

const DRAGGABLE: &str = "function (x, y) { let el = document.elementFromPoint(x, y); while (el && !el.draggable) el = el.parentElement; return !!el; }";

/// HTML5 drag and drop with one shared `DataTransfer`: synthetic, because Firefox never ends a native drag that
/// `input.performActions` starts.
const SYNTHETIC_DRAG: &str = "function (fx, fy, tx, ty) { const at = (x, y) => document.elementFromPoint(x, y); let src = at(fx, fy); while (src && !src.draggable) src = src.parentElement; if (!src) return \"not-draggable\"; const v = document.defaultView, ox = Number.isFinite(v?.mozInnerScreenX) ? v.mozInnerScreenX : Number.isFinite(v?.screenX) ? v.screenX : 0, oy = Number.isFinite(v?.mozInnerScreenY) ? v.mozInnerScreenY : Number.isFinite(v?.screenY) ? v.screenY : 0; const dt = new DataTransfer(); const fire = (el, type, x, y) => el.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: type !== \"dragend\", composed: true, view: v, clientX: x, clientY: y, screenX: Math.round(ox + x), screenY: Math.round(oy + y), dataTransfer: dt })); if (!fire(src, \"dragstart\", fx, fy)) return \"cancelled\"; const dst = at(tx, ty) || document.body; fire(dst, \"dragenter\", tx, ty); const accepted = !fire(dst, \"dragover\", tx, ty); if (accepted) fire(dst, \"drop\", tx, ty); fire(src, \"dragend\", tx, ty); return accepted ? \"dropped\" : \"rejected\"; }";

/// The first half of a drag between two documents: `dragstart` on the source, which is kept (with its `DataTransfer`)
/// for `DRAG_END`. Answers the status, then `effectAllowed` and the data as type/value pairs for `DRAG_DROP`.
const DRAG_START: &str = "function (fx, fy) { let src = document.elementFromPoint(fx, fy); while (src && !src.draggable) src = src.parentElement; if (!src) return [\"not-draggable\"]; const v = document.defaultView, ox = Number.isFinite(v?.mozInnerScreenX) ? v.mozInnerScreenX : Number.isFinite(v?.screenX) ? v.screenX : 0, oy = Number.isFinite(v?.mozInnerScreenY) ? v.mozInnerScreenY : Number.isFinite(v?.screenY) ? v.screenY : 0; const dt = new DataTransfer(); if (!src.dispatchEvent(new DragEvent(\"dragstart\", { bubbles: true, cancelable: true, composed: true, view: v, clientX: fx, clientY: fy, screenX: Math.round(ox + fx), screenY: Math.round(oy + fy), dataTransfer: dt }))) return [\"cancelled\"]; globalThis.__browseDrag = { src, dt }; const out = [\"started\", dt.effectAllowed]; for (const type of dt.types) if (type !== \"Files\") out.push(type, dt.getData(type)); return out; }";

/// The drop in the target document, with a `DataTransfer` carrying the source's data.
const DRAG_DROP: &str = "function (tx, ty, effect, data) { const v = document.defaultView, ox = Number.isFinite(v?.mozInnerScreenX) ? v.mozInnerScreenX : Number.isFinite(v?.screenX) ? v.screenX : 0, oy = Number.isFinite(v?.mozInnerScreenY) ? v.mozInnerScreenY : Number.isFinite(v?.screenY) ? v.screenY : 0; const dt = new DataTransfer(); for (let i = 0; i + 1 < data.length; i += 2) dt.setData(data[i], data[i + 1]); try { dt.effectAllowed = effect; } catch {} const fire = (el, type) => el.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, composed: true, view: v, clientX: tx, clientY: ty, screenX: Math.round(ox + tx), screenY: Math.round(oy + ty), dataTransfer: dt })); const dst = document.elementFromPoint(tx, ty) || document.body; fire(dst, \"dragenter\"); const accepted = !fire(dst, \"dragover\"); if (accepted) fire(dst, \"drop\"); return accepted ? \"dropped\" : \"rejected\"; }";

/// `dragend` on the source `DRAG_START` kept.
const DRAG_END: &str = "function (x, y) { const drag = globalThis.__browseDrag; delete globalThis.__browseDrag; if (!drag) return; const v = document.defaultView, ox = Number.isFinite(v?.mozInnerScreenX) ? v.mozInnerScreenX : Number.isFinite(v?.screenX) ? v.screenX : 0, oy = Number.isFinite(v?.mozInnerScreenY) ? v.mozInnerScreenY : Number.isFinite(v?.screenY) ? v.screenY : 0; drag.src.dispatchEvent(new DragEvent(\"dragend\", { bubbles: true, cancelable: false, composed: true, view: v, clientX: x, clientY: y, screenX: Math.round(ox + x), screenY: Math.round(oy + y), dataTransfer: drag.dt })); }";

/// Cached top-frame viewport dimensions, read once via a lightweight eval (no `elementFromPoint`/`getComputedStyle`).
async fn top_viewport(shared: &Shared, refresh: bool) -> Option<(f64, f64)> {
    if !refresh && let Some(size) = shared.input.lock().unwrap().viewport {
        return Some(size);
    }
    let Ok(Ok(result)) = tokio::time::timeout(HIT_TIMEOUT, shared.sandbox_call(&shared.top, VIEWPORT_SIZE, &[])).await else {
        return None;
    };
    let items = result.get("value").and_then(Value::as_array)?;
    let number = |index: usize| items.get(index).and_then(|v| v.get("value")).and_then(Value::as_f64);
    let (width, height) = (number(0)?, number(1)?);
    if width > 0.0 && height > 0.0 {
        shared.input.lock().unwrap().viewport = Some((width, height));
        Some((width, height))
    } else {
        None
    }
}

/// Whether `(x, y)` falls outside a viewport of `(width, height)`.
fn outside((width, height): (f64, f64), x: f64, y: f64) -> bool {
    x >= width || y >= height
}

/// The context under page point `(x, y)`, descending into iframes.
async fn route(shared: &Shared, x: f64, y: f64) -> Route {
    if !shared.has_child_frames() {
        let mut route = Route::top(&shared.top);
        let mut size = top_viewport(shared, false).await;
        if size.is_some_and(|size| outside(size, x, y)) {
            // The window may have grown since the size was read: clamping to the old size would click elsewhere.
            size = top_viewport(shared, true).await.or(size);
        }
        if let Some((width, height)) = size {
            route.width = width;
            route.height = height;
        }
        return route;
    }
    let mut route = Route::top(&shared.top);
    for _ in 0..MAX_FRAME_DEPTH {
        let (lx, ly) = (x - route.dx, y - route.dy);
        let Ok(Ok(result)) =
            tokio::time::timeout(HIT_TIMEOUT, shared.sandbox_call(&route.context, HIT_TEST, &[json!(lx), json!(ly)])).await
        else {
            break;
        };
        let Some(items) = result.get("value").and_then(Value::as_array) else { break };
        let number = |index: usize| items.get(index).and_then(|v| v.get("value")).and_then(Value::as_f64);
        if let (Some(width), Some(height)) = (number(0), number(1)) {
            route.width = width;
            route.height = height;
        }
        let Some(child) = items.get(2).and_then(window_context) else { break };
        if !shared.belongs(child) {
            break;
        }
        route = Route {
            context: FrameId::from(child),
            dx: route.dx + number(3).unwrap_or(0.0),
            dy: route.dy + number(4).unwrap_or(0.0),
            width: f64::INFINITY,
            height: f64::INFINITY,
        };
    }
    route
}

/// The context holding keyboard focus.
async fn focused(shared: &Shared) -> FrameId {
    if !shared.has_child_frames() {
        return shared.top.clone();
    }
    let mut context = shared.top.clone();
    for _ in 0..MAX_FRAME_DEPTH {
        let Ok(Ok(result)) = tokio::time::timeout(HIT_TIMEOUT, shared.sandbox_call(&context, FOCUSED, &[])).await else {
            break;
        };
        let Some(child) = window_context(&result) else { break };
        if !shared.belongs(child) {
            break;
        }
        context = FrameId::from(child);
    }
    context
}

/// Sends a held-back press on its own.
async fn flush(shared: &Shared) -> DriverResult<()> {
    let press = shared.input.lock().unwrap().press.take();
    match press {
        Some(press) => send_press(shared, press).await,
        None => Ok(()),
    }
}

async fn send_press(shared: &Shared, press: Press) -> DriverResult<()> {
    let mut actions: Vec<Value> = shared.input.lock().unwrap().move_to(&press.route.context, press.x, press.y).into_iter().collect();
    actions.push(button_action("pointerDown", press.button));
    perform(shared, &press.route.context, vec![mouse(actions)]).await
}

pub(crate) async fn pointer(shared: &Arc<Shared>, event: PointerEvent) -> DriverResult<()> {
    match event {
        PointerEvent::Move { x, y, .. } => {
            flush(shared).await?;
            let held = shared.input.lock().unwrap().held.clone();
            let route = match held {
                Some(route) => route,
                None => route(shared, x, y).await,
            };
            let (lx, ly) = route.local(x, y);
            let Some(step) = shared.input.lock().unwrap().move_to(&route.context, lx, ly) else { return Ok(()) };
            match perform_raw(shared, &route.context, vec![mouse(vec![step])]).await {
                Ok(()) => Ok(()),
                Err(error)
                    if error.code() == Some("move target out of bounds")
                        && route.context == shared.top
                        && !shared.has_child_frames() =>
                {
                    let Some((width, height)) = top_viewport(shared, true).await else {
                        return Err(map_perform_error(shared, &route.context, error));
                    };
                    let mut refreshed = Route::top(&shared.top);
                    refreshed.width = width;
                    refreshed.height = height;
                    let (rx, ry) = refreshed.local(x, y);
                    shared.input.lock().unwrap().at = None;
                    let Some(step) = shared.input.lock().unwrap().move_to(&refreshed.context, rx, ry) else {
                        return Ok(());
                    };
                    perform(shared, &refreshed.context, vec![mouse(vec![step])]).await
                }
                Err(error) => Err(map_perform_error(shared, &route.context, error)),
            }
        }
        PointerEvent::Down { x, y, button, .. } => {
            flush(shared).await?;
            let Some(button) = button_code(button) else { return Ok(()) };
            let route = route(shared, x, y).await;
            crate::focus::watch(shared, &route.context).await;
            let (lx, ly) = route.local(x, y);
            let seq = {
                let mut state = shared.input.lock().unwrap();
                state.seq += 1;
                let seq = state.seq;
                state.held = Some(route.clone());
                state.press = Some(Press { seq, at: Instant::now(), route, button, x: lx, y: ly });
                seq
            };
            let weak = Arc::downgrade(shared);
            tokio::spawn(async move {
                tokio::time::sleep(LONE_PRESS).await;
                let Some(shared) = weak.upgrade() else { return };
                let press = {
                    let mut state = shared.input.lock().unwrap();
                    match state.press.take() {
                        Some(press) if press.seq == seq => Some(press),
                        other => {
                            state.press = other;
                            None
                        }
                    }
                };
                if let Some(press) = press {
                    let _ = send_press(&shared, press).await;
                }
            });
            Ok(())
        }
        PointerEvent::Up { x, y, button, click_count, .. } => {
            let Some(button) = button_code(button) else { return Ok(()) };
            let press = {
                let mut state = shared.input.lock().unwrap();
                match state.press.take() {
                    Some(press) if press.button == button => {
                        state.held = None;
                        Some(press)
                    }
                    other => {
                        state.press = other;
                        None
                    }
                }
            };
            if let Some(press) = press {
                if click_count == 0 {
                    // Cancelling release for a press that was never sent to Firefox: drop it without clicking.
                    return Ok(());
                }
                let hold = press.at.elapsed().as_millis().min(MAX_HOLD_MS) as u64;
                let mut actions: Vec<Value> =
                    shared.input.lock().unwrap().move_to(&press.route.context, press.x, press.y).into_iter().collect();
                actions.extend(clicks(button, hold, click_count));
                return perform(shared, &press.route.context, vec![mouse(actions)]).await;
            }
            flush(shared).await?;
            let (held, held_seq) = {
                let state = shared.input.lock().unwrap();
                (state.held.clone(), state.seq)
            };
            let route = match held {
                Some(route) => route,
                None => route(shared, x, y).await,
            };
            let (x, y) = route.local(x, y);
            let target = (route.context.clone(), x, y);
            let mut actions = Vec::with_capacity(2);
            if shared.input.lock().unwrap().at.as_ref() != Some(&target) {
                actions.push(move_to(x, y, 0));
            }
            actions.push(button_action("pointerUp", button));
            let result = perform(shared, &route.context, vec![mouse(actions)]).await;
            if matches!(result, Ok(()) | Err(DriverError::Stale)) {
                let mut state = shared.input.lock().unwrap();
                // Keep `held` and `at` across transient failures so retries still move and release in the pressed
                // frame; clear `held` on `Stale` so a detached iframe cannot pin all future input.
                if state.seq == held_seq {
                    state.held = None;
                }
                if result.is_ok() {
                    state.at = Some(target);
                } else if state.at.as_ref().is_some_and(|(ctx, ..)| ctx == &route.context) {
                    state.at = None;
                }
            }
            result
        }
        PointerEvent::Wheel { x, y, delta_x, delta_y, .. } => {
            flush(shared).await?;
            let (dx, dy) = {
                let mut state = shared.input.lock().unwrap();
                let total = (delta_x + state.wheel.0, delta_y + state.wheel.1);
                let rounded = (total.0.round(), total.1.round());
                state.wheel = (total.0 - rounded.0, total.1 - rounded.1);
                rounded
            };
            if dx == 0.0 && dy == 0.0 {
                return Ok(());
            }
            let held = shared.input.lock().unwrap().held.clone();
            let route = match held {
                Some(route) => route,
                None => route(shared, x, y).await,
            };
            let (lx, ly) = route.local(x.round(), y.round());
            let scroll = json!({
                "type": "scroll",
                "x": lx.floor() as i64,
                "y": ly.floor() as i64,
                "deltaX": dx as i64,
                "deltaY": dy as i64,
                "duration": 0,
                "origin": "viewport",
            });
            perform(shared, &route.context, vec![json!({ "type": "wheel", "id": "wheel", "actions": [scroll] })]).await
        }
    }
}

/// The WebDriver key value for a DOM key: one code point as is, named keys from the WebDriver key table.
pub(crate) fn key_value(event: &KeyEvent) -> DriverResult<String> {
    let key = event.key.as_str();
    let code = event.code.as_str();
    if code.starts_with("Numpad") && key.chars().count() == 1 {
        let c = key.chars().next().unwrap_or_default();
        let numpad = match c {
            '0'..='9' => char::from_u32(0xE01A + (c as u32 - '0' as u32)),
            '*' => Some('\u{E024}'),
            '+' => Some('\u{E025}'),
            ',' => Some('\u{E026}'),
            '-' => Some('\u{E027}'),
            '.' => Some('\u{E028}'),
            '/' => Some('\u{E029}'),
            _ => None,
        };
        if let Some(numpad) = numpad {
            return Ok(numpad.to_string());
        }
    }
    let named = match key {
        "Shift" => Some(if code == "ShiftRight" { '\u{E050}' } else { '\u{E008}' }),
        "Control" => Some(if code == "ControlRight" { '\u{E051}' } else { '\u{E009}' }),
        "Alt" => Some(if code == "AltRight" { '\u{E052}' } else { '\u{E00A}' }),
        "Meta" => Some(if code == "MetaRight" { '\u{E053}' } else { '\u{E03D}' }),
        // WebDriver's U+E006 is Return (code "Enter"); U+E007 is the keypad's Enter (code "NumpadEnter").
        "Enter" => Some(if code == "NumpadEnter" { '\u{E007}' } else { '\u{E006}' }),
        "Cancel" => Some('\u{E001}'),
        "Help" => Some('\u{E002}'),
        "Backspace" => Some('\u{E003}'),
        "Tab" => Some('\u{E004}'),
        "Clear" => Some('\u{E005}'),
        "Pause" => Some('\u{E00B}'),
        "Escape" => Some('\u{E00C}'),
        "PageUp" => Some('\u{E00E}'),
        "PageDown" => Some('\u{E00F}'),
        "End" => Some('\u{E010}'),
        "Home" => Some('\u{E011}'),
        "ArrowLeft" => Some('\u{E012}'),
        "ArrowUp" => Some('\u{E013}'),
        "ArrowRight" => Some('\u{E014}'),
        "ArrowDown" => Some('\u{E015}'),
        "Insert" => Some('\u{E016}'),
        "Delete" => Some('\u{E017}'),
        "CapsLock" => return Err(DriverError::Unsupported("the CapsLock key")),
        "ContextMenu" => return Err(DriverError::Unsupported("the ContextMenu key")),
        _ => None,
    };
    if let Some(named) = named {
        return Ok(named.to_string());
    }
    if let Some(number) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
        && (1..=12).contains(&number)
    {
        return Ok(char::from_u32(0xE031 + number - 1).unwrap_or_default().to_string());
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(c.to_string()),
        _ => Err(DriverError::Unsupported("this key")),
    }
}

pub(crate) async fn key(shared: &Arc<Shared>, event: &KeyEvent) -> DriverResult<()> {
    flush(shared).await?;
    let value = key_value(event)?;
    let context = focused(shared).await;
    crate::focus::watch(shared, &context).await;
    let guard = crate::focus::lock_keys(shared, &context).await;
    let armed = crate::focus::arm(shared, &context, event).await;
    let kind = if event.down { "keyDown" } else { "keyUp" };
    let _guard = perform_keys(shared, &context, vec![keyboard(vec![json!({ "type": kind, "value": value })])], guard).await?;
    if let Some(token) = armed {
        crate::focus::activate(shared, &context, &token).await;
    }
    Ok(())
}

pub(crate) async fn insert_text(shared: &Arc<Shared>, text: &str) -> DriverResult<()> {
    flush(shared).await?;
    let context = focused(shared).await;
    crate::focus::watch(shared, &context).await;
    let inserted = shared.sandbox_call(&context, INSERT_TEXT, &[json!(text)]).await;
    if matches!(&inserted, Ok(result) if result.get("value") == Some(&Value::Bool(true))) {
        return Ok(());
    }
    let mut actions = Vec::new();
    for c in text.chars() {
        let value = match c {
            '\n' | '\r' => '\u{E006}'.to_string(),
            '\t' => '\u{E004}'.to_string(),
            c => c.to_string(),
        };
        actions.push(json!({ "type": "keyDown", "value": value }));
        actions.push(json!({ "type": "keyUp", "value": value }));
    }
    if actions.is_empty() {
        return Ok(());
    }
    let guard = crate::focus::lock_keys(shared, &context).await;
    perform_keys(shared, &context, vec![keyboard(actions)], guard).await.map(|_| ())
}

pub(crate) async fn drag(
    shared: &Arc<Shared>,
    from: (f64, f64),
    to: (f64, f64),
    steps: &[PointerStep],
    _modifiers: Modifiers,
) -> DragDelivery {
    if let Err(err) = flush(shared).await {
        return DragDelivery::NotSent(err);
    }
    {
        let mut state = shared.input.lock().unwrap();
        state.held = None;
        state.at = Some((FrameId::from(""), f64::NAN, f64::NAN));
    }
    let route = route(shared, from.0, from.1).await;
    let (fx, fy) = route.local(from.0, from.1);
    let (tx, ty) = route.local(to.0, to.1);
    let draggable = shared
        .sandbox_call(&route.context, DRAGGABLE, &[json!(fx), json!(fy)])
        .await
        .map(|result| result.get("value") == Some(&Value::Bool(true)))
        .unwrap_or(false);
    if !draggable {
        let mut actions = vec![move_to(fx, fy, 0), button_action("pointerDown", 0)];
        for step in steps {
            let (x, y) = route.local(step.x, step.y);
            actions.push(move_to(x, y, step.delay_ms.max(0.0).round() as u64));
        }
        actions.push(move_to(tx, ty, 0));
        actions.push(button_action("pointerUp", 0));
        return match perform(shared, &route.context, vec![mouse(actions)]).await {
            Ok(()) => DragDelivery::Acked(DragOutcome::NotDraggable),
            Err(err @ (DriverError::Unsupported(_) | DriverError::Refused(_) | DriverError::Stale)) => {
                DragDelivery::NotSent(err)
            }
            Err(err) => DragDelivery::Uncertain { err, button_may_be_held: true },
        };
    }
    if let Err(err) = perform(shared, &route.context, vec![mouse(vec![move_to(fx, fy, 0)])]).await {
        return DragDelivery::NotSent(err);
    }
    // Synthetic HTML5 drag dispatches DragEvents only and never presses a mouse button.
    let end = if shared.has_child_frames() { self::route(shared, to.0, to.1).await } else { route.clone() };
    let outcome = if end.context == route.context {
        match shared
            .sandbox_call(&route.context, SYNTHETIC_DRAG, &[json!(fx), json!(fy), json!(tx), json!(ty)])
            .await
        {
            Ok(outcome) => outcome.get("value").and_then(Value::as_str).unwrap_or_default().to_string(),
            Err(err @ (DriverError::Unsupported(_) | DriverError::Refused(_))) => return DragDelivery::NotSent(err),
            Err(err) => return DragDelivery::Uncertain { err, button_may_be_held: false },
        }
    } else {
        match cross_frame_drag(shared, &route, &end, (fx, fy), to).await {
            Ok(outcome) => outcome,
            Err(delivery) => return delivery,
        }
    };
    let (ex, ey) = end.local(to.0, to.1);
    if let Err(err) = perform(shared, &end.context, vec![mouse(vec![move_to(ex, ey, 0)])]).await {
        return DragDelivery::Uncertain { err, button_may_be_held: false };
    }
    match drag_outcome(&outcome) {
        Ok(outcome) => DragDelivery::Acked(outcome),
        // `dragstart` already fired for cancelled/rejected drops, so the page may have observed the drag.
        Err(err) => DragDelivery::Uncertain { err, button_may_be_held: false },
    }
}

/// A drag whose drop target is in another document than its source: each document gets its own `DataTransfer`, the
/// target's carrying the data the source's `dragstart` set (files aside).
async fn cross_frame_drag(shared: &Shared, from: &Route, to: &Route, (fx, fy): (f64, f64), page_to: (f64, f64)) -> Result<String, DragDelivery> {
    let started = match shared.sandbox_call(&from.context, DRAG_START, &[json!(fx), json!(fy)]).await {
        Ok(started) => started,
        Err(err @ (DriverError::Unsupported(_) | DriverError::Refused(_))) => return Err(DragDelivery::NotSent(err)),
        Err(err) => return Err(DragDelivery::Uncertain { err, button_may_be_held: false }),
    };
    let items: Vec<String> = started
        .get("value")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|item| item.get("value").and_then(Value::as_str).unwrap_or_default().to_string()).collect())
        .unwrap_or_default();
    let Some((status, rest)) = items.split_first() else { return Ok(String::new()) };
    if status != "started" {
        return Ok(status.clone());
    }
    let (effect, data) = rest.split_first().map(|(effect, data)| (effect.clone(), data.to_vec())).unwrap_or_default();
    let (tx, ty) = to.local(page_to.0, page_to.1);
    let dropped = shared.sandbox_call(&to.context, DRAG_DROP, &[json!(tx), json!(ty), json!(effect), json!(data)]).await;
    // Synthetic `dragend` does not need WebDriver pointer bounds; keep drops outside the source frame unclamped.
    let (sx, sy) = from.local_unclamped(page_to.0, page_to.1);
    let ended = shared.sandbox_call(&from.context, DRAG_END, &[json!(sx), json!(sy)]).await;
    // `dragstart` already ran on the source, so any failure in drop or dragend is uncertain.
    let dropped = dropped.map_err(|err| DragDelivery::Uncertain { err, button_may_be_held: false })?;
    ended.map_err(|err| DragDelivery::Uncertain { err, button_may_be_held: false })?;
    Ok(dropped.get("value").and_then(Value::as_str).unwrap_or_default().to_string())
}

/// What the drag scripts answered, as the caller sees it: a drop the page cancelled or didn't accept is an error, not a
/// drop.
fn drag_outcome(outcome: &str) -> DriverResult<DragOutcome> {
    match outcome {
        "dropped" => Ok(DragOutcome::Dropped),
        "not-draggable" => Ok(DragOutcome::NotDraggable),
        "cancelled" => Err(DriverError::Refused("the page cancelled the drag".into())),
        "rejected" => Err(DriverError::Refused("nothing under the drop point accepted the drop".into())),
        _ => Err(DriverError::Protocol("unexpected drag outcome".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: &str, code: &str) -> KeyEvent {
        KeyEvent { down: true, key: key.into(), code: code.into(), text: String::new(), modifiers: Modifiers::NONE, mac: false }
    }

    #[test]
    fn keys_map_to_webdriver_values() {
        let value = |k: &str, c: &str| key_value(&key(k, c)).unwrap();
        assert_eq!(value("a", "KeyA"), "a");
        assert_eq!(value("A", "KeyA"), "A");
        assert_eq!(value(" ", "Space"), " ");
        assert_eq!(value("é", ""), "é");
        assert_eq!(value("Enter", "Enter"), "\u{E006}");
        assert_eq!(value("Enter", "NumpadEnter"), "\u{E007}");
        assert_eq!(value("Shift", "ShiftLeft"), "\u{E008}");
        assert_eq!(value("Shift", "ShiftRight"), "\u{E050}");
        assert_eq!(value("Meta", "MetaLeft"), "\u{E03D}");
        assert_eq!(value("Control", "ControlRight"), "\u{E051}");
        assert_eq!(value("ArrowLeft", "ArrowLeft"), "\u{E012}");
        assert_eq!(value("Backspace", "Backspace"), "\u{E003}");
        assert_eq!(value("F1", "F1"), "\u{E031}");
        assert_eq!(value("F12", "F12"), "\u{E03C}");
        assert_eq!(value("7", "Numpad7"), "\u{E021}");
        assert!(matches!(key_value(&key("CapsLock", "CapsLock")), Err(DriverError::Unsupported(_))));
        assert!(matches!(key_value(&key("ContextMenu", "ContextMenu")), Err(DriverError::Unsupported(_))));
        assert!(matches!(key_value(&key("AudioVolumeUp", "")), Err(DriverError::Unsupported(_))));
    }

    #[test]
    fn only_accepted_drops_count_as_dropped() {
        assert_eq!(drag_outcome("dropped").unwrap(), DragOutcome::Dropped);
        assert_eq!(drag_outcome("not-draggable").unwrap(), DragOutcome::NotDraggable);
        assert!(matches!(drag_outcome("rejected"), Err(DriverError::Refused(_))));
        assert!(matches!(drag_outcome("cancelled"), Err(DriverError::Refused(_))));
        assert!(matches!(drag_outcome(""), Err(DriverError::Protocol(_))));
    }

    #[test]
    fn fallback_drag_scripts_set_spec_event_fields() {
        assert!(SYNTHETIC_DRAG.contains("cancelable: type !== \"dragend\""));
        assert!(!SYNTHETIC_DRAG.contains("cancelable: true"));
        assert!(DRAG_START.contains("cancelable: true"));
        assert!(DRAG_DROP.contains("cancelable: true"));
        assert!(DRAG_END.contains("cancelable: false"));

        for (name, script) in [
            ("SYNTHETIC_DRAG", SYNTHETIC_DRAG),
            ("DRAG_START", DRAG_START),
            ("DRAG_DROP", DRAG_DROP),
            ("DRAG_END", DRAG_END),
        ] {
            for needle in [
                "document.defaultView",
                "view: v",
                "mozInnerScreenX",
                "mozInnerScreenY",
                "screenX: Math.round(ox + ",
                "screenY: Math.round(oy + ",
            ] {
                assert!(script.contains(needle), "{name} missing {needle}");
            }
        }
    }

    #[test]
    fn routes_keep_points_in_the_viewport() {
        let route = Route { context: FrameId::from("c"), dx: 100.0, dy: 50.0, width: 300.0, height: 150.0 };
        assert_eq!(route.local(150.0, 60.0), (50.0, 10.0));
        assert_eq!(route.local(10.0, 10.0), (0.0, 0.0));
        assert_eq!(route.local(1000.0, 1000.0), (299.0, 149.0));
        assert_eq!(Route::top(&FrameId::from("t")).local(5000.0, -3.0), (5000.0, 0.0));
    }

    #[test]
    fn routes_leave_cross_frame_drag_end_points_unclamped() {
        let route = Route { context: FrameId::from("c"), dx: 100.0, dy: 200.0, width: 300.0, height: 150.0 };
        assert_eq!(route.local_unclamped(120.0, 50.0), (20.0, -150.0));
        assert_eq!(route.local_unclamped(25.0, 50.0), (-75.0, -150.0));
        assert_eq!(route.local_unclamped(500.0, 400.0), (400.0, 200.0));
    }

    #[test]
    fn a_click_count_repeats_the_click_in_one_sequence() {
        let types = |hold, count| {
            clicks(0, hold, count).into_iter().map(|a| a["type"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        // Zero hold stays fast and deterministic with no pause between clicks.
        assert_eq!(types(0, 1), ["pointerDown", "pause", "pointerUp"]);
        assert_eq!(types(0, 0), ["pointerDown", "pause", "pointerUp"]);
        assert_eq!(types(0, 3).len(), 9);
        assert_eq!(types(0, 3)[6..], ["pointerDown", "pause", "pointerUp"]);
        assert!(clicks(2, 0, 2).iter().all(|a| a["type"] == "pause" && a["duration"] == 0 || a["button"] == 2));

        // A single held click keeps its exact hold and adds no trailing pause.
        for count in [0, 1] {
            let seq = clicks(0, 40, count);
            assert_eq!(seq.len(), 3);
            assert_eq!(seq[0]["type"], "pointerDown");
            assert_eq!(seq[1]["duration"], 40);
            assert_eq!(seq[2]["type"], "pointerUp");
        }

        // Repeated held clicks add a 70..=140 ms gap between clicks and vary subsequent holds within ±25%.
        let expected = [
            "pointerDown", "pause", "pointerUp", "pause",
            "pointerDown", "pause", "pointerUp", "pause",
            "pointerDown", "pause", "pointerUp",
        ];
        for _ in 0..32 {
            let seq = clicks(2, 40, 3);
            let actual: Vec<&str> = seq.iter().map(|a| a["type"].as_str().unwrap()).collect();
            assert_eq!(actual, expected);
            assert_eq!(seq.last().unwrap()["type"], "pointerUp");
            assert!(seq.iter().all(|a| a["type"] == "pause" || a["button"] == 2));
            assert_eq!(seq[1]["duration"].as_u64(), Some(40));
            for gap in [3, 7] {
                let ms = seq[gap]["duration"].as_u64().unwrap();
                assert!((70..=140).contains(&ms), "inter-click pause {ms} ms out of 70..=140");
            }
            for hold_idx in [5, 9] {
                let ms = seq[hold_idx]["duration"].as_u64().unwrap();
                assert!((30..=50).contains(&ms), "varied hold {ms} ms out of 30..=50");
            }
        }

        // Short positive holds still keep subsequent holds at or above 20 ms.
        let short = clicks(0, 10, 2);
        assert_eq!(short.len(), 7);
        assert_eq!(short[1]["duration"].as_u64(), Some(10));
        assert!((70..=140).contains(&short[3]["duration"].as_u64().unwrap()));
        assert_eq!(short[5]["duration"].as_u64(), Some(20));
        assert_eq!(short.last().unwrap()["type"], "pointerUp");
    }

    #[test]
    fn points_past_a_cached_viewport_are_outside() {
        assert!(!outside((500.0, 400.0), 0.0, 0.0));
        assert!(!outside((500.0, 400.0), 499.0, 399.5));
        assert!(outside((500.0, 400.0), 959.0, 728.0));
        assert!(outside((500.0, 400.0), 500.0, 10.0));
        assert!(outside((500.0, 400.0), 10.0, 400.0));
    }

    #[test]
    fn buttons() {
        assert_eq!(button_code(MouseButton::Left), Some(0));
        assert_eq!(button_code(MouseButton::Middle), Some(1));
        assert_eq!(button_code(MouseButton::Right), Some(2));
        assert_eq!(button_code(MouseButton::Back), Some(3));
        assert_eq!(button_code(MouseButton::Forward), Some(4));
        assert_eq!(button_code(MouseButton::None), None);
    }
}
