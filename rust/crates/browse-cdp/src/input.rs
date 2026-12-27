//! CDP input translation: maps DOM `KeyEvent` / `PointerEvent` to CDP `Input.dispatchKeyEvent` /
//! `Input.dispatchMouseEvent` parameters (Windows virtual key codes, key location, macOS editing commands).

use std::borrow::Cow;
use std::time::Duration;

use browse_core::{DragDelivery, DragOutcome, DriverResult, KeyEvent, Modifiers, MouseButton, PointerEvent, PointerStep, TabDriver};

use crate::wire::map_cdp_error;
use serde_json::{Value, json};

/// A held-button move slower than this ends a drag's path early: hidden tabs where a field has had focus answer each
/// move in ~1 s instead of a few ms, so a full path would outlast the call's timeout before the drop.
const SLOW_DRAG_MOVE: Duration = Duration::from_millis(250);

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
        && (1..=12).contains(&number)
    {
        return (111 + number, 0);
    }
    let fallback = key.chars().next().map(|c| c.to_ascii_uppercase() as i64).unwrap_or(0);
    (fallback, 0)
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
        let mut commit_down: Option<(i64, u64)> = None;
        let mut commit_up: Option<i64> = None;
        let mut cancel_drag_modifiers: Option<Modifiers> = None;
        let params = match event {
            PointerEvent::Move { x, y, modifiers } => {
                let buttons = self.shared.state.lock().unwrap().buttons;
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
                    // A released pointer carries no pressure.
                    "force": 0.0,
                })
            }
            PointerEvent::Wheel { x, y, delta_x, delta_y, modifiers } => json!({
                "type": "mouseWheel",
                "x": x,
                "y": y,
                "deltaX": delta_x,
                "deltaY": delta_y,
                "modifiers": modifiers.bits() as i64,
            }),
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
                            "x": 0.0,
                            "y": 0.0,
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

    pub(crate) async fn dispatch_drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
    ) -> DragDelivery {
        self.shared.state.lock().unwrap().drag_data = None;
        let _ = self
            .shared
            .cdp
            .send("Input.setInterceptDrags", json!({ "enabled": true }), None)
            .await;
        if let Err(err) = self.pointer(PointerEvent::Move { x: from.0, y: from.1, modifiers }).await {
            let _ = self.shared.cdp.send("Input.setInterceptDrags", json!({ "enabled": false }), None).await;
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
            let _ = self.shared.cdp.send("Input.setInterceptDrags", json!({ "enabled": false }), None).await;
            return DragDelivery::from_press_error(err);
        }
        let mut last = from;
        let nudge = (
            from.0 + (to.0 - from.0).signum() * 5.0,
            from.1 + (to.1 - from.1).signum() * 5.0,
        );
        let nudge_started = std::time::Instant::now();
        let nudge_res = self.pointer(PointerEvent::Move { x: nudge.0, y: nudge.1, modifiers }).await;
        let mut slow = nudge_started.elapsed() > SLOW_DRAG_MOVE;
        if nudge_res.is_ok() {
            last = nudge;
            let mut rx = self.shared.drag_watch.subscribe();
            let _ = tokio::time::timeout(
                Duration::from_millis(150),
                rx.wait_for(|_| self.shared.state.lock().unwrap().drag_data.is_some()),
            )
            .await;
        }
        let _ = self
            .shared
            .cdp
            .send("Input.setInterceptDrags", json!({ "enabled": false }), None)
            .await;

        let outcome: DriverResult<DragOutcome> = async {
            nudge_res?;
            let data = self.shared.state.lock().unwrap().drag_data.clone();
            for step in steps {
                if slow {
                    break;
                }
                if step.delay_ms > 0.0 {
                    tokio::time::sleep(Duration::from_micros((step.delay_ms * 1000.0) as u64)).await;
                }
                let started = std::time::Instant::now();
                self.pointer(PointerEvent::Move { x: step.x, y: step.y, modifiers }).await?;
                slow = started.elapsed() > SLOW_DRAG_MOVE;
                last = (step.x, step.y);
            }
            self.pointer(PointerEvent::Move { x: to.0, y: to.1, modifiers }).await?;
            last = to;

            if let Some(data) = data {
                for kind in ["dragEnter", "dragOver", "drop"] {
                    self.cdp
                        .send(
                            "Input.dispatchDragEvent",
                            json!({
                                "type": kind,
                                "x": to.0,
                                "y": to.1,
                                "data": data,
                                "modifiers": modifiers.bits() as i64,
                            }),
                            None,
                        )
                        .await
                        .map_err(map_cdp_error)?;
                }
                self.shared.state.lock().unwrap().drag_data = None;
                Ok(DragOutcome::Dropped)
            } else {
                Ok(DragOutcome::NotDraggable)
            }
        }
        .await;

        // Release outside the viewport when the drag failed so it neither clicks the start element nor drops mid-path.
        let (release_at, click_count) = if outcome.is_ok() { (last, 1) } else { ((-1.0, -1.0), 0) };
        let up_res = self
            .pointer(PointerEvent::Up {
                x: release_at.0,
                y: release_at.1,
                button: MouseButton::Left,
                click_count,
                modifiers,
            })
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

    #[tokio::test]
    async fn slow_held_moves_cut_the_drag_path_short_and_still_drop() {
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        *cdp.held_move_delay.lock().unwrap() = Some(SLOW_DRAG_MOVE + Duration::from_millis(50));
        let steps: Vec<PointerStep> = (1..20).map(|i| PointerStep { x: 10.0 + i as f64 * 2.0, y: 20.0 + i as f64 * 2.0, delay_ms: 0.0 }).collect();
        let started = std::time::Instant::now();
        driver.drag((10.0, 20.0), (50.0, 60.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "drag took {:?}", started.elapsed());
        {
            let sent = cdp.sent.lock().unwrap();
            let held = sent.iter().filter(|e| e["type"] == "mouseMoved" && e["buttons"] != 0).count();
            assert_eq!(held, 2, "nudge and final move only");
            let last_move = sent.iter().rev().find(|e| e["type"] == "mouseMoved").unwrap();
            assert_eq!((&last_move["x"], &last_move["y"]), (&json!(50.0), &json!(60.0)));
            assert_eq!(sent.last().unwrap()["type"], "mouseReleased");
        }
        assert_eq!(driver.shared.state.lock().unwrap().buttons, 0);

        // Fast moves still walk the whole path.
        let (cdp, driver) = PointerCdp::driver(DownMode::Ok);
        driver.drag((10.0, 20.0), (50.0, 60.0), &steps, Modifiers::NONE).await.into_result().unwrap();
        let held = cdp.sent.lock().unwrap().iter().filter(|e| e["type"] == "mouseMoved" && e["buttons"] != 0).count();
        assert_eq!(held, steps.len() + 2);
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
}
