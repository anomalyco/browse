//! CDP input translation: maps DOM `KeyEvent` / `PointerEvent` to CDP `Input.dispatchKeyEvent` /
//! `Input.dispatchMouseEvent` parameters (Windows virtual key codes, key location, macOS editing commands).

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use browse_core::{
    CallOptions, DragDelivery, DragOutcome, DriverError, DriverResult, Evaluated, FrameId, KeyEvent, Modifiers,
    MouseButton, PointerEvent, PointerStep, Realm, Returns, TabDriver, World,
};

use crate::wire::map_cdp_error;
use serde_json::{Value, json};

/// A held-button move slower than this ends a drag's path early: hidden tabs where a field has had focus answer each
/// move in ~1 s instead of a few ms, so a full path would outlast the call's timeout before the drop.
const SLOW_DRAG_MOVE: Duration = Duration::from_millis(250);
/// Major-axis distance (CSS px) past which Chromium's drag-start hysteresis fires at any angle, including after
/// subpixel rounding.
const DRAG_START_THRESHOLD_PX: f64 = 6.0;
/// Short probe window for `Input.dragIntercepted` right after the first move past `DRAG_START_THRESHOLD_PX`, folded
/// into the next step's own delay when present.
const DRAG_INTERCEPT_PROBE: Duration = Duration::from_millis(25);
/// Total post-threshold grace window before disarming drag interception on a fast drag.
const DRAG_INTERCEPT_GRACE: Duration = Duration::from_millis(50);
/// Extended post-threshold grace window when a held move exceeded `SLOW_DRAG_MOVE` (e.g. a throttled hidden tab).
const DRAG_INTERCEPT_SLOW_GRACE: Duration = Duration::from_millis(150);
/// Brief pause before `drop` on paced (non-zero-delay) HTML5 drags so `dragOver` and `drop` do not land back-to-back.
const DRAG_DROP_SETTLE: Duration = Duration::from_millis(35);
/// How long to wait for a compositor-flush screenshot before probing pointer routing anyway.
const HIT_FLUSH_WAIT: Duration = Duration::from_millis(150);
/// Minimum interval between compositor-flush screenshots, whether or not the prior flush finished.
const HIT_FLUSH_NUDGE: Duration = Duration::from_millis(600);
/// Maximum compositor-flush screenshots issued during one hit-test sync.
const HIT_FLUSH_MAX: usize = 8;
/// How long to wait for a probe `mouseMoved` ack (hidden tabs can stall it until `BeginMainFrame`).
const HIT_MOVE_WAIT: Duration = Duration::from_millis(40);
/// Pause between failed routing probes before checking the target frame again.
const HIT_POLL_GAP: Duration = Duration::from_millis(25);
/// Frame-local CSS pixel tolerance for matching `clientX`/`clientY` (covers subpixel offset and integer rounding).
const HIT_COORD_TOL: f64 = 2.0;
/// Minimum primary-axis retry nudge (CSS px); exceeds `HIT_COORD_TOL` with rounding slack so it cannot satisfy a probe.
const HIT_NUDGE_MIN_PX: f64 = 5.0;
static HIT_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
static DRAG_INTERCEPT_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_fatal_sync_error(err: &DriverError) -> bool {
    matches!(
        err,
        DriverError::Closed(_) | DriverError::Stale | DriverError::ProtectedUi { .. }
            | DriverError::Unattachable(_) | DriverError::Interrupted { .. } | DriverError::Refused(_)
    )
}

fn arrival_matches((ox, oy): (f64, f64), (ex, ey): (f64, f64)) -> bool {
    ox.is_finite() && oy.is_finite() && ex.is_finite() && ey.is_finite()
        && (ox - ex).abs() <= HIT_COORD_TOL && (oy - ey).abs() <= HIT_COORD_TOL
}

fn mix_u64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn step_axis(coord: f64, mag: f64, prefer_neg: bool, limit: Option<f64>) -> f64 {
    let upper = limit.map(|m| (m - 1.0).max(0.0)).unwrap_or(f64::INFINITY);
    let base = coord.clamp(0.0, upper);
    let (neg, pos) = ((base - mag).round(), (base + mag).round());
    let (first, second) = if prefer_neg { (neg, pos) } else { (pos, neg) };
    if (0.0..=upper).contains(&first) { first }
    else if (0.0..=upper).contains(&second) { second }
    else if base >= upper - base { 0.0 } else { upper.floor() }
}

/// Picks a varied whole-pixel 2D offset (`5..=9` px major, `2..=6` px minor) strictly outside `HIT_COORD_TOL`, kept
/// non-negative and inside `bounds` (viewport width, height) when known.
fn nudge_point((x, y): (f64, f64), bounds: Option<(f64, f64)>, bits: u64) -> (f64, f64) {
    let (major, minor) = (HIT_NUDGE_MIN_PX + (bits % 5) as f64, (2 + ((bits >> 8) % 5)) as f64);
    let (mx, my) = if (bits >> 16) & 1 == 0 { (major, minor) } else { (minor, major) };
    (step_axis(x, mx, (bits >> 17) & 1 == 0, bounds.map(|b| b.0)), step_axis(y, my, (bits >> 18) & 1 == 0, bounds.map(|b| b.1)))
}

fn parse_probe_poll(value: &Value) -> DriverResult<Option<(f64, f64, u64)>> {
    if value == &Value::Bool(false) {
        return Ok(None);
    }
    if let Some([cx, cy, seq]) = value.as_array().map(Vec::as_slice)
        && let (Some(cx), Some(cy), Some(seq)) = (cx.as_f64(), cy.as_f64(), seq.as_u64())
    {
        return Ok(Some((cx, cy, seq)));
    }
    Err(DriverError::Stale)
}

/// Polls a probe `mouseMoved` in-place so it is queued in exact call order, parking stalled acks in `moves`.
/// Returns `true` when the ack arrived within `wait`, or `false` when the stalled ack was parked.
async fn queue_probe_move(cdp: Arc<dyn crate::Cdp>, params: Value, wait: Duration, moves: &mut tokio::task::JoinSet<DriverResult<()>>) -> DriverResult<bool> {
    let mut fut = Box::pin(async move { cdp.send("Input.dispatchMouseEvent", params, None).await.map(|_| ()).map_err(map_cdp_error) });
    match tokio::time::timeout(wait, &mut fut).await {
        Ok(res) => res.map(|()| true),
        Err(_) => { moves.spawn(fut); Ok(false) }
    }
}

/// Whether `frame` or any of its ancestors runs in a separate CDP child session (an out-of-process iframe).
/// Returns `DriverError::Stale` if `frame` or any ancestor is missing from frame metadata (detached).
fn is_oopif(shared: &crate::Shared, frame: &FrameId) -> DriverResult<bool> {
    let st = shared.state.lock().unwrap();
    let mut current = Some(frame);
    let mut oopif = false;
    for _ in 0..32 {
        let Some(id) = current else { return Ok(oopif) };
        let Some(entry) = st.frames.get(id) else { return Err(DriverError::Stale) };
        oopif |= entry.session.is_some();
        current = entry.frame.parent.as_ref();
    }
    Err(DriverError::Stale)
}

async fn stop_hit_probe(shared: &crate::Shared, cdp: &dyn crate::Cdp, frame: &FrameId, stop_js: &str) {
    let target = {
        let st = shared.state.lock().unwrap();
        st.frames.get(frame).and_then(|entry| {
            let ctx = *st.isolated_worlds.get(&(frame.clone(), entry.frame.document))?;
            Some((ctx, entry.session.clone()))
        })
    };
    let Some((ctx, session)) = target else { return };
    let params = json!({ "expression": stop_js, "contextId": ctx, "returnByValue": true, "awaitPromise": false, "generatePreview": false });
    let _ = tokio::time::timeout(Duration::from_millis(200), cdp.send("Runtime.evaluate", params, session.as_deref())).await;
}

/// Best-effort cleanup for the isolated-world hit-test listener, including on future cancellation.
struct ProbeGuard {
    shared: Arc<crate::Shared>,
    frame: FrameId,
    stop_js: String,
    active: bool,
}

impl ProbeGuard {
    async fn disarm(&mut self, cdp: &dyn crate::Cdp) {
        if self.active {
            stop_hit_probe(&self.shared, cdp, &self.frame, &self.stop_js).await;
            self.active = false;
        }
    }
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        if self.active
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let (shared, frame, stop_js) = (self.shared.clone(), self.frame.clone(), std::mem::take(&mut self.stop_js));
            rt.spawn(async move {
                let cdp = shared.cdp.clone();
                stop_hit_probe(&shared, cdp.as_ref(), &frame, &stop_js).await;
            });
        }
    }
}

/// Best-effort, ownership-scoped cleanup for `Input.setInterceptDrags`, including on future cancellation.
/// Both arm and disarm hold `owner` across the CDP RPC so a cancelled drag's cleanup cannot disable a newer drag.
struct InterceptDragsGuard {
    cdp: Arc<dyn crate::Cdp>,
    owner: Arc<tokio::sync::Mutex<Option<u64>>>,
    token: u64,
    active: bool,
}

impl InterceptDragsGuard {
    async fn arm(cdp: Arc<dyn crate::Cdp>, owner: Arc<tokio::sync::Mutex<Option<u64>>>) -> Self {
        let token = DRAG_INTERCEPT_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut slot = owner.lock().await;
        *slot = Some(token);
        let guard = Self { cdp: cdp.clone(), owner: owner.clone(), token, active: true };
        let _ = cdp.send("Input.setInterceptDrags", json!({ "enabled": true }), None).await;
        guard
    }

    async fn disarm(&mut self) {
        if !self.active {
            return;
        }
        let mut slot = self.owner.lock().await;
        if *slot == Some(self.token) {
            let _ = self.cdp.send("Input.setInterceptDrags", json!({ "enabled": false }), None).await;
            *slot = None;
        }
        self.active = false;
    }
}

impl Drop for InterceptDragsGuard {
    fn drop(&mut self) {
        if self.active
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let cdp = self.cdp.clone();
            let owner = self.owner.clone();
            let token = self.token;
            rt.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(1), async {
                    let mut slot = owner.lock().await;
                    if *slot == Some(token) {
                        let _ = cdp.send("Input.setInterceptDrags", json!({ "enabled": false }), None).await;
                        *slot = None;
                    }
                })
                .await;
            });
        }
    }
}

enum DragPhase {
    Pointer {
        crossed_at: Option<tokio::time::Instant>,
        probe_pending: bool,
    },
    Html5 {
        data: Value,
        entered: bool,
        overed_to: bool,
    },
}

fn drag_axis_distance(from: (f64, f64), pt: (f64, f64)) -> f64 {
    (pt.0 - from.0).abs().max((pt.1 - from.1).abs())
}

/// Returns a single point strictly between `from` and `to` along `(to - from)` at `DRAG_START_THRESHOLD_PX` on the
/// major axis, or `None` when `to` is already within that distance (including `from == to`) or non-finite.
fn collinear_drag_step(from: (f64, f64), to: (f64, f64)) -> Option<(f64, f64)> {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let major = dx.abs().max(dy.abs());
    if !major.is_finite() || major <= DRAG_START_THRESHOLD_PX {
        return None;
    }
    let t = DRAG_START_THRESHOLD_PX / major;
    Some((from.0 + dx * t, from.1 + dy * t))
}

fn step_delay(delay_ms: f64) -> Duration {
    if delay_ms.is_finite() && delay_ms > 0.0 {
        Duration::from_micros((delay_ms * 1000.0) as u64)
    } else {
        Duration::ZERO
    }
}

async fn wait_drag_data(
    shared: &crate::Shared,
    rx: &mut tokio::sync::watch::Receiver<u64>,
    wait: Duration,
) -> Option<Value> {
    if let Some(data) = shared.state.lock().unwrap().drag_data.clone() {
        return Some(data);
    }
    if wait.is_zero() {
        return None;
    }
    let _ = tokio::time::timeout(wait, rx.wait_for(|_| shared.state.lock().unwrap().drag_data.is_some())).await;
    shared.state.lock().unwrap().drag_data.clone()
}

fn mouse_move_params(x: f64, y: f64, buttons: i64, modifiers: Modifiers) -> Value {
    json!({
        "type": "mouseMoved",
        "x": x,
        "y": y,
        "button": pressed_button(buttons),
        "buttons": buttons,
        "modifiers": modifiers.bits() as i64,
        // A real pointer only reports pressure while a button is held down.
        "force": if buttons != 0 { 0.5 } else { 0.0 },
    })
}

pub(crate) fn button_bit(button: MouseButton) -> i64 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
        MouseButton::Back => 8,
        MouseButton::Forward => 16,
        MouseButton::None => 0,
    }
}

pub(crate) fn pressed_button(buttons: i64) -> &'static str {
    if buttons & 1 != 0 {
        "left"
    } else if buttons & 2 != 0 {
        "right"
    } else if buttons & 4 != 0 {
        "middle"
    } else if buttons & 8 != 0 {
        "back"
    } else if buttons & 16 != 0 {
        "forward"
    } else {
        "none"
    }
}

pub(crate) fn windows_vk(code: &str, key: &str) -> (i64, i64) {
    let named = match code {
        "Enter" => Some((13, 0)),
        "Tab" => Some((9, 0)),
        "Backspace" => Some((8, 0)),
        "Escape" => Some((27, 0)),
        "Delete" => Some((46, 0)),
        "Insert" => Some((45, 0)),
        "Home" => Some((36, 0)),
        "End" => Some((35, 0)),
        "PageUp" => Some((33, 0)),
        "PageDown" => Some((34, 0)),
        "ArrowLeft" => Some((37, 0)),
        "ArrowUp" => Some((38, 0)),
        "ArrowRight" => Some((39, 0)),
        "ArrowDown" => Some((40, 0)),
        "Space" => Some((32, 0)),
        "CapsLock" => Some((20, 0)),
        "ContextMenu" => Some((93, 0)),
        "ShiftLeft" => Some((16, 1)),
        "ShiftRight" => Some((16, 2)),
        "ControlLeft" => Some((17, 1)),
        "ControlRight" => Some((17, 2)),
        "AltLeft" => Some((18, 1)),
        "AltRight" => Some((18, 2)),
        "MetaLeft" => Some((91, 1)),
        "MetaRight" => Some((92, 2)),
        "Backquote" => Some((192, 0)),
        "Minus" => Some((189, 0)),
        "Equal" => Some((187, 0)),
        "BracketLeft" => Some((219, 0)),
        "BracketRight" => Some((221, 0)),
        "Backslash" => Some((220, 0)),
        "Semicolon" => Some((186, 0)),
        "Quote" => Some((222, 0)),
        "Comma" => Some((188, 0)),
        "Period" => Some((190, 0)),
        "Slash" => Some((191, 0)),
        "IntlBackslash" => Some((226, 0)),
        _ => None,
    };
    if let Some(pair) = named {
        return pair;
    }
    if let Some(rest) = code.strip_prefix("Key")
        && let Some(c) = rest.chars().next()
        && rest.len() == 1
    {
        return (c.to_ascii_uppercase() as i64, 0);
    }
    if let Some(rest) = code.strip_prefix("Digit")
        && let Some(c) = rest.chars().next()
        && rest.len() == 1
    {
        return (c as i64, 0);
    }
    if let Some(number) = code.strip_prefix('F').and_then(|n| n.parse::<i64>().ok())
        && (1..=24).contains(&number)
    {
        return (111 + number, 0);
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii() => (c.to_ascii_uppercase() as i64, 0),
        _ => (0, 0),
    }
}

/// macOS editing commands Chrome needs alongside key events for shortcuts to act on text fields.
fn mac_command(modifiers: Modifiers, code: &str) -> Option<&'static str> {
    let shift = modifiers.contains(Modifiers::SHIFT);
    let meta = modifiers.contains(Modifiers::META);
    let alt = modifiers.contains(Modifiers::ALT);
    Some(match (meta, alt, shift, code) {
        (true, false, false, "KeyA") => "selectAll",
        (true, false, false, "KeyC") => "copy",
        (true, false, false, "KeyX") => "cut",
        (true, false, false, "KeyV") => "paste",
        (true, false, false, "KeyZ") => "undo",
        (true, false, true, "KeyZ") => "redo",
        (true, false, false, "Backspace") => "deleteToBeginningOfLine",
        (false, true, false, "Backspace") => "deleteWordBackward",
        (true, false, false, "ArrowLeft") => "moveToBeginningOfLine",
        (true, false, false, "ArrowRight") => "moveToEndOfLine",
        (true, false, true, "ArrowLeft") => "moveToBeginningOfLineAndModifySelection",
        (true, false, true, "ArrowRight") => "moveToEndOfLineAndModifySelection",
        (true, false, false, "ArrowUp") => "moveToBeginningOfDocument",
        (true, false, false, "ArrowDown") => "moveToEndOfDocument",
        (false, true, false, "ArrowLeft") => "moveWordLeft",
        (false, true, false, "ArrowRight") => "moveWordRight",
        _ => return None,
    })
}

/// The character a physical key produces without Shift, for CDP `unmodifiedText`: the US layout's for ASCII text, and
/// the lowercase letter for a letter of another layout (Cyrillic `А` on `KeyF` is `а`, not `f`).
fn unmodified_text<'a>(code: &str, text: &'a str) -> Cow<'a, str> {
    if text.is_empty() {
        return Cow::Borrowed("");
    }
    if !text.is_ascii() {
        let mut chars = text.chars();
        return match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_alphabetic() => {
                let mut lower = c.to_lowercase();
                match (lower.next(), lower.next()) {
                    (Some(l), None) => Cow::Owned(l.to_string()),
                    _ => Cow::Borrowed(text),
                }
            }
            _ => Cow::Borrowed(text),
        };
    }
    Cow::Borrowed(match code {
        "KeyA" => "a",
        "KeyB" => "b",
        "KeyC" => "c",
        "KeyD" => "d",
        "KeyE" => "e",
        "KeyF" => "f",
        "KeyG" => "g",
        "KeyH" => "h",
        "KeyI" => "i",
        "KeyJ" => "j",
        "KeyK" => "k",
        "KeyL" => "l",
        "KeyM" => "m",
        "KeyN" => "n",
        "KeyO" => "o",
        "KeyP" => "p",
        "KeyQ" => "q",
        "KeyR" => "r",
        "KeyS" => "s",
        "KeyT" => "t",
        "KeyU" => "u",
        "KeyV" => "v",
        "KeyW" => "w",
        "KeyX" => "x",
        "KeyY" => "y",
        "KeyZ" => "z",
        "Digit0" => "0",
        "Digit1" => "1",
        "Digit2" => "2",
        "Digit3" => "3",
        "Digit4" => "4",
        "Digit5" => "5",
        "Digit6" => "6",
        "Digit7" => "7",
        "Digit8" => "8",
        "Digit9" => "9",
        "Backquote" => "`",
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" => "\\",
        "Semicolon" => ";",
        "Quote" => "'",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        _ => text,
    })
}

pub(crate) fn key_event_params(event: &KeyEvent) -> Value {
    let (vk, location) = windows_vk(&event.code, &event.key);
    let modifiers = event.modifiers.bits() as i64;
    if !event.down {
        return json!({
            "type": "keyUp",
            "modifiers": modifiers,
            "key": event.key,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
            "code": event.code,
            "location": location,
        });
    }
    let has_shortcut_mod = event.modifiers.contains(Modifiers::CONTROL)
        || event.modifiers.contains(Modifiers::ALT)
        || event.modifiers.contains(Modifiers::META);
    let text = if has_shortcut_mod { "" } else { event.text.as_str() };
    let mut params = json!({
        "type": if text.is_empty() { "rawKeyDown" } else { "keyDown" },
        "modifiers": modifiers,
        "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk,
        "code": event.code,
        "key": event.key,
        "text": text,
        "unmodifiedText": unmodified_text(&event.code, text),
        "location": location,
        "autoRepeat": false,
        "isKeypad": false,
    });
    if event.mac
        && let Some(command) = mac_command(event.modifiers, &event.code)
    {
        params["commands"] = json!([command]);
    }
    params
}

impl crate::CdpTabDriver {
    async fn send_mouse(&self, params: Value) -> DriverResult<()> {
        self.cdp
            .send("Input.dispatchMouseEvent", params, None)
            .await
            .map_err(map_cdp_error)?;
        Ok(())
    }

    pub(crate) async fn dispatch_pointer(&self, event: PointerEvent) -> DriverResult<()> {
        self.dispatch_pointer_inner(event, (0.0, 0.0)).await
    }

    async fn dispatch_pointer_inner(&self, event: PointerEvent, drag_cancel_at: (f64, f64)) -> DriverResult<()> {
        let mut commit_down: Option<(i64, u64)> = None;
        let mut commit_up: Option<i64> = None;
        let mut cancel_drag_modifiers: Option<Modifiers> = None;
        let params = match event {
            PointerEvent::Move { x, y, modifiers } => {
                let buttons = self.shared.state.lock().unwrap().buttons;
                mouse_move_params(x, y, buttons, modifiers)
            }
            PointerEvent::Down { x, y, button, click_count, modifiers } => {
                let bit = button_bit(button);
                let (buttons, button_gen) = {
                    let st = self.shared.state.lock().unwrap();
                    (st.buttons | bit, st.button_generation)
                };
                commit_down = Some((bit, button_gen));
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": button.as_str(),
                    "buttons": buttons,
                    "clickCount": click_count as i64,
                    "modifiers": modifiers.bits() as i64,
                    // A pressed pointer reports real pressure; 0 is the synthetic-event tell.
                    "force": 0.5,
                })
            }
            PointerEvent::Up { x, y, button, click_count, modifiers } => {
                let bit = button_bit(button);
                let buttons = self.shared.state.lock().unwrap().buttons & !bit;
                commit_up = Some(bit);
                if button == MouseButton::Left && click_count == 0 && (x < 0.0 || y < 0.0) {
                    cancel_drag_modifiers = Some(modifiers);
                }
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": button.as_str(),
                    "buttons": buttons,
                    "clickCount": click_count as i64,
                    "modifiers": modifiers.bits() as i64,
                    // Keep active-button pressure while another button remains held.
                    "force": if buttons != 0 { 0.5 } else { 0.0 },
                })
            }
            PointerEvent::Wheel { x, y, delta_x, delta_y, modifiers } => {
                let buttons = self.shared.state.lock().unwrap().buttons;
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "buttons": buttons,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                    "modifiers": modifiers.bits() as i64,
                })
            }
        };
        if let Some(modifiers) = cancel_drag_modifiers {
            // Only cancel a drag that `Input.dragIntercepted` captured: sending `Input.cancelDragging` or `dragCancel`
            // while an unintercepted native drag is starting crashes Chromium on Linux (SIGSEGV), and
            // `Input.cancelDragging` does not end an intercepted drag. Best-effort so `mouseReleased` always runs.
            let data = self.shared.state.lock().unwrap().drag_data.clone();
            if let Some(data) = data {
                let cancelled = self
                    .cdp
                    .send(
                        "Input.dispatchDragEvent",
                        json!({
                            "type": "dragCancel",
                            "x": drag_cancel_at.0,
                            "y": drag_cancel_at.1,
                            "data": data,
                            "modifiers": modifiers.bits() as i64,
                        }),
                        None,
                    )
                    .await;
                if cancelled.is_ok() {
                    self.shared.state.lock().unwrap().drag_data = None;
                }
            }
        }
        self.send_mouse(params).await?;
        if let Some((bit, button_gen)) = commit_down {
            let mut st = self.shared.state.lock().unwrap();
            if !st.dialog_open && st.button_generation == button_gen {
                st.buttons |= bit;
            }
        }
        if let Some(bit) = commit_up {
            let mut st = self.shared.state.lock().unwrap();
            st.buttons &= !bit;
            if bit == button_bit(MouseButton::Left) {
                st.drag_data = None;
            }
            st.button_generation = st.button_generation.wrapping_add(1);
        }
        Ok(())
    }

    /// Flushes Chromium's compositor frame and verifies that a trusted `mouseMoved` at `at` is routed by Viz into
    /// `frame` near `local` (frame-local client CSS pixels) before a press is sent. After scrolling an OOPIF in a
    /// hidden tab, Blink's layout updates immediately while Viz can still hold the pre-scroll surface table.
    pub(crate) async fn sync_oopif_hit_test(&self, frame: &FrameId, at: (f64, f64), local: (f64, f64), modifiers: Modifiers, timeout: Duration) -> DriverResult<bool> {
        if !is_oopif(&self.shared, frame)? {
            return Ok(false);
        }
        let (x, y) = at;
        let deadline = Instant::now() + timeout;
        let realm = Realm { frame: frame.clone(), world: World::Isolated };
        let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
        let probe_id = HIT_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let key = format!("__b_hit_{probe_id}");
        let arm_js = format!(
            "(() => {{ \
                const k = {key:?}; \
                const evs = ['pointerrawupdate', 'pointermove', 'mousemove', 'pointerover', 'mouseover']; \
                const s = {{ last: null, ts: NaN, seq: 0, stop() {{}} }}; \
                const on = (e) => {{ \
                    if (e && e.isTrusted && Number.isFinite(e.clientX) && Number.isFinite(e.clientY)) {{ \
                        const same = s.last && Number.isFinite(e.timeStamp) && s.ts === e.timeStamp && Math.abs(s.last[0] - e.clientX) <= 1 && Math.abs(s.last[1] - e.clientY) <= 1; \
                        s.last = [e.clientX, e.clientY]; s.ts = e.timeStamp; if (!same) s.seq += 1; \
                    }} \
                }}; \
                const timer = setTimeout(() => s.stop(), 10000); \
                s.stop = () => {{ clearTimeout(timer); for (const t of evs) window.removeEventListener(t, on, true); delete globalThis[k]; }}; \
                for (const t of evs) window.addEventListener(t, on, {{ capture: true, passive: true }}); \
                globalThis[k] = s; \
                return document.hidden === true; \
            }})()"
        );
        let poll_js = format!(
            "(() => {{ const s = globalThis[{key:?}]; if (!s) return null; return s.last ? [s.last[0], s.last[1], s.seq] : false; }})()"
        );
        let stop_js = format!("(() => {{ const s = globalThis[{key:?}]; if (s) s.stop(); }})()");
        let mut guard = ProbeGuard { shared: self.shared.clone(), frame: frame.clone(), stop_js, active: true };

        let hidden = match tokio::time::timeout(timeout, self.eval_expression(&realm, &arm_js, opts)).await {
            Ok(Ok(Ok(Evaluated::Json(Value::Bool(hidden))))) => hidden,
            other => {
                guard.disarm(self.cdp.as_ref()).await;
                return match other {
                    Err(_) => Err(DriverError::Timeout(timeout)),
                    Ok(Err(err)) => Err(err),
                    Ok(Ok(_)) => Err(DriverError::Stale),
                };
            }
        };

        let poll = || async {
            is_oopif(&self.shared, frame)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match tokio::time::timeout(remaining, self.eval_expression(&realm, &poll_js, opts)).await {
                Ok(Ok(Ok(Evaluated::Json(value)))) => parse_probe_poll(&value),
                Ok(Ok(_)) => Err(DriverError::Stale),
                Ok(Err(err)) => Err(err),
                Err(_) => Ok(None),
            }
        };
        let drain_moves = |moves: &mut tokio::task::JoinSet<DriverResult<()>>| -> DriverResult<u64> {
            while let Some(joined) = moves.try_join_next() {
                if let Ok(Err(err)) = joined {
                    return Err(err);
                }
            }
            Ok(moves.len() as u64)
        };
        let arrived = |sample: Option<(f64, f64, u64)>, still_parked: u64, observed_seq: &mut u64, seq_cap: &mut u64, min_seq: u64| -> bool {
            if let Some((_, _, seq)) = sample {
                *observed_seq = (*observed_seq).max(seq);
            }
            // Moves acked before the poll are already reflected in `observed_seq`; each still-parked move can emit at
            // most one future `seq` increment without exceeding `seq_cap` (incremented only for unacked dispatches).
            let obs = *observed_seq;
            *seq_cap = (*seq_cap).clamp(obs, obs.saturating_add(still_parked));
            sample.is_some_and(|(cx, cy, seq)| seq > min_seq && arrival_matches((cx, cy), local))
        };

        // Unclipped quality-1 JPEG matches `raster.rs`'s background-tab nudge (a `clip` resizes Chrome's view, and only
        // Chrome's PNG encoder reads `optimizeForSpeed`, so `raster.rs` omits it for JPEG nudges).
        let flush_params = json!({ "format": "jpeg", "quality": 1, "fromSurface": true, "captureBeyondViewport": false });
        let mut flushes: tokio::task::JoinSet<DriverResult<()>> = tokio::task::JoinSet::new();
        let mut moves: tokio::task::JoinSet<DriverResult<()>> = tokio::task::JoinSet::new();
        let (mut flush_count, mut last_flush) = (0usize, None::<Instant>);
        let (mut observed_seq, mut min_seq, mut seq_cap) = (0u64, 0u64, 0u64);
        let mut bounds: Option<Option<(f64, f64)>> = None;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9e37_79b9);
        let mut rng = nanos ^ probe_id.wrapping_mul(0x9e37_79b9_7f4a_7c15);

        let outcome: DriverResult<bool> = async {
            for attempt in 0usize.. {
                while let Some(joined) = flushes.try_join_next() {
                    if let Ok(Err(err)) = joined && is_fatal_sync_error(&err) {
                        return Err(err);
                    }
                }
                drain_moves(&mut moves)?;
                if Instant::now() >= deadline {
                    return Err(DriverError::Timeout(timeout));
                }

                // On a hidden tab, flush before the first move so Viz updates before input arrives. On a visible tab,
                // skip the screenshot unless two move probes (including a nudge) did not arrive.
                let can_flush = flush_count < HIT_FLUSH_MAX && last_flush.is_none_or(|t| t.elapsed() >= HIT_FLUSH_NUDGE);
                if (hidden || attempt >= 2) && can_flush {
                    let (cdp, params) = (self.cdp.clone(), flush_params.clone());
                    flush_count += 1;
                    last_flush = Some(Instant::now());
                    flushes.spawn(async move {
                        cdp.send("Page.captureScreenshot", params, None).await.map(|_| ()).map_err(map_cdp_error)
                    });
                    let wait = HIT_FLUSH_WAIT.min(deadline.saturating_duration_since(Instant::now()));
                    if !wait.is_zero()
                        && let Ok(Some(Ok(Err(err)))) = tokio::time::timeout(wait, flushes.join_next()).await
                        && is_fatal_sync_error(&err)
                    {
                        return Err(err);
                    }
                    // A newly flushed BeginMainFrame may have delivered the previous attempt's queued move.
                    if attempt > 0 {
                        let parked = drain_moves(&mut moves)?;
                        if arrived(poll().await?, parked, &mut observed_seq, &mut seq_cap, min_seq) {
                            return Ok(true);
                        }
                    }
                }

                if Instant::now() >= deadline {
                    return Err(DriverError::Timeout(timeout));
                }
                let buttons = self.shared.state.lock().unwrap().buttons;
                rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let bits = mix_u64(rng);
                if attempt >= 1 {
                    let vp = match bounds {
                        Some(vp) => vp,
                        None => {
                            let wait = HIT_MOVE_WAIT.min(deadline.saturating_duration_since(Instant::now()));
                            let vp = tokio::time::timeout(wait, self.viewport()).await.ok().and_then(Result::ok).and_then(|m| m.layout_width.zip(m.layout_height));
                            *bounds.insert(vp)
                        }
                    };
                    // Step off by a varied 2D offset and pause 18..=38 ms before returning to `(x, y)` so Blink cannot
                    // suppress a duplicate `mouseMoved` and retries do not ping-pong horizontally within a few ms.
                    let (nudge_x, nudge_y) = nudge_point((x, y), vp, bits);
                    let nudge_gap = Duration::from_millis(18 + ((bits >> 24) % 21));
                    let started = Instant::now();
                    let remaining = deadline.saturating_duration_since(started);
                    if remaining.is_zero() {
                        return Err(DriverError::Timeout(timeout));
                    }
                    let nudge_acked = queue_probe_move(self.cdp.clone(), mouse_move_params(nudge_x, nudge_y, buttons, modifiers), nudge_gap.min(remaining), &mut moves).await?;
                    if !nudge_acked {
                        seq_cap = seq_cap.saturating_add(1);
                    }
                    let rest = nudge_gap.saturating_sub(started.elapsed()).min(deadline.saturating_duration_since(Instant::now()));
                    if !rest.is_zero() {
                        tokio::time::sleep(rest).await;
                    }
                    // Advance past any event delivered by the nudge so a stale Viz offset mapping the nudge onto
                    // `local` cannot confirm arrival when the return move misses. Drain completed acks before polling
                    // so `seq_cap` bounds every still-parked pre-return move (including earlier delayed target moves);
                    // if the nudge ack was parked, require a sequence strictly above `seq_cap`.
                    let parked = drain_moves(&mut moves)?;
                    let _ = arrived(poll().await?, parked, &mut observed_seq, &mut seq_cap, u64::MAX);
                    min_seq = if nudge_acked { min_seq.clamp(observed_seq, seq_cap) } else { seq_cap };
                    if Instant::now() >= deadline {
                        return Err(DriverError::Timeout(timeout));
                    }
                } else {
                    min_seq = observed_seq;
                }
                let wait = HIT_MOVE_WAIT.min(deadline.saturating_duration_since(Instant::now()));
                let return_acked = queue_probe_move(self.cdp.clone(), mouse_move_params(x, y, buttons, modifiers), wait, &mut moves).await?;
                if !return_acked {
                    seq_cap = seq_cap.saturating_add(1);
                }

                let parked = drain_moves(&mut moves)?;
                if arrived(poll().await?, parked, &mut observed_seq, &mut seq_cap, min_seq) {
                    return Ok(true);
                }
                let poll_gap = if attempt == 0 { HIT_POLL_GAP } else { Duration::from_millis(40 + ((bits >> 32) % 35)) };
                let gap = poll_gap.min(deadline.saturating_duration_since(Instant::now()));
                if !gap.is_zero() {
                    tokio::time::sleep(gap).await;
                    let parked = drain_moves(&mut moves)?;
                    if arrived(poll().await?, parked, &mut observed_seq, &mut seq_cap, min_seq) {
                        return Ok(true);
                    }
                }
            }
            Err(DriverError::Timeout(timeout))
        }
        .await;

        drop(flushes);
        drop(moves);
        guard.disarm(self.cdp.as_ref()).await;
        outcome
    }

    pub(crate) async fn dispatch_drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
        at_origin: bool,
    ) -> DragDelivery {
        self.shared.state.lock().unwrap().drag_data = None;
        let mut rx = self.shared.drag_watch.subscribe();
        let mut intercept =
            InterceptDragsGuard::arm(self.shared.cdp.clone(), self.shared.drag_intercept.clone()).await;
        if !at_origin
            && let Err(err) = self.pointer(PointerEvent::Move { x: from.0, y: from.1, modifiers }).await
        {
            intercept.disarm().await;
            return DragDelivery::NotSent(err);
        }
        if let Err(err) = self
            .pointer(PointerEvent::Down {
                x: from.0,
                y: from.1,
                button: MouseButton::Left,
                click_count: 1,
                modifiers,
            })
            .await
        {
            intercept.disarm().await;
            return DragDelivery::from_press_error(err);
        }

        let send_drag = |kind: &str, (x, y): (f64, f64), data: &Value| {
            let params = json!({
                "type": kind,
                "x": x,
                "y": y,
                "data": data,
                "modifiers": modifiers.bits() as i64,
            });
            async move { self.cdp.send("Input.dispatchDragEvent", params, None).await.map(|_| ()).map_err(map_cdp_error) }
        };

        let paced = steps.iter().any(|s| s.delay_ms.is_finite() && s.delay_ms > 0.0);
        let mut last = from;
        let mut slow = false;
        let mut phase = DragPhase::Pointer { crossed_at: None, probe_pending: false };

        let outcome: DriverResult<DragOutcome> = async {
            for step in steps {
                if slow {
                    break;
                }
                let delay = step_delay(step.delay_ms);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if let DragPhase::Pointer { probe_pending, .. } = &mut phase {
                    let extra = if *probe_pending {
                        *probe_pending = false;
                        DRAG_INTERCEPT_PROBE.saturating_sub(delay)
                    } else {
                        Duration::ZERO
                    };
                    if let Some(data) = wait_drag_data(&self.shared, &mut rx, extra).await {
                        intercept.disarm().await;
                        phase = DragPhase::Html5 { data, entered: false, overed_to: false };
                    }
                }
                let pt = (step.x, step.y);
                let started = tokio::time::Instant::now();
                match &mut phase {
                    DragPhase::Pointer { crossed_at, probe_pending } => {
                        self.pointer(PointerEvent::Move { x: pt.0, y: pt.1, modifiers }).await?;
                        if crossed_at.is_none() && drag_axis_distance(from, pt) >= DRAG_START_THRESHOLD_PX {
                            *crossed_at = Some(tokio::time::Instant::now());
                            *probe_pending = true;
                        }
                    }
                    DragPhase::Html5 { data, entered, overed_to } => {
                        let kind = if *entered { "dragOver" } else { "dragEnter" };
                        send_drag(kind, pt, data).await?;
                        *overed_to = *entered && pt == to;
                        *entered = true;
                    }
                }
                slow = started.elapsed() > SLOW_DRAG_MOVE;
                last = pt;
            }

            // If no caller step crossed the drag-start threshold before `to`, emit one collinear step along
            // `(to - from)` so Chromium can start an HTML5 drag before arriving at `to`.
            if let DragPhase::Pointer { crossed_at, probe_pending } = &mut phase {
                if crossed_at.is_none()
                    && !slow
                    && self.shared.state.lock().unwrap().drag_data.is_none()
                    && let Some(pt) = collinear_drag_step(from, to)
                {
                    let started = tokio::time::Instant::now();
                    self.pointer(PointerEvent::Move { x: pt.0, y: pt.1, modifiers }).await?;
                    slow = started.elapsed() > SLOW_DRAG_MOVE;
                    last = pt;
                    *crossed_at = Some(tokio::time::Instant::now());
                    *probe_pending = true;
                }
                let probe = if *probe_pending {
                    *probe_pending = false;
                    DRAG_INTERCEPT_PROBE
                } else {
                    Duration::ZERO
                };
                if let Some(data) = wait_drag_data(&self.shared, &mut rx, probe).await {
                    intercept.disarm().await;
                    phase = DragPhase::Html5 { data, entered: false, overed_to: false };
                }
            }

            if let DragPhase::Pointer { crossed_at, .. } = &mut phase {
                let mut crossed_on_final = false;
                if last != to {
                    let started = tokio::time::Instant::now();
                    self.pointer(PointerEvent::Move { x: to.0, y: to.1, modifiers }).await?;
                    slow |= started.elapsed() > SLOW_DRAG_MOVE;
                    last = to;
                    if crossed_at.is_none() {
                        *crossed_at = Some(tokio::time::Instant::now());
                        crossed_on_final = true;
                    }
                }
                // A drag that only crossed the threshold on the final move (e.g. a slow sub-threshold first step
                // skipped the collinear fallback) gets the short grace budget rather than a fresh 150 ms stall.
                let grace = if slow && !crossed_on_final { DRAG_INTERCEPT_SLOW_GRACE } else { DRAG_INTERCEPT_GRACE };
                let remaining = crossed_at.map_or(Duration::ZERO, |t| grace.saturating_sub(t.elapsed()));
                let captured = wait_drag_data(&self.shared, &mut rx, remaining).await;
                intercept.disarm().await;
                if let Some(data) = captured.or_else(|| self.shared.state.lock().unwrap().drag_data.clone()) {
                    phase = DragPhase::Html5 { data, entered: false, overed_to: false };
                }
            }

            if let DragPhase::Html5 { data, entered, overed_to } = phase {
                if !entered {
                    send_drag("dragEnter", to, &data).await?;
                    last = to;
                }
                if !overed_to {
                    send_drag("dragOver", to, &data).await?;
                    last = to;
                }
                if paced {
                    tokio::time::sleep(DRAG_DROP_SETTLE).await;
                }
                send_drag("drop", to, &data).await?;
                last = to;
                self.shared.state.lock().unwrap().drag_data = None;
                Ok(DragOutcome::Dropped)
            } else {
                Ok(DragOutcome::NotDraggable)
            }
        }
        .await;

        intercept.disarm().await;

        // Release outside the viewport when the drag failed so it neither clicks the start element nor drops mid-path.
        let (release_at, click_count) = match outcome {
            Ok(DragOutcome::Dropped) => (last, 0),
            Ok(DragOutcome::NotDraggable) => (last, 1),
            Err(_) => ((-1.0, -1.0), 0),
        };
        let up_res = self
            .dispatch_pointer_inner(
                PointerEvent::Up {
                    x: release_at.0,
                    y: release_at.1,
                    button: MouseButton::Left,
                    click_count,
                    modifiers,
                },
                last,
            )
            .await;

        match (outcome, up_res) {
            (Ok(drag_outcome), Ok(())) => DragDelivery::Acked(drag_outcome),
            (Err(err), Ok(())) => DragDelivery::Uncertain { err, button_may_be_held: false },
            (Err(err), Err(_)) | (Ok(_), Err(err)) => DragDelivery::Uncertain { err, button_may_be_held: true },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_down(key: &str, code: &str, text: &str, modifiers: Modifiers) -> Value {
        key_event_params(&KeyEvent {
            down: true,
            key: key.into(),
            code: code.into(),
            text: text.into(),
            modifiers,
            mac: false,
        })
    }

    #[test]
    fn shifted_keys_send_unshifted_unmodified_text() {
        let bang = key_down("!", "Digit1", "!", Modifiers::SHIFT);
        assert_eq!(bang["text"], "!");
        assert_eq!(bang["unmodifiedText"], "1");

        let upper_a = key_down("A", "KeyA", "A", Modifiers::SHIFT);
        assert_eq!(upper_a["text"], "A");
        assert_eq!(upper_a["unmodifiedText"], "a");

        let qmark = key_down("?", "Slash", "?", Modifiers::SHIFT);
        assert_eq!(qmark["text"], "?");
        assert_eq!(qmark["unmodifiedText"], "/");

        let lower_a = key_down("a", "KeyA", "a", Modifiers::NONE);
        assert_eq!(lower_a["text"], "a");
        assert_eq!(lower_a["unmodifiedText"], "a");

        let ctrl_a = key_down("a", "KeyA", "a", Modifiers::CONTROL);
        assert_eq!(ctrl_a["type"], "rawKeyDown");
        assert_eq!(ctrl_a["text"], "");
        assert_eq!(ctrl_a["unmodifiedText"], "");
    }

    #[test]
    fn letters_of_other_layouts_send_their_own_unmodified_text() {
        let upper_a = key_down("А", "KeyF", "А", Modifiers::SHIFT);
        assert_eq!(upper_a["unmodifiedText"], "а");
        assert_eq!(upper_a["windowsVirtualKeyCode"], 70);
        let sigma = key_down("ς", "KeyW", "ς", Modifiers::NONE);
        assert_eq!(sigma["unmodifiedText"], "ς");
        let ghe = key_down("ґ", "IntlBackslash", "ґ", Modifiers::NONE);
        assert_eq!(ghe["unmodifiedText"], "ґ");
        assert_eq!(ghe["windowsVirtualKeyCode"], 226);
    }

    #[test]
    fn unknown_multi_char_keys_return_zero_vk() {
        assert_eq!(windows_vk("NumLock", "NumLock"), (0, 0));
        assert_eq!(windows_vk("ScrollLock", "ScrollLock"), (0, 0));
        assert_eq!(windows_vk("Unidentified", "Unidentified"), (0, 0));
        assert_eq!(windows_vk("", ""), (0, 0));
        assert_eq!(windows_vk("", "é"), (0, 0));
        assert_eq!(windows_vk("", "a"), (65, 0));
        assert_eq!(windows_vk("F13", "F13"), (124, 0));
        assert_eq!(windows_vk("F24", "F24"), (135, 0));
        assert_eq!(windows_vk("F25", "F25"), (0, 0));
    }

    #[derive(Clone, Copy)]
    enum DownMode { Fail, Interrupt, Timeout, Disconnect, Pend, Gate, Ok }

    struct PointerCdp {
        fail_first_move: std::sync::Mutex<Option<bool>>,
        held_move_delay: std::sync::Mutex<Option<Duration>>,
        events: tokio::sync::broadcast::Sender<crate::CdpEvent>,
        sent: std::sync::Mutex<Vec<Value>>,
        intercept_drags: std::sync::Mutex<Vec<bool>>,
        release_order: std::sync::Mutex<Vec<&'static str>>,
        down_mode: DownMode,
        fail_next_up: std::sync::atomic::AtomicBool,
        fail_cancel_drag: std::sync::atomic::AtomicBool,
        fail_move_after_down: std::sync::atomic::AtomicBool,
        down_sent: tokio::sync::Notify,
        release_down: tokio::sync::Notify,
    }

    impl PointerCdp {
        fn driver(down_mode: DownMode) -> (std::sync::Arc<Self>, std::sync::Arc<crate::CdpTabDriver>) {
            let cdp = std::sync::Arc::new(Self {
                fail_first_move: std::sync::Mutex::new(None),
                held_move_delay: std::sync::Mutex::new(None),
                events: tokio::sync::broadcast::channel(16).0,
                sent: std::sync::Mutex::new(Vec::new()),
                intercept_drags: std::sync::Mutex::new(Vec::new()),
                release_order: std::sync::Mutex::new(Vec::new()),
                down_mode,
                fail_next_up: false.into(),
                fail_cancel_drag: false.into(),
                fail_move_after_down: false.into(),
                down_sent: tokio::sync::Notify::new(),
                release_down: tokio::sync::Notify::new(),
            });
            (cdp.clone(), crate::CdpTabDriver::new(cdp))
        }
    }

    #[async_trait::async_trait]
    impl crate::Cdp for PointerCdp {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, crate::CdpError> {
            if method == "Input.setInterceptDrags" {
                self.intercept_drags.lock().unwrap().push(params["enabled"].as_bool().unwrap_or(false));
            }
            if method == "Input.cancelDragging" {
                self.release_order.lock().unwrap().push("cancelDragging");
            }
            if method == "Input.dispatchDragEvent" && params["type"] == "dragCancel" {
                self.release_order.lock().unwrap().push("dragCancel");
                if self.fail_cancel_drag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    return Err(crate::CdpError::Protocol("dragCancel rejected".into()));
                }
            }
            if method == "Input.dispatchMouseEvent" {
                if params["type"] == "mouseReleased" {
                    self.release_order.lock().unwrap().push("mouseReleased");
                }
                self.sent.lock().unwrap().push(params.clone());
                if params["type"] == "mouseMoved" && params["buttons"].as_i64().unwrap_or(0) == 0
                    && let Some(interrupted) = self.fail_first_move.lock().unwrap().take()
                {
                    return Err(if interrupted {
                        crate::CdpError::Interrupted { message: "initial move cut off".into(), reattached: false }
                    } else {
                        crate::CdpError::Protocol("initial move refused".into())
                    });
                } else if params["type"] == "mouseMoved"
                    && params["buttons"].as_i64().unwrap_or(0) != 0
                    && self.fail_move_after_down.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(crate::CdpError::Protocol("drag move failed".into()));
                } else if params["type"] == "mouseMoved" && params["buttons"].as_i64().unwrap_or(0) != 0 {
                    let delay = *self.held_move_delay.lock().unwrap();
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    }
                } else if params["type"] == "mousePressed" {
                    self.down_sent.notify_waiters();
                    match self.down_mode {
                        DownMode::Fail => return Err(crate::CdpError::Protocol("press failed".into())),
                        DownMode::Interrupt => return Err(crate::CdpError::Interrupted { message: "press interrupted".into(), reattached: false }),
                        DownMode::Timeout => return Err(crate::CdpError::Timeout(1000)),
                        DownMode::Disconnect => return Err(crate::CdpError::Disconnected),
                        DownMode::Pend => std::future::pending::<()>().await,
                        DownMode::Gate => self.release_down.notified().await,
                        DownMode::Ok => {}
                    }
                } else if params["type"] == "mouseReleased"
                    && self.fail_next_up.swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(crate::CdpError::Protocol("release failed".into()));
                }
            }
            Ok(json!({}))
        }
        fn events(&self) -> tokio::sync::broadcast::Receiver<crate::CdpEvent> { self.events.subscribe() }
    }

    async fn assert_move_unpressed(cdp: &PointerCdp, driver: &crate::CdpTabDriver) {
        driver.pointer(PointerEvent::Move { x: 30.0, y: 40.0, modifiers: Modifiers::NONE }).await.unwrap();
        let sent = cdp.sent.lock().unwrap();
        let mv = sent.last().unwrap();
        assert_eq!((&mv["type"], &mv["buttons"], &mv["button"], &mv["force"]), (&json!("mouseMoved"), &json!(0), &json!("none"), &json!(0.0)));
    }

    #[test]
    fn pressed_button_maps_all_mouse_buttons() {
        for button in [
            MouseButton::None,
            MouseButton::Left,
            MouseButton::Right,
            MouseButton::Middle,
            MouseButton::Back,
            MouseButton::Forward,
        ] {
            assert_eq!(pressed_button(button_bit(button)), button.as_str());
        }
        assert_eq!(pressed_button(8), "back");
        assert_eq!(pressed_button(16), "forward");
        assert_eq!(pressed_button(8 | 16), "back");
        assert_eq!(pressed_button(1 | 8), "left");
        assert_eq!(pressed_button(32), "none");

        let back_move = mouse_move_params(5.0, 6.0, button_bit(MouseButton::Back), Modifiers::NONE);
        assert_eq!(
            (&back_move["button"], &back_move["buttons"], &back_move["force"]),
            (&json!("back"), &json!(8), &json!(0.5)),
        );
        let fwd_move = mouse_move_params(5.0, 6.0, button_bit(MouseButton::Forward), Modifiers::NONE);
        assert_eq!(
            (&fwd_move["button"], &fwd_move["buttons"], &fwd_move["force"]),
            (&json!("forward"), &json!(16), &json!(0.5)),
        );
    }

    #[tokio::test]
    async fn chorded_release_keeps_pressure_until_last_button_up() {
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        driver
            .pointer(PointerEvent::Down { x: 10.0, y: 20.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE })
            .await
            .unwrap();
        driver
            .pointer(PointerEvent::Down { x: 10.0, y: 20.0, button: MouseButton::Right, click_count: 1, modifiers: Modifiers::NONE })
            .await
            .unwrap();
        driver
            .pointer(PointerEvent::Up { x: 10.0, y: 20.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE })
            .await
            .unwrap();
        driver
            .pointer(PointerEvent::Up { x: 10.0, y: 20.0, button: MouseButton::Right, click_count: 1, modifiers: Modifiers::NONE })
            .await
            .unwrap();

        let sent = cdp.sent.lock().unwrap();
        let released: Vec<&Value> = sent.iter().filter(|e| e["type"] == "mouseReleased").collect();
        assert_eq!(released.len(), 2);
        assert_eq!(
            (&released[0]["button"], &released[0]["buttons"], &released[0]["force"]),
            (&json!("left"), &json!(2), &json!(0.5)),
        );
        assert_eq!(
            (&released[1]["button"], &released[1]["buttons"], &released[1]["force"]),
            (&json!("right"), &json!(0), &json!(0.0)),
        );
    }

    #[tokio::test]
    async fn down_error_abort_and_dialog_never_leak_button_state() {
        let down = PointerEvent::Down { x: 10.0, y: 20.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE };
        let (cdp, driver) = PointerCdp::driver(DownMode::Fail);
        assert!(format!("{:?}", driver.pointer(down).await.unwrap_err()).contains("press failed"));
        assert_move_unpressed(&cdp, &driver).await;

        let (cdp, driver) = PointerCdp::driver(DownMode::Pend);
        let notified = cdp.down_sent.notified();
        let d = driver.clone();
        let task = tokio::spawn(async move { d.pointer(down).await });
        notified.await;
        task.abort();
        let _ = task.await;
        assert_move_unpressed(&cdp, &driver).await;

        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        let mut events = driver.events();
        driver.pointer(down).await.unwrap();
        let _ = cdp.events.send(crate::CdpEvent { session_id: None, method: "Page.javascriptDialogOpening".into(), params: json!({ "type": "alert", "message": "hi", "url": "about:blank" }) });
        let _ = tokio::time::timeout(Duration::from_millis(200), events.recv()).await.unwrap().unwrap();
        assert_move_unpressed(&cdp, &driver).await;

        // A late Down ack after a root-tab dialog (session_id: None) opens—even if it also closes—never restores buttons.
        for close_before_ack in [false, true] {
            let (cdp, driver) = PointerCdp::driver(DownMode::Gate);
            let mut events = driver.events();
            let sent = cdp.down_sent.notified();
            let d = driver.clone();
            let task = tokio::spawn(async move { d.pointer(down).await });
            sent.await;
            let _ = cdp.events.send(crate::CdpEvent { session_id: None, method: "Page.javascriptDialogOpening".into(), params: json!({ "type": "alert", "message": "hi", "url": "about:blank" }) });
            let _ = tokio::time::timeout(Duration::from_millis(200), events.recv()).await.unwrap().unwrap();
            if close_before_ack {
                let _ = cdp.events.send(crate::CdpEvent { session_id: None, method: "Page.javascriptDialogClosed".into(), params: json!({ "result": true }) });
                let _ = tokio::time::timeout(Duration::from_millis(200), events.recv()).await.unwrap().unwrap();
            }
            cdp.release_down.notify_waiters();
            task.await.unwrap().unwrap();
            assert_move_unpressed(&cdp, &driver).await;
        }

        // Reconciling Up after a cancelled or still-in-flight Down sends a clean mouseReleased and blocks late Down acks.
        let up = PointerEvent::Up { x: 10.0, y: 20.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE };
        let (cdp, driver) = PointerCdp::driver(DownMode::Gate);
        let sent = cdp.down_sent.notified();
        tokio::pin!(sent);
        sent.as_mut().enable();
        let d = driver.clone();
        let task = tokio::spawn(async move { d.pointer(down).await });
        sent.await;
        driver.pointer(up).await.unwrap();
        cdp.release_down.notify_waiters();
        task.await.unwrap().unwrap();
        assert_move_unpressed(&cdp, &driver).await;
        {
            let sent_events = cdp.sent.lock().unwrap();
            let released = sent_events.iter().find(|e| e["type"] == "mouseReleased").expect("missing mouseReleased");
            assert_eq!((&released["button"], &released["buttons"], &released["force"]), (&json!("left"), &json!(0), &json!(0.0)));
        }

        // A failed Up retains pressed state until a subsequent Up succeeds.
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        driver.pointer(down).await.unwrap();
        cdp.fail_next_up.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(driver.pointer(up).await.is_err());
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 1);
        driver.pointer(up).await.unwrap();
        assert_move_unpressed(&cdp, &driver).await;

        // A mid-drag Move failure still disables drag interception and releases the pressed button.
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        cdp.fail_move_after_down.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await.into_result().unwrap_err();
        assert!(format!("{err:?}").contains("drag move failed"));
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
        // No drag was intercepted, so neither Input.cancelDragging nor dragCancel is sent.
        assert_eq!(*cdp.release_order.lock().unwrap(), vec!["mouseReleased"]);
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);
        {
            let sent = cdp.sent.lock().unwrap();
            let released = sent.iter().rev().find(|e| e["type"] == "mouseReleased").expect("missing mouseReleased");
            assert_eq!(
                (&released["x"], &released["y"], &released["clickCount"], &released["buttons"]),
                (&json!(-1.0), &json!(-1.0), &json!(0), &json!(0)),
            );
        }
        assert_move_unpressed(&cdp, &driver).await;

        // An intercepted drag sends dragCancel before mouseReleased; a blocked release keeps drag_data for retry,
        // and a rejected dragCancel still dispatches mouseReleased and clears both the button bit and drag_data.
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        driver.pointer(down).await.unwrap();
        driver.shared.state.lock().unwrap().drag_data = Some(json!({ "items": [], "dragOperationsMask": 1 }));
        let cancel_up = PointerEvent::Up { x: -1.0, y: -1.0, button: MouseButton::Left, click_count: 0, modifiers: Modifiers::NONE };
        cdp.fail_cancel_drag.store(true, std::sync::atomic::Ordering::SeqCst);
        cdp.fail_next_up.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(driver.pointer(cancel_up).await.is_err());
        assert!(driver.shared.state.lock().unwrap().drag_data.is_some());
        cdp.fail_cancel_drag.store(true, std::sync::atomic::Ordering::SeqCst);
        driver.pointer(cancel_up).await.unwrap();
        assert_eq!(*cdp.release_order.lock().unwrap(), vec!["dragCancel", "mouseReleased", "dragCancel", "mouseReleased"]);
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);
        assert!(driver.shared.state.lock().unwrap().drag_data.is_none());
        assert_move_unpressed(&cdp, &driver).await;
    }

    #[tokio::test(start_paused = true)]
    async fn slow_held_moves_cut_the_drag_path_short_and_still_drop() {
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        let move_delay = SLOW_DRAG_MOVE + Duration::from_millis(50);
        *cdp.held_move_delay.lock().unwrap() = Some(move_delay);
        let steps: Vec<PointerStep> = (1..20).map(|i| PointerStep { x: 10.0 + i as f64 * 2.0, y: 20.0 + i as f64 * 2.0, delay_ms: 0.0 }).collect();
        let started = tokio::time::Instant::now();
        driver.drag((10.0, 20.0), (50.0, 60.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed <= move_delay * 2 + DRAG_INTERCEPT_GRACE + Duration::from_millis(5),
            "drag waited past short post-ack grace: {elapsed:?}"
        );
        {
            let sent = cdp.sent.lock().unwrap();
            let held = sent.iter().filter(|e| e["type"] == "mouseMoved" && e["buttons"] != 0).count();
            assert_eq!(held, 2, "first step and final move only");
            let last_move = sent.iter().rev().find(|e| e["type"] == "mouseMoved").unwrap();
            assert_eq!((&last_move["x"], &last_move["y"]), (&json!(50.0), &json!(60.0)));
            assert_eq!(sent.last().unwrap()["type"], "mouseReleased");
        }
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);

        // Fast moves still walk the whole path without an extra synthetic nudge.
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        driver.drag((10.0, 20.0), (50.0, 60.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        let held = cdp.sent.lock().unwrap().iter().filter(|e| e["type"] == "mouseMoved" && e["buttons"] != 0).count();
        assert_eq!(held, steps.len() + 1);
    }

    #[tokio::test]
    async fn drag_delivery_distinguishes_pre_down_refusal_from_dispatched_gesture() {
        for interrupted in [false, true] {
            let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
            *cdp.fail_first_move.lock().unwrap() = Some(interrupted);
            let res = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await;
            assert!(matches!(res, DragDelivery::NotSent(ref e) if e.is_interrupted() == interrupted), "{interrupted}: {res:?}");
            assert!(!cdp.sent.lock().unwrap().iter().any(|e| e["type"] == "mousePressed"));
        }

        let (_, driver) = PointerCdp::driver(DownMode::Fail);
        let res = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await;
        assert!(matches!(res, DragDelivery::NotSent(_)), "{res:?}");

        for mode in [DownMode::Interrupt, DownMode::Timeout, DownMode::Disconnect] {
            let (_, driver) = PointerCdp::driver(mode);
            let res = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await;
            assert!(matches!(res, DragDelivery::Uncertain { button_may_be_held: true, .. }), "{res:?}");
        }

        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        cdp.fail_move_after_down.store(true, std::sync::atomic::Ordering::SeqCst);
        let res = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await;
        assert!(matches!(res, DragDelivery::Uncertain { button_may_be_held: false, .. }), "{res:?}");

        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        cdp.fail_next_up.store(true, std::sync::atomic::Ordering::SeqCst);
        let res = driver.drag((10.0, 20.0), (50.0, 60.0), &[], Modifiers::NONE).await;
        assert!(matches!(res, DragDelivery::Uncertain { button_may_be_held: true, .. }), "{res:?}");
    }

    struct HitSyncCdp {
        events: tokio::sync::broadcast::Sender<crate::CdpEvent>,
        polls: std::sync::Mutex<std::collections::VecDeque<Value>>,
        moves: std::sync::Mutex<Vec<Value>>,
        pend_moves: std::sync::Mutex<Vec<usize>>,
        screenshots: std::sync::atomic::AtomicUsize,
        stops: std::sync::atomic::AtomicUsize,
        fail_arm: bool,
        pend_poll: bool,
        armed: tokio::sync::Notify,
        stopped: tokio::sync::Notify,
    }

    impl HitSyncCdp {
        fn new(polls: Vec<Value>, fail_arm: bool, pend_poll: bool) -> (Arc<Self>, Arc<crate::CdpTabDriver>) {
            let cdp = Arc::new(Self {
                events: tokio::sync::broadcast::channel(8).0,
                polls: std::sync::Mutex::new(polls.into()),
                moves: std::sync::Mutex::new(Vec::new()),
                pend_moves: std::sync::Mutex::new(Vec::new()),
                screenshots: 0.into(),
                stops: 0.into(),
                fail_arm,
                pend_poll,
                armed: tokio::sync::Notify::new(),
                stopped: tokio::sync::Notify::new(),
            });
            let driver = crate::CdpTabDriver::new(cdp.clone());
            driver.shared.page_init.set(()).unwrap();
            (cdp, driver)
        }
    }

    #[async_trait::async_trait]
    impl crate::Cdp for HitSyncCdp {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, crate::CdpError> {
            match method {
                "Page.captureScreenshot" => {
                    self.screenshots.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({}))
                }
                "Input.dispatchMouseEvent" => {
                    let idx = {
                        let mut moves = self.moves.lock().unwrap();
                        let idx = moves.len();
                        moves.push(params);
                        idx
                    };
                    let pend = self.pend_moves.lock().unwrap().contains(&idx);
                    if pend {
                        std::future::pending::<()>().await;
                    }
                    Ok(json!({}))
                }
                "Runtime.evaluate" => {
                    let expr = params["expression"].as_str().unwrap_or_default();
                    if expr.contains("addEventListener") {
                        if self.fail_arm {
                            return Err(crate::CdpError::Protocol("arm failed".into()));
                        }
                        self.armed.notify_one();
                        Ok(json!({ "result": { "value": true } }))
                    } else if expr.contains("s.last") {
                        if self.pend_poll {
                            std::future::pending::<()>().await;
                        }
                        let val = self.polls.lock().unwrap().pop_front().unwrap_or(json!(false));
                        Ok(json!({ "result": { "value": val } }))
                    } else if expr.contains("s.stop()") {
                        self.stops.fetch_add(1, Ordering::SeqCst);
                        self.stopped.notify_one();
                        Ok(json!({ "result": {} }))
                    } else {
                        Ok(json!({ "result": {} }))
                    }
                }
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> tokio::sync::broadcast::Receiver<crate::CdpEvent> { self.events.subscribe() }
    }

    fn seed_child_frame(driver: &crate::CdpTabDriver, include_parent: bool, oopif: bool) -> FrameId {
        let main = FrameId::from("main");
        let child = FrameId::from("child");
        let mut st = driver.shared.state.lock().unwrap();
        if include_parent {
            st.frames.insert(main.clone(), crate::FrameEntry {
                frame: browse_core::Frame { id: main.clone(), parent: None, url: "https://a.test".into(), name: String::new(), document: browse_core::DocumentId(1) },
                loader_id: "l1".into(),
                session: None,
            });
        }
        let doc = browse_core::DocumentId(2);
        st.frames.insert(child.clone(), crate::FrameEntry {
            frame: browse_core::Frame { id: child.clone(), parent: Some(main), url: "https://b.test".into(), name: String::new(), document: doc },
            loader_id: "l2".into(),
            session: oopif.then(|| "s-child".into()),
        });
        st.isolated_worlds.insert((child.clone(), doc), 42);
        child
    }

    #[tokio::test]
    async fn sync_hit_test_missing_frame_or_ancestor_is_stale() {
        let (cdp, driver) = HitSyncCdp::new(vec![], false, false);
        let missing = FrameId::from("gone");
        assert!(matches!(driver.sync_hit_test(&missing, (10.0, 20.0), (5.0, 5.0), Modifiers::NONE, Duration::from_millis(50)).await, Err(DriverError::Stale)));

        let orphan = seed_child_frame(&driver, false, true);
        assert!(matches!(driver.sync_hit_test(&orphan, (10.0, 20.0), (5.0, 5.0), Modifiers::NONE, Duration::from_millis(50)).await, Err(DriverError::Stale)));

        let same_proc = seed_child_frame(&driver, true, false);
        assert!(!driver.sync_hit_test(&same_proc, (10.0, 20.0), (5.0, 5.0), Modifiers::NONE, Duration::from_millis(50)).await.unwrap());
        assert!(cdp.moves.lock().unwrap().is_empty());
        assert_eq!(cdp.screenshots.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sync_hit_test_attempt_zero_arrival_sends_no_nudge() {
        let (cdp, driver) = HitSyncCdp::new(vec![json!([100.0, 200.0, 1])], false, false);
        let child = seed_child_frame(&driver, true, true);
        let ok = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await.unwrap();
        assert!(ok);
        let moves = cdp.moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 1, "attempt-0 arrival must send only the target move, got {moves:?}");
        assert_eq!((&moves[0]["x"], &moves[0]["y"]), (&json!(150.0), &json!(300.0)));
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nudge_point_is_varied_2d_outside_tolerance_and_in_bounds() {
        let cases = [
            ((0.0, 0.0), None),
            ((2.0, 1.0), Some((800.0, 600.0))),
            ((150.4, 300.6), Some((800.0, 600.0))),
            ((799.0, 599.0), Some((800.0, 600.0))),
            ((5.0, 5.0), Some((12.0, 12.0))),
        ];
        for (at, bounds) in cases {
            let mut seen = std::collections::HashSet::new();
            for i in 0..64u64 {
                let (nx, ny) = nudge_point(at, bounds, mix_u64(i.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
                assert!(nx >= 0.0 && ny >= 0.0, "negative nudge ({nx}, {ny}) for {at:?}");
                assert_eq!((nx.fract(), ny.fract()), (0.0, 0.0), "non-integer nudge ({nx}, {ny})");
                if let Some((w, h)) = bounds {
                    assert!(nx <= w - 1.0 && ny <= h - 1.0, "out-of-bounds nudge ({nx}, {ny}) for {bounds:?}");
                }
                let (dx, dy) = ((nx - at.0).abs(), (ny - at.1).abs());
                assert!(dx.max(dy) > HIT_COORD_TOL, "nudge ({nx}, {ny}) within tolerance of {at:?}");
                assert!(!arrival_matches((nx, ny), at), "nudge ({nx}, {ny}) must not match {at:?}");
                assert!(dx > 0.0 && dy > 0.0, "expected 2D nudge for {at:?}, got ({nx}, {ny})");
                seen.insert((nx as i64, ny as i64));
            }
            if at == (150.4, 300.6) {
                assert!(seen.len() >= 10, "expected varied 2D nudges, got only {} distinct", seen.len());
            }
        }
    }

    #[tokio::test]
    async fn sync_hit_test_rejects_wrong_coords_and_nudge_and_preserves_modifiers() {
        let polls = vec![
            json!([10.0, 10.0, 1]),
            json!([100.0 - HIT_NUDGE_MIN_PX, 200.0, 2]),
            // Post-nudge poll (advances the sequence floor before the return move).
            json!([100.0 - HIT_NUDGE_MIN_PX, 200.0, 3]),
            json!([100.5, 199.5, 4]),
        ];
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        let child = seed_child_frame(&driver, true, true);
        let ok = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::SHIFT, Duration::from_secs(1)).await.unwrap();
        assert!(ok);
        let moves = cdp.moves.lock().unwrap().clone();
        assert_eq!(moves.len(), 3, "expected arrival, nudge, and return move: {moves:?}");
        let (nx, ny) = (moves[1]["x"].as_f64().unwrap(), moves[1]["y"].as_f64().unwrap());
        assert!(!arrival_matches((nx, ny), (150.0, 300.0)) && nx != 150.0 && ny != 300.0, "expected 2D nudge: {moves:?}");
        assert_eq!((&moves[2]["x"], &moves[2]["y"]), (&json!(150.0), &json!(300.0)));
        assert!(moves.iter().all(|m| m["type"] == "mouseMoved" && m["modifiers"] == Modifiers::SHIFT.bits() as i64), "{moves:?}");
        assert_eq!(cdp.screenshots.load(Ordering::SeqCst), 1, "completed screenshot must not repeat within 600 ms");
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);

        let wrong_only = vec![json!([10.0, 10.0, 1]), json!([100.0 - HIT_NUDGE_MIN_PX, 200.0, 2])];
        let (cdp, driver) = HitSyncCdp::new(wrong_only, false, false);
        let child = seed_child_frame(&driver, true, true);
        let err = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_millis(120)).await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(_)), "{err:?}");
        assert!(!cdp.moves.lock().unwrap().iter().any(|m| m["type"] == "mousePressed"));
        assert_eq!(cdp.screenshots.load(Ordering::SeqCst), 1);
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sync_hit_test_cleans_up_on_arm_error_and_cancel() {
        let (cdp, driver) = HitSyncCdp::new(vec![], true, false);
        let child = seed_child_frame(&driver, true, true);
        assert!(driver.sync_hit_test(&child, (10.0, 20.0), (5.0, 5.0), Modifiers::NONE, Duration::from_millis(100)).await.is_err());
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);

        let (cdp, driver) = HitSyncCdp::new(vec![], false, true);
        let child = seed_child_frame(&driver, true, true);
        let task = tokio::spawn(async move {
            driver.sync_hit_test(&child, (10.0, 20.0), (5.0, 5.0), Modifiers::NONE, Duration::from_secs(5)).await
        });
        tokio::time::timeout(Duration::from_millis(200), cdp.armed.notified()).await.unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_millis(200), cdp.stopped.notified()).await.unwrap();
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sync_hit_test_rejects_matching_nudge_without_return_event() {
        // Attempt 0 misses (two polls). On attempt 1 a stale Viz offset makes the nudge land right on `local`
        // (seq 1), and the return move produces no new event, so subsequent polls keep reporting seq 1.
        let mut polls = vec![json!(false), json!(false)];
        polls.extend(std::iter::repeat_n(json!([100.0, 200.0, 1]), 10));
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        let child = seed_child_frame(&driver, true, true);
        let err = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_millis(160)).await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(_)), "matching nudge without return event must not confirm: {err:?}");
        assert!(cdp.moves.lock().unwrap().len() >= 3, "expected arrival, nudge, and return move");
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);

        // Once the return move delivers a strictly newer matching event (seq 2), sync succeeds.
        let polls = vec![json!(false), json!(false), json!([100.0, 200.0, 1]), json!([100.5, 199.5, 2])];
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        let child = seed_child_frame(&driver, true, true);
        assert!(driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await.unwrap());
        assert_eq!(cdp.moves.lock().unwrap().len(), 3);
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sync_hit_test_rejects_delayed_unacked_nudge_without_return_event() {
        // Attempt 0 misses (two polls). On attempt 1 the nudge ack times out and is parked, so the pre-return poll
        // still sees `false`; the delayed nudge then lands on `local` (seq 1) while the return move misses.
        let mut polls = vec![json!(false), json!(false), json!(false)];
        polls.extend(std::iter::repeat_n(json!([100.0, 200.0, 1]), 10));
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        *cdp.pend_moves.lock().unwrap() = vec![1];
        let child = seed_child_frame(&driver, true, true);
        let err = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_millis(180)).await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(_)), "delayed unacked nudge without return event must not confirm: {err:?}");
        assert!(cdp.moves.lock().unwrap().len() >= 3, "expected arrival, nudge, and return move");
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);

        // Once the return move delivers a distinct newer matching event (seq 2), sync succeeds without blocking on
        // the hung nudge ack.
        let polls = vec![json!(false), json!(false), json!(false), json!([100.0, 200.0, 1]), json!([100.5, 199.5, 2])];
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        *cdp.pend_moves.lock().unwrap() = vec![1];
        let child = seed_child_frame(&driver, true, true);
        assert!(driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await.unwrap());
        assert_eq!(cdp.moves.lock().unwrap().len(), 3);
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sync_hit_test_rejects_overlapping_unacked_move_and_nudge() {
        // Attempt 0's initial move (0) stays parked and misses both polls. On attempt 1 the nudge (1) also stays
        // parked, then the delayed initial move lands off-target during the pre-return poll (seq 1). The delayed
        // nudge then lands on `local` under the same stale offset (seq 2) while the parked return (2) never arrives.
        let mut polls = vec![json!(false), json!(false), json!([94.0, 196.0, 1])];
        polls.extend(std::iter::repeat_n(json!([100.0, 200.0, 2]), 10));
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        *cdp.pend_moves.lock().unwrap() = vec![0, 1, 2];
        let child = seed_child_frame(&driver, true, true);
        let err = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_millis(300)).await.unwrap_err();
        assert!(matches!(err, DriverError::Timeout(_)), "delayed nudge after delayed initial move must not confirm: {err:?}");
        assert!(cdp.moves.lock().unwrap().len() >= 3, "expected arrival, nudge, and return move");
        assert!(cdp.polls.lock().unwrap().len() < 10, "expected seq 2 poll to be observed and rejected");
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);

        // Once the return move delivers seq 3, sync succeeds without blocking on the parked acks.
        let polls = vec![
            json!(false),
            json!(false),
            json!([94.0, 196.0, 1]),
            json!([100.0, 200.0, 2]),
            json!([100.5, 199.5, 3]),
        ];
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        *cdp.pend_moves.lock().unwrap() = vec![0, 1, 2];
        let child = seed_child_frame(&driver, true, true);
        assert!(driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await.unwrap());
        assert_eq!(cdp.moves.lock().unwrap().len(), 3);
        assert!(cdp.polls.lock().unwrap().is_empty(), "expected sync to wait for seq 3");
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn sync_hit_test_accepts_return_after_mixed_acked_and_parked_moves() {
        // Attempt 0's acked move (0) misses both polls. On attempt 1 the nudge (1) stays parked after delivering
        // off-target seq 1, and the acked return (2) misses without inflating `seq_cap`. On attempt 2 the nudge (3)
        // stays parked after delivering off-target seq 2, so the acked return (4) arriving at seq 3 must succeed.
        let mut polls = vec![
            json!(false),
            json!(false),
            json!([94.0, 196.0, 1]),
            json!([94.0, 196.0, 1]),
            json!([94.0, 196.0, 1]),
            json!([93.0, 195.0, 2]),
        ];
        polls.extend(std::iter::repeat_n(json!([100.0, 200.0, 3]), 10));
        let (cdp, driver) = HitSyncCdp::new(polls, false, false);
        *cdp.pend_moves.lock().unwrap() = vec![1, 3];
        let child = seed_child_frame(&driver, true, true);
        let res = driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await;
        assert!(matches!(res, Ok(true)), "expected genuine return at seq 3 to confirm, got {res:?}");
        assert_eq!(cdp.moves.lock().unwrap().len(), 5);
        assert_eq!(cdp.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn drag_from_current_skips_duplicate_arrival_move() {
        let pre_press = |moves: &[Value]| -> Vec<(String, f64, f64)> {
            let mut out = Vec::new();
            for m in moves {
                let kind = m["type"].as_str().unwrap().to_string();
                let is_press = kind == "mousePressed";
                out.push((kind, m["x"].as_f64().unwrap(), m["y"].as_f64().unwrap()));
                if is_press {
                    break;
                }
            }
            out
        };

        let (cdp, driver) = HitSyncCdp::new(vec![json!([100.0, 200.0, 1])], false, false);
        let child = seed_child_frame(&driver, true, true);
        assert!(driver.sync_hit_test(&child, (150.0, 300.0), (100.0, 200.0), Modifiers::NONE, Duration::from_secs(1)).await.unwrap());
        let after_sync = cdp.moves.lock().unwrap().len();
        assert_eq!(after_sync, 1);
        driver.drag_from_current((150.0, 300.0), (260.0, 340.0), &[], Modifiers::NONE).await.into_result().unwrap();
        let moves = cdp.moves.lock().unwrap().clone();
        assert_eq!(pre_press(&moves), vec![("mouseMoved".into(), 150.0, 300.0), ("mousePressed".into(), 150.0, 300.0)]);
        assert_eq!(pre_press(&moves[after_sync..]), vec![("mousePressed".into(), 150.0, 300.0)]);

        let (cdp, driver) = HitSyncCdp::new(vec![], false, false);
        driver.drag((150.0, 300.0), (260.0, 340.0), &[], Modifiers::NONE).await.into_result().unwrap();
        let moves = cdp.moves.lock().unwrap().clone();
        assert_eq!(pre_press(&moves), vec![("mouseMoved".into(), 150.0, 300.0), ("mousePressed".into(), 150.0, 300.0)]);
    }

    struct DragSeqCdp {
        events: tokio::sync::broadcast::Sender<crate::CdpEvent>,
        log: std::sync::Mutex<Vec<(String, Value)>>,
        intercept_drags: std::sync::Mutex<Vec<bool>>,
        disarmed: tokio::sync::Notify,
        intercept_after_held_move: std::sync::Mutex<Option<usize>>,
        held_moves: std::sync::atomic::AtomicUsize,
        fail_drag_type: std::sync::Mutex<Option<&'static str>>,
        pend_press: bool,
        press_sent: tokio::sync::Notify,
    }

    impl DragSeqCdp {
        fn new(intercept_after_held_move: Option<usize>) -> (Arc<Self>, Arc<crate::CdpTabDriver>) {
            let cdp = Arc::new(Self {
                events: tokio::sync::broadcast::channel(16).0,
                log: std::sync::Mutex::new(Vec::new()),
                intercept_drags: std::sync::Mutex::new(Vec::new()),
                disarmed: tokio::sync::Notify::new(),
                intercept_after_held_move: std::sync::Mutex::new(intercept_after_held_move),
                held_moves: 0.into(),
                fail_drag_type: std::sync::Mutex::new(None),
                pend_press: false,
                press_sent: tokio::sync::Notify::new(),
            });
            (cdp.clone(), crate::CdpTabDriver::new(cdp))
        }
    }

    #[async_trait::async_trait]
    impl crate::Cdp for DragSeqCdp {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, crate::CdpError> {
            match method {
                "Input.setInterceptDrags" => {
                    let enabled = params["enabled"].as_bool().unwrap_or(false);
                    self.intercept_drags.lock().unwrap().push(enabled);
                    if !enabled {
                        self.disarmed.notify_waiters();
                    }
                }
                "Input.dispatchMouseEvent" => {
                    let kind = params["type"].as_str().unwrap_or_default().to_string();
                    let held = kind == "mouseMoved" && params["buttons"].as_i64().unwrap_or(0) != 0;
                    self.log.lock().unwrap().push((kind.clone(), params));
                    if kind == "mousePressed" && self.pend_press {
                        self.press_sent.notify_waiters();
                        std::future::pending::<()>().await;
                    }
                    if held {
                        let n = self.held_moves.fetch_add(1, Ordering::SeqCst) + 1;
                        if *self.intercept_after_held_move.lock().unwrap() == Some(n) {
                            let _ = self.events.send(crate::CdpEvent {
                                session_id: None,
                                method: "Input.dragIntercepted".into(),
                                params: json!({ "data": { "items": [], "dragOperationsMask": 1 } }),
                            });
                        }
                    }
                }
                "Input.dispatchDragEvent" => {
                    let kind = params["type"].as_str().unwrap_or_default().to_string();
                    self.log.lock().unwrap().push((kind.clone(), params));
                    if self.fail_drag_type.lock().unwrap().is_some_and(|f| f == kind) {
                        *self.fail_drag_type.lock().unwrap() = None;
                        return Err(crate::CdpError::Protocol(format!("{kind} failed")));
                    }
                }
                _ => {}
            }
            Ok(json!({}))
        }

        fn events(&self) -> tokio::sync::broadcast::Receiver<crate::CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn horizontal_and_vertical_drags_stay_collinear_without_reversal_or_stall() {
        // Empty steps: purely horizontal drag inserts a single collinear step and never shifts y.
        let (cdp, driver) = DragSeqCdp::new(None);
        let started = tokio::time::Instant::now();
        let out = driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE).await.into_result().unwrap();
        assert_eq!(out, DragOutcome::NotDraggable);
        assert!(started.elapsed() <= DRAG_INTERCEPT_GRACE + Duration::from_millis(5), "took {:?}", started.elapsed());
        let held: Vec<(f64, f64)> = cdp
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, p)| k == "mouseMoved" && p["buttons"].as_i64().unwrap_or(0) != 0)
            .map(|(_, p)| (p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()))
            .collect();
        assert_eq!(held, vec![(16.0, 20.0), (100.0, 20.0)]);
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);

        // Empty steps: purely vertical drag never shifts x; sub-threshold steps get one collinear step before `to`.
        let (cdp, driver) = DragSeqCdp::new(None);
        let sub = [PointerStep { x: 10.0, y: 22.0, delay_ms: 0.0 }];
        driver.drag((10.0, 20.0), (10.0, 100.0), &sub, Modifiers::NONE).await.into_result().unwrap();
        let held: Vec<(f64, f64)> = cdp
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, p)| k == "mouseMoved" && p["buttons"].as_i64().unwrap_or(0) != 0)
            .map(|(_, p)| (p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()))
            .collect();
        assert_eq!(held, vec![(10.0, 22.0), (10.0, 26.0), (10.0, 100.0)]);

        // Caller steps starting close to `from` (1-2 px) walk monotonically with no backward reversal.
        let (cdp, driver) = DragSeqCdp::new(None);
        let steps = [11.0, 13.0, 17.0, 40.0, 75.0].map(|x| PointerStep { x, y: 20.0, delay_ms: 0.0 });
        let started = tokio::time::Instant::now();
        driver.drag((10.0, 20.0), (100.0, 20.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        assert!(started.elapsed() <= DRAG_INTERCEPT_GRACE + Duration::from_millis(5), "took {:?}", started.elapsed());
        let held: Vec<(f64, f64)> = cdp
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, p)| k == "mouseMoved" && p["buttons"].as_i64().unwrap_or(0) != 0)
            .map(|(_, p)| (p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()))
            .collect();
        assert_eq!(held, vec![(11.0, 20.0), (13.0, 20.0), (17.0, 20.0), (40.0, 20.0), (75.0, 20.0), (100.0, 20.0)]);

        // Zero-length drag (from == to) does not jump (+5, +5) or stall.
        let (cdp, driver) = DragSeqCdp::new(None);
        let started = tokio::time::Instant::now();
        let out = driver.drag((10.0, 20.0), (10.0, 20.0), &[], Modifiers::NONE).await.into_result().unwrap();
        assert_eq!(out, DragOutcome::NotDraggable);
        assert_eq!(started.elapsed(), Duration::ZERO);
        let kinds: Vec<String> = cdp.log.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(kinds, vec!["mouseMoved", "mousePressed", "mouseReleased"]);
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn html5_drag_stops_mouse_moved_after_intercept_and_paces_drag_events() {
        // Intercept on the 2nd held move (x = 18, first past threshold).
        let (cdp, driver) = DragSeqCdp::new(Some(2));
        let steps = [
            PointerStep { x: 12.0, y: 20.0, delay_ms: 10.0 },
            PointerStep { x: 18.0, y: 20.0, delay_ms: 10.0 },
            PointerStep { x: 40.0, y: 20.0, delay_ms: 10.0 },
            PointerStep { x: 70.0, y: 20.0, delay_ms: 10.0 },
        ];
        let started = tokio::time::Instant::now();
        let out = driver.drag((10.0, 20.0), (100.0, 20.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        assert_eq!(out, DragOutcome::Dropped);
        assert!(started.elapsed() >= Duration::from_millis(40) + DRAG_DROP_SETTLE, "took {:?}", started.elapsed());
        let seq: Vec<(String, f64, f64)> = cdp
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|(k, p)| (k.clone(), p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()))
            .collect();
        assert_eq!(
            seq,
            vec![
                ("mouseMoved".into(), 10.0, 20.0),
                ("mousePressed".into(), 10.0, 20.0),
                ("mouseMoved".into(), 12.0, 20.0),
                ("mouseMoved".into(), 18.0, 20.0),
                ("dragEnter".into(), 40.0, 20.0),
                ("dragOver".into(), 70.0, 20.0),
                ("dragOver".into(), 100.0, 20.0),
                ("drop".into(), 100.0, 20.0),
                ("mouseReleased".into(), 100.0, 20.0),
            ]
        );
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
        assert!(driver.shared.state.lock().unwrap().drag_data.is_none());
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);

        // Zero-delay empty-steps HTML5 drag stays fast and emits dragEnter -> dragOver -> drop at `to`.
        let (cdp, driver) = DragSeqCdp::new(Some(1));
        let started = tokio::time::Instant::now();
        let out = driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE).await.into_result().unwrap();
        assert_eq!(out, DragOutcome::Dropped);
        assert!(started.elapsed() < Duration::from_millis(5), "took {:?}", started.elapsed());
        let kinds: Vec<String> = cdp.log.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(kinds, vec!["mouseMoved", "mousePressed", "mouseMoved", "dragEnter", "dragOver", "drop", "mouseReleased"]);
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test]
    async fn drag_disarms_on_drag_event_error_and_cancellation() {
        // Failure during dragOver sends dragCancel before releasing outside the viewport and disarms once.
        let (cdp, driver) = DragSeqCdp::new(Some(1));
        *cdp.fail_drag_type.lock().unwrap() = Some("dragOver");
        let res = driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE).await;
        assert!(matches!(res, DragDelivery::Uncertain { button_may_be_held: false, .. }), "{res:?}");
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
        let (kinds, cancel_xy): (Vec<String>, Option<(f64, f64)>) = {
            let log = cdp.log.lock().unwrap();
            let kinds = log.iter().map(|(k, _)| k.clone()).collect();
            let cancel_xy = log
                .iter()
                .find(|(k, _)| k.as_str() == "dragCancel")
                .map(|(_, p)| (p["x"].as_f64().unwrap(), p["y"].as_f64().unwrap()));
            (kinds, cancel_xy)
        };
        assert_eq!(
            kinds,
            vec!["mouseMoved", "mousePressed", "mouseMoved", "dragEnter", "dragOver", "dragCancel", "mouseReleased"]
        );
        assert_eq!(cancel_xy, Some((100.0, 20.0)));
        assert!(driver.shared.state.lock().unwrap().drag_data.is_none());
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);

        // Aborting dispatch_drag mid-flight still disarms Input.setInterceptDrags via the drop guard.
        let cdp = Arc::new(DragSeqCdp {
            events: tokio::sync::broadcast::channel(16).0,
            log: std::sync::Mutex::new(Vec::new()),
            intercept_drags: std::sync::Mutex::new(Vec::new()),
            disarmed: tokio::sync::Notify::new(),
            intercept_after_held_move: std::sync::Mutex::new(None),
            held_moves: 0.into(),
            fail_drag_type: std::sync::Mutex::new(None),
            pend_press: true,
            press_sent: tokio::sync::Notify::new(),
        });
        let driver = crate::CdpTabDriver::new(cdp.clone());
        let pressed = cdp.press_sent.notified();
        let disarmed = cdp.disarmed.notified();
        tokio::pin!(pressed, disarmed);
        pressed.as_mut().enable();
        disarmed.as_mut().enable();
        let task = tokio::spawn(async move {
            driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE).await
        });
        pressed.await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_millis(500), disarmed).await.expect("expected disarm on cancel");
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, false]);
    }

    #[tokio::test]
    async fn cancelled_drag_does_not_disarm_immediate_retry() {
        let cdp = Arc::new(DragSeqCdp {
            events: tokio::sync::broadcast::channel(16).0,
            log: std::sync::Mutex::new(Vec::new()),
            intercept_drags: std::sync::Mutex::new(Vec::new()),
            disarmed: tokio::sync::Notify::new(),
            intercept_after_held_move: std::sync::Mutex::new(None),
            held_moves: 0.into(),
            fail_drag_type: std::sync::Mutex::new(None),
            pend_press: true,
            press_sent: tokio::sync::Notify::new(),
        });
        let driver = crate::CdpTabDriver::new(cdp.clone());

        let mut drag_a = Box::pin(driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE));
        let pressed_a = cdp.press_sent.notified();
        tokio::pin!(pressed_a);
        pressed_a.as_mut().enable();
        tokio::select! {
            biased;
            res = &mut drag_a => panic!("drag A unexpectedly finished: {res:?}"),
            _ = &mut pressed_a => {}
        }
        drop(drag_a);

        // Start drag B immediately without waiting for drag A's spawned cleanup task.
        let mut drag_b = Box::pin(driver.drag((10.0, 20.0), (100.0, 20.0), &[], Modifiers::NONE));
        let pressed_b = cdp.press_sent.notified();
        let disarmed = cdp.disarmed.notified();
        tokio::pin!(pressed_b, disarmed);
        pressed_b.as_mut().enable();
        disarmed.as_mut().enable();
        tokio::select! {
            biased;
            res = &mut drag_b => panic!("drag B unexpectedly finished: {res:?}"),
            _ = &mut pressed_b => {}
        }

        // Let drag A's spawned cleanup task run while drag B stays active.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *cdp.intercept_drags.lock().unwrap(),
            vec![true, true],
            "cancelled drag A must not send enabled: false after drag B armed"
        );

        // Dropping drag B still disarms interception once.
        drop(drag_b);
        tokio::time::timeout(Duration::from_millis(500), disarmed).await.expect("expected disarm on drag B cancel");
        assert_eq!(*cdp.intercept_drags.lock().unwrap(), vec![true, true, false]);
    }
}
