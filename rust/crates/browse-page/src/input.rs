//! Mouse and keyboard over `browse_core::TabDriver`, human-like when the setting is on.

use std::future::Future;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use browse_core::{
    Delivery, DragDelivery, DragOutcome, DriverError, FrameId, KeyEvent, Modifiers, MouseButton, PointerEvent, PointerStep,
    SideEffect, TabDriver,
};
use tokio::sync::MutexGuard;

use crate::human::{self, InputState, Point};
use crate::page::{Element, TabPage};

/// Input stopped because a JavaScript dialog opened; the action's result reports the dialog.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a dialog opened")
    }
}

impl std::error::Error for Interrupted {}

pub(crate) use crate::keys::LAYOUTS_LAB;
pub use crate::keys::{
    KeyChord, KeyDef, KeySpec, Modifier, char_definition, char_definition_in, key_definition, key_definition_in,
    modifier_flag, parse_combo, parse_combo_in,
};

/// Input on one tab; holding it serializes input, so a press never overtakes the movement before it.
pub struct Input<'a> {
    page: &'a Arc<TabPage>,
    driver: Arc<dyn TabDriver>,
    state: MutexGuard<'a, InputState>,
    human: bool,
    mac: bool,
    layouts: bool,
    shift_enter: bool,
    viewport: Option<(f64, f64)>,
    pub modifiers: Modifiers,
    bounded: bool,
    pressed: bool,
    released: bool,
    /// Monotonic count of side-effecting dispatches (accepted or cut off mid-flight) on this `Input`.
    dispatches: u64,
    /// Element target that `actions::reach` just hit-tested at `point` (non-forced), awaiting compositor routing
    /// verification when `timeout` is set and post-move hit-test revalidation after probing or a human drag approach.
    target_frame: Option<ExpectedFrame>,
}

pub(crate) struct ExpectedFrame {
    element: Element,
    name: String,
    point: Point,
    local: Point,
    /// Present when `actions::reach` scrolled a child frame and compositor routing must be synced before pressing.
    timeout: Option<std::time::Duration>,
}

/// Scoped input step tracking phase-local dispatches without clearing cumulative `Input` delivery state.
pub(crate) struct InputPhase<'b, 'a> {
    input: &'b mut Input<'a>,
    effect: SideEffect,
    start_dispatches: u64,
}

impl<'a> std::ops::Deref for InputPhase<'_, 'a> {
    type Target = Input<'a>;
    fn deref(&self) -> &Self::Target {
        self.input
    }
}

impl std::ops::DerefMut for InputPhase<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.input
    }
}

impl InputPhase<'_, '_> {
    /// Whether this phase (including any nested phase) dispatched a side effect.
    pub(crate) fn phase_dispatched(&self) -> bool {
        self.input.dispatches > self.start_dispatches
    }

    /// Wraps the step's result in a [`Delivery`] using whether this phase dispatched a side effect.
    ///
    /// Cumulative dispatch on the underlying [`Input`] is preserved; callers surfacing a `NotSent`
    /// error after an earlier step on the same [`Input`] should use [`Self::finish_with_prior`] or
    /// check [`Input::dispatched`].
    pub(crate) fn finish<T>(self, result: Result<T>) -> Delivery<T, anyhow::Error> {
        match result {
            Ok(value) => Delivery::Acked(value),
            Err(err) if self.phase_dispatched() => Delivery::Uncertain { err, effect: self.effect },
            Err(err) => Delivery::NotSent(err),
        }
    }

    /// Like [`Self::finish`], but upgrades a phase-local `NotSent` to `Uncertain` with `prior` when an
    /// earlier step on the same [`Input`] already dispatched a side effect.
    pub(crate) fn finish_with_prior<T>(self, result: Result<T>, prior: SideEffect) -> Delivery<T, anyhow::Error> {
        let had_prior = self.start_dispatches > 0;
        match self.finish(result) {
            Delivery::NotSent(err) if had_prior => Delivery::Uncertain { err, effect: prior },
            other => other,
        }
    }
}

/// RAII guard that routes [`Input`] dispatches through an eviction-scoped driver and restores the prior driver on
/// drop (including early `?` returns and future cancellation).
pub(crate) struct ScopedInput<'i, 'a> {
    input: &'i mut Input<'a>,
    prev: Option<Arc<dyn TabDriver>>,
}

impl<'a> std::ops::Deref for ScopedInput<'_, 'a> {
    type Target = Input<'a>;
    fn deref(&self) -> &Self::Target {
        self.input
    }
}

impl std::ops::DerefMut for ScopedInput<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.input
    }
}

impl Drop for ScopedInput<'_, '_> {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            self.input.driver = prev;
        }
    }
}

struct CancelButtonGuard<'b> {
    page: &'b TabPage,
    state: &'b mut InputState,
    bit: i64,
    armed: &'b std::sync::atomic::AtomicBool,
}
impl Drop for CancelButtonGuard<'_> {
    fn drop(&mut self) {
        if self.armed.load(std::sync::atomic::Ordering::Relaxed) && self.page.dialog().is_none() {
            self.state.buttons |= self.bit;
            self.state.abandoned_buttons |= self.bit;
        }
    }
}

/// Tracks exact modifier keys acquired by [`Input::press`] and [`Input::type_text`] so cancellation or a failed release leaves them in
/// [`InputState::abandoned_modifiers`] for reconciliation before further input.
struct HeldModifiersGuard<'b, 'a> {
    input: &'b mut Input<'a>,
    held: Vec<KeyDef>,
}

impl HeldModifiersGuard<'_, '_> {
    async fn acquire(&mut self, def: KeyDef) -> Result<()> {
        if self.input.human {
            self.input.state.before_key().await;
        }
        if self.input.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        // Record before dispatching so cancelling an in-flight or acknowledged key_down still reconciles it.
        self.held.push(def.clone());
        match self.input.dispatch_key_down(&def).await {
            Ok(()) => Ok(()),
            Err(err) => {
                if !lost_contact(&err) && err.downcast_ref::<Interrupted>().is_none() {
                    self.held.pop();
                    self.input.modifiers.remove(modifier_flag(&def.key));
                }
                Err(err)
            }
        }
    }

    async fn release_all(&mut self) -> Result<()> {
        let mut first_err: Option<anyhow::Error> = None;
        let mut idx = self.held.len();
        while idx > 0 {
            idx -= 1;
            let def = self.held[idx].clone();
            match self.input.release_modifier(&def).await {
                Ok(()) => {
                    self.held.remove(idx);
                }
                Err(err) => {
                    first_err.get_or_insert(err);
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for HeldModifiersGuard<'_, '_> {
    fn drop(&mut self) {
        for def in self.held.drain(..) {
            self.input.record_abandoned_modifier(def);
        }
    }
}

enum DispatchOutcome {
    Acked,
    TimedOut,
}

const BOUNDED_REPLY: std::time::Duration = std::time::Duration::from_millis(800);
/// Hidden Chromium tabs pause BeginMainFrame so `mouseMoved` stalls 5 s until `mousePressed` flushes it;
/// active tabs ack in ~1–3 ms so `mouseenter` dialogs still pause before `down`.
const MOVE_ACK_WAIT: std::time::Duration = std::time::Duration::from_millis(15);
/// Just outside the viewport, so releasing a cancelled press or failed drag neither clicks the pressed element nor
/// drops onto anything inside the page.
const CANCEL_RELEASE: Point = Point { x: -1.0, y: -1.0 };

impl Drop for Input<'_> {
    fn drop(&mut self) { self.state.clear_target_widths(); }
}

impl<'a> Input<'a> {
    pub async fn new(page: &'a Arc<TabPage>, human: bool) -> Input<'a> {
        let mut state = page.input.lock().await;
        state.clear_target_widths();
        let mac = page
            .platform()
            .map(|p| p.to_ascii_lowercase().contains("mac"))
            .unwrap_or(false);
        let driver = page.driver().clone();
        let mut modifiers = Modifiers::NONE;
        for def in &state.abandoned_modifiers {
            modifiers.insert(modifier_flag(&def.key));
        }
        let mut input = Input { page, driver, state, human, mac, layouts: false, shift_enter: false, viewport: None, modifiers, bounded: false, pressed: false, released: false, dispatches: 0, target_frame: None };
        let _ = input.release_abandoned().await;
        input
    }

    /// Temporarily scopes input dispatches to `budget` (when `Some`), restoring the previous driver on drop.
    pub(crate) fn with_eviction(&mut self, budget: Option<&browse_core::EvictionBudget>) -> ScopedInput<'_, 'a> {
        let prev = budget.map(|b| {
            let next = browse_core::scoped_driver(self.page.driver(), b.clone());
            std::mem::replace(&mut self.driver, next)
        });
        ScopedInput { input: self, prev }
    }

    fn record_abandoned_modifier(&mut self, def: KeyDef) {
        self.modifiers.insert(modifier_flag(&def.key));
        if !self.state.abandoned_modifiers.iter().any(|m| m.code == def.code) {
            self.state.abandoned_modifiers.push(def);
        }
    }

    /// Releases any modifier keys left down or uncertain by a cancelled, timed-out, or failed release, in reverse press order.
    async fn release_abandoned_modifiers(&mut self) -> Result<()> {
        let pending: Vec<KeyDef> = self.state.abandoned_modifiers.iter().rev().cloned().collect();
        let driver = self.driver.clone();
        let mut first_err: Option<anyhow::Error> = None;
        for def in pending {
            if self.page.blocking_dialog().is_some() {
                return Err(Interrupted.into());
            }
            let flag = modifier_flag(&def.key);
            let mut next_modifiers = self.modifiers;
            if !self.state.abandoned_modifiers.iter().any(|m| m.code != def.code && modifier_flag(&m.key) == flag) {
                next_modifiers.remove(flag);
            }
            let event = KeyEvent {
                down: false,
                key: def.key.clone(),
                code: def.code.clone(),
                text: String::new(),
                modifiers: next_modifiers,
                mac: self.mac,
            };
            let outcome = tokio::select! {
                biased;
                result = driver.key(event) => result.map_err(crate::page::driver_error),
                _ = self.page.dialog_pauses() => Err(Interrupted.into()),
                _ = tokio::time::sleep(BOUNDED_REPLY) => Err(anyhow::Error::new(DriverError::Timeout(BOUNDED_REPLY))
                    .context(format!("timed out releasing abandoned {} modifier", def.code))),
            };
            match outcome {
                Ok(()) => {
                    self.state.abandoned_modifiers.retain(|m| m.code != def.code);
                    self.modifiers = next_modifiers;
                }
                Err(error) if error.downcast_ref::<Interrupted>().is_some() => {
                    return Err(error);
                }
                Err(error) => {
                    first_err.get_or_insert(error);
                }
            }
        }
        match first_err {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Releases any modifiers or mouse buttons left down or uncertain by a cancelled, timed-out, or failed press before the next input action.
    async fn release_abandoned(&mut self) -> Result<()> {
        if self.state.abandoned_buttons & Self::button_bit("left") == 0 {
            self.state.drag_start = None;
        }
        if self.state.abandoned_buttons == 0 && self.state.abandoned_modifiers.is_empty() {
            return Ok(());
        }
        let mut first_err: Option<anyhow::Error> = None;
        if !self.state.abandoned_modifiers.is_empty()
            && let Err(error) = self.release_abandoned_modifiers().await
        {
            if error.downcast_ref::<Interrupted>().is_some() {
                let remaining = std::mem::take(&mut self.state.abandoned_buttons);
                self.state.buttons &= !remaining;
                self.state.drag_start = None;
                return Err(error);
            }
            first_err.get_or_insert(error);
        }
        if self.state.abandoned_buttons == 0 {
            return match first_err {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        let abandoned = self.state.abandoned_buttons;
        let driver = self.driver.clone();
        for name in ["left", "right", "middle", "back", "forward"] {
            let bit = Self::button_bit(name);
            if abandoned & bit == 0 {
                continue;
            }
            if name == "left" && self.page.dialog().is_none() {
                match self.release_failed_drag().await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) if self.page.dialog().is_none() => {
                        // Releasing where the drag got to would drop it on the target: keep the button for the next action.
                        first_err.get_or_insert(error);
                        continue;
                    }
                    Err(_) => {}
                }
            }
            if self.page.dialog().is_some() {
                let remaining = std::mem::take(&mut self.state.abandoned_buttons);
                self.state.buttons &= !remaining;
                self.state.drag_start = None;
                return if self.page.blocking_dialog().is_some() { Err(Interrupted.into()) } else { first_err.map_or(Ok(()), Err) };
            }
            let event = PointerEvent::Up {
                x: CANCEL_RELEASE.x, y: CANCEL_RELEASE.y, button: MouseButton::from_name(name).unwrap_or(MouseButton::Left),
                click_count: 0, modifiers: self.modifiers,
            };
            let outcome = tokio::select! {
                biased;
                result = driver.pointer(event) => result.map_err(crate::page::driver_error),
                _ = self.page.dialog_pauses() => {
                    let remaining = std::mem::take(&mut self.state.abandoned_buttons);
                    self.state.buttons &= !remaining;
                    self.state.drag_start = None;
                    return Err(Interrupted.into());
                }
                _ = tokio::time::sleep(BOUNDED_REPLY) => Err(anyhow!("timed out releasing abandoned {name} mouse button")),
            };
            match outcome {
                Ok(()) => {
                    self.state.abandoned_buttons &= !bit;
                    self.state.buttons &= !bit;
                    // Clear rather than storing (-1, -1), so later curves and scrolls pick an in-viewport point.
                    self.state.pointer = None;
                }
                Err(error) => {
                    if first_err.is_none() {
                        first_err = Some(error);
                    }
                }
            }
        }
        match first_err {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Releases the left button a failed or cancelled drag left down just outside the viewport: first a move there
    /// with the button still held, then a release with `click_count: 0`. Pages that drop wherever the pointer last
    /// moved need the move, and leaving the viewport avoids both dropping on the page and clicking where the drag
    /// started. Ok(false) when no failed drag is waiting, so the caller releases as usual.
    ///
    /// Hidden tabs can stall a move for seconds until a press or release flushes it, so a slow move is not a failure:
    /// the release goes out after it (CDP keeps input in order). Only a move that errors (a popup or dialog took the
    /// page) keeps the button down, so it isn't released over the target.
    async fn release_failed_drag(&mut self) -> Result<bool> {
        let bit = Self::button_bit("left");
        if self.state.drag_start.is_none() {
            return Ok(false);
        }
        if (self.state.buttons | self.state.abandoned_buttons) & bit == 0 {
            self.state.drag_start = None;
            return Ok(false);
        }
        let modifiers = self.modifiers;
        let driver = self.driver.clone();
        let mut move_fut = driver.pointer(PointerEvent::Move { x: CANCEL_RELEASE.x, y: CANCEL_RELEASE.y, modifiers });
        let mut move_done = tokio::select! {
            biased;
            _ = self.page.dialog_pauses() => return Err(Interrupted.into()),
            result = &mut move_fut => { result.map_err(crate::page::driver_error)?; true }
            _ = tokio::time::sleep(MOVE_ACK_WAIT) => false,
        };
        // Clear rather than storing (-1, -1), so later curves and scrolls pick an in-viewport point.
        self.state.pointer = None;
        let mut up_fut = driver.pointer(PointerEvent::Up {
            x: CANCEL_RELEASE.x, y: CANCEL_RELEASE.y, button: MouseButton::Left, click_count: 0, modifiers,
        });
        let deadline = tokio::time::sleep(BOUNDED_REPLY);
        tokio::pin!(deadline);
        let released = loop {
            tokio::select! {
                biased;
                _ = self.page.dialog_pauses() => return Err(Interrupted.into()),
                // Polled only to drive it; the release's answer is what counts, and it comes after the move's.
                _ = &mut move_fut, if !move_done => move_done = true,
                result = &mut up_fut => break result.map_err(crate::page::driver_error),
                _ = &mut deadline => break Err(anyhow!("timed out releasing the left mouse button after a failed drag")),
            }
        };
        released?;
        self.state.buttons &= !bit;
        self.state.abandoned_buttons &= !bit;
        self.state.drag_start = None;
        Ok(true)
    }

    pub fn human(&self) -> bool {
        self.human
    }

    /// Types Cyrillic and Greek letters as keys on their layout's physical keys (Labs), instead of inserting them.
    pub fn set_layouts(&mut self, layouts: bool) {
        self.layouts = layouts;
    }

    pub fn layouts(&self) -> bool {
        self.layouts
    }

    /// Types newlines as Shift+Enter (Labs), the line break web chats take without sending the message.
    pub fn set_shift_enter(&mut self, shift_enter: bool) {
        self.shift_enter = shift_enter;
    }

    pub fn mac(&self) -> bool {
        self.mac
    }

    pub fn pointer(&self) -> Option<Point> {
        self.state.pointer
    }

    /// Whether a mouse button press was sent to the page.
    pub fn pressed(&self) -> bool {
        self.pressed
    }

    /// Whether a mouse release went out in this action, even if its answer never came back.
    pub fn released(&self) -> bool {
        self.released
    }

    /// Whether any side-effecting input (press, click, key, text, or drag) was accepted or cut off mid-flight.
    pub fn dispatched(&self) -> bool {
        self.dispatches > 0
    }

    /// Marks that a DOM-mutating helper (e.g. `selectOptions` or value-setting `fill`) ran or may have run.
    pub fn mark_dispatched(&mut self) {
        self.dispatches = self.dispatches.saturating_add(1);
    }

    /// Starts one input step with a phase-local dispatch baseline while preserving cumulative dispatch state.
    pub(crate) fn phase(&mut self, effect: SideEffect) -> InputPhase<'_, 'a> {
        let start_dispatches = self.dispatches;
        InputPhase { input: self, effect, start_dispatches }
    }

    /// Classifies a single side-effecting command's result into a [`Delivery`] and records it whenever
    /// the command succeeded or may have reached the page (interruption, timeout, or disconnect).
    fn record_delivery<T>(&mut self, result: Result<T>, effect: SideEffect) -> Delivery<T, anyhow::Error> {
        let delivery = match result {
            Ok(value) => Delivery::Acked(value),
            Err(err) if lost_contact(&err) => Delivery::Uncertain { err, effect },
            Err(err) => Delivery::NotSent(err),
        };
        if !matches!(delivery, Delivery::NotSent(_)) {
            self.mark_dispatched();
        }
        delivery
    }

    /// Wraps a step result in a [`Delivery`] using whether this `Input` already dispatched a side effect.
    pub(crate) fn delivery<T>(&self, result: Result<T>, effect: SideEffect) -> Delivery<T, anyhow::Error> {
        match result {
            Ok(value) => Delivery::Acked(value),
            Err(err) if self.dispatched() => Delivery::Uncertain { err, effect },
            Err(err) => Delivery::NotSent(err),
        }
    }

    /// Wraps a step result in a [`Delivery`] and resolves post-dispatch uncertainty.
    pub(crate) fn finish<T>(&self, result: Result<T>, effect: SideEffect) -> Result<T> {
        after_dispatch(self.delivery(result, effect))
    }

    async fn dispatch<F, Fut>(&self, send: F) -> Result<()>
    where
        F: FnOnce(Arc<dyn TabDriver>) -> Fut + Send + 'static,
        Fut: Future<Output = std::result::Result<(), DriverError>> + Send + 'static,
    {
        Self::dispatch_on(self.page, self.driver.clone(), self.bounded, send).await.map(|_| ())
    }

    async fn dispatch_on<F, Fut>(page: &TabPage, driver: Arc<dyn TabDriver>, bounded: bool, send: F) -> Result<DispatchOutcome>
    where
        F: FnOnce(Arc<dyn TabDriver>) -> Fut + Send + 'static,
        Fut: Future<Output = std::result::Result<(), DriverError>> + Send + 'static,
    {
        if page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let fut = send(driver);
        tokio::pin!(fut);
        let held = async move {
            if bounded {
                tokio::time::sleep(BOUNDED_REPLY).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            result = &mut fut => result.map_err(crate::page::driver_error).map(|()| DispatchOutcome::Acked),
            _ = page.dialog_pauses() => Err(Interrupted.into()),
            _ = held => Ok(DispatchOutcome::TimedOut),
        }
    }

    async fn pace<F, Fut>(&self, gap_ms: Option<f64>, send: F) -> Result<()>
    where
        F: FnOnce(Arc<dyn TabDriver>) -> Fut + Send + 'static,
        Fut: Future<Output = std::result::Result<(), DriverError>> + Send + 'static,
    {
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let started = tokio::time::Instant::now();
        let driver = self.driver.clone();
        // Await the event in place so timed-out calls don't outlive the step as detached tasks.
        let limit = gap_ms.map_or(MOVE_ACK_WAIT, |ms| std::time::Duration::from_micros((ms.max(0.0) * 1000.0) as u64));
        let _ = tokio::time::timeout(limit, send(driver)).await;
        if gap_ms.is_some() {
            let remaining = limit.saturating_sub(started.elapsed());
            if !remaining.is_zero() {
                tokio::time::sleep(remaining).await;
            }
        }
        Ok(())
    }

    pub async fn viewport_size(&mut self) -> Option<(f64, f64)> {
        self.viewport().await
    }

    async fn viewport(&mut self) -> Option<(f64, f64)> {
        if self.viewport.is_none()
            && let Ok(metrics) = self.driver.viewport().await
            && let (Some(w), Some(h)) = (metrics.layout_width, metrics.layout_height)
            && w > 0.0
            && h > 0.0
        {
            self.viewport = Some((w, h));
        }
        self.viewport
    }

    fn button_bit(button: &str) -> i64 {
        match button {
            "left" => 1,
            "right" => 2,
            "middle" => 4,
            "back" => 8,
            "forward" => 16,
            _ => 0,
        }
    }

    pub fn aim_in_box(&mut self, target: Point, width: f64, height: f64) -> Point {
        self.state.aim_in_box(target, width, height)
    }

    pub fn mark_aimed(&mut self, point: Point) {
        self.state.mark_aimed(point);
    }

    pub(crate) fn clear_target_widths(&mut self) { self.state.clear_target_widths(); }

    /// Records the child-frame `element` that `actions::reach` scrolled and hit-tested at `point` (`local` in
    /// frame-local client CSS pixels), so the next pointer action targeting `point` verifies compositor routing and
    /// revalidates the element and ancestor iframe hit tests before pressing.
    pub(crate) fn expect_frame(&mut self, element: Element, name: String, point: Point, local: Point, timeout: std::time::Duration) {
        self.target_frame = Some(ExpectedFrame { element, name, point, local, timeout: Some(timeout) });
    }

    /// Records a non-forced element that `actions::reach` hit-tested at `point` without scrolling a child frame, so a
    /// human drag can revalidate it after approaching `point` before pressing.
    pub(crate) fn expect_hit_target(&mut self, element: Element, name: String, point: Point, local: Point) {
        self.target_frame = Some(ExpectedFrame { element, name, point, local, timeout: None });
    }

    /// Removes and returns the pending element expectation so an unrelated pointer move cannot consume or trigger it.
    pub(crate) fn take_expected_target(&mut self) -> Option<ExpectedFrame> {
        self.target_frame.take()
    }

    /// Restores a pending element expectation previously removed with [`Self::take_expected_target`].
    pub(crate) fn restore_expected_target(&mut self, target: Option<ExpectedFrame>) {
        self.target_frame = target;
    }

    /// Moves a pending element expectation for `element` to a newly hit-tested point on the same element, keeping its
    /// label and any child-frame compositor-sync timeout armed.
    pub(crate) fn retarget_expected_point(&mut self, element: &Element, from: Point, point: Point, local: Point) {
        self.state.retarget_target_width(from, point);
        if let Some(target) = self.target_frame.as_mut()
            && target.element.frame == element.frame
            && target.element.handle == element.handle
        {
            target.point = point;
            target.local = local;
        }
    }

    async fn revalidate_target(&self, target: &ExpectedFrame, expected_local: Point, landed: Point) -> Result<()> {
        tokio::task::yield_now().await;
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        // Moving or probing dispatches `mouseMoved`, so re-check that no enclosing iframe shifted and that neither a
        // local nor an ancestor overlay now covers (or replaced) the target.
        let (rechecked, chain) = self.page.offset_to_page(&target.element, expected_local).await?;
        let aligned = (rechecked.x - landed.x).abs() <= 2.0 && (rechecked.y - landed.y).abs() <= 2.0;
        if !aligned {
            return Err(crate::target::miss(format!(
                "Can't reach {}: its iframe moved while waiting for pointer routing at ({:.0}, {:.0}), so nothing was clicked. Retry, or pass force: true to send the input anyway.",
                target.name, landed.x, landed.y
            )));
        }
        if let Some(cover) = crate::actions::hit_test(self.page, &target.element, expected_local, &chain).await? {
            return Err(crate::actions::covered_error(&target.name, &cover, landed, false));
        }
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        Ok(())
    }

    /// Verifies compositor hit-test routing when the immediately preceding `reach` scrolled a child frame at
    /// `requested`, then revalidates the target element and its enclosing iframes after probing. Returns `true` when
    /// the driver moved the pointer to `landed` and confirmed arrival.
    async fn sync_target_frame(&mut self, requested: Point, landed: Point) -> Result<bool> {
        self.sync_target_frame_inner(requested, landed, false).await
    }

    async fn sync_target_frame_inner(&mut self, requested: Point, landed: Point, revalidate_unsynced: bool) -> Result<bool> {
        let Some(target) = self.target_frame.take() else {
            return Ok(false);
        };
        if (target.point.x - requested.x).hypot(target.point.y - requested.y) >= 0.5 {
            return Ok(false);
        }
        let expected_local = Point {
            x: target.local.x + (landed.x - requested.x),
            y: target.local.y + (landed.y - requested.y),
        };
        let Some(timeout) = target.timeout else {
            if revalidate_unsynced {
                self.revalidate_target(&target, expected_local, landed).await?;
            }
            return Ok(false);
        };
        self.release_abandoned().await?;
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let driver = self.driver.clone();
        let frame_id = FrameId::from(target.element.frame.as_str());
        let modifiers = self.modifiers;
        let synced = tokio::select! {
            biased;
            _ = self.page.dialog_pauses() => return Err(Interrupted.into()),
            result = driver.sync_hit_test(&frame_id, (landed.x, landed.y), (expected_local.x, expected_local.y), modifiers, timeout) => result,
        };
        match synced {
            Ok(moved) => {
                if moved {
                    self.state.pointer = Some(landed);
                }
                if moved || revalidate_unsynced {
                    self.revalidate_target(&target, expected_local, landed).await?;
                }
                Ok(moved)
            }
            Err(DriverError::Timeout(waited)) => Err(crate::target::miss(format!(
                "The browser did not finish routing pointer input to the iframe at ({:.0}, {:.0}) within {} ms (the tab may be hidden or busy scrolling), so nothing was clicked. Retry, bring the tab to the front, or pass force: true to send the input anyway.",
                landed.x,
                landed.y,
                waited.as_millis()
            ))),
            Err(error) => Err(crate::page::driver_error(error)),
        }
    }

    /// Walks a human-paced trajectory toward `target`, stopping short of its rounded pixel (including after viewport
    /// clamping) so the caller's final arrival `Move` is not suppressed as a duplicate. Returns `true` if any `Move`
    /// was dispatched.
    async fn approach(&mut self, target: Point) -> Result<bool> {
        let bounds = self.viewport().await;
        let from = self.state.start_point(target, bounds);
        let path = self.state.trajectory(from, target, bounds);
        let moved = !path.is_empty();
        self.walk_path(&path).await?;
        self.state.arrived();
        Ok(moved)
    }

    /// Waits each step's pre-delay before dispatching its `Move`, overlapping its bounded ack with the next step's delay.
    async fn walk_path(&self, path: &[(Point, f64)]) -> Result<()> {
        let Some(&(_, first_delay)) = path.first() else { return Ok(()) };
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        human::sleep_ms(first_delay).await;
        let modifiers = self.modifiers;
        for (i, &(p, _)) in path.iter().enumerate() {
            let event = PointerEvent::Move { x: p.x, y: p.y, modifiers };
            let next_delay = path.get(i + 1).map(|&(_, d)| d);
            self.pace(next_delay, move |d| async move { d.pointer(event).await }).await?;
        }
        Ok(())
    }

    pub async fn move_to(&mut self, to: Point, steps: usize) -> Result<Point> {
        self.release_abandoned().await?;
        let target = if self.human {
            self.state.take_pre_aimed(to).unwrap_or_else(|| self.state.aim(to))
        } else {
            to
        };
        let modifiers = self.modifiers;
        if self.human {
            self.approach(target).await?;
        } else if steps > 1 {
            let sync_armed = self.target_frame.as_ref().is_some_and(|t| t.timeout.is_some() && (t.point.x - to.x).hypot(t.point.y - to.y) < 0.5);
            let from = self.state.pointer.unwrap_or(target);
            for i in 1..steps {
                let t = i as f64 / steps as f64;
                let event = PointerEvent::Move {
                    x: from.x + (target.x - from.x) * t,
                    y: from.y + (target.y - from.y) * t,
                    modifiers,
                };
                Self::dispatch_on(self.page, self.driver.clone(), self.bounded || sync_armed, move |d| async move { d.pointer(event).await }).await?;
            }
        }
        // When `sync_target_frame` is armed for an OOPIF, let it issue the bounded final move instead of awaiting an
        // unbounded `Move` ack first (hidden tabs can stall it until a compositor frame runs).
        if !self.sync_target_frame(to, target).await? {
            let event = PointerEvent::Move { x: target.x, y: target.y, modifiers };
            self.dispatch(move |d| async move { d.pointer(event).await }).await?;
            self.state.pointer = Some(target);
        }
        Ok(target)
    }

    /// Moves to `at` and presses `button` for non-human clicks on drivers whose hidden-tab `Move` ack is
    /// flushed by a following `Down`. Both futures are polled in-place so cancellation stops them immediately.
    async fn move_and_down(&mut self, at: Point, button: &str, click_count: i64) -> Result<()> {
        self.release_abandoned().await?;
        if self.page.blocking_dialog().is_some() { return Err(Interrupted.into()); }
        let modifiers = self.modifiers;
        let driver = self.driver.clone();
        let mut move_fut = driver.pointer(PointerEvent::Move { x: at.x, y: at.y, modifiers });
        let move_pending = tokio::select! {
            biased;
            _ = self.page.dialog_pauses() => return Err(Interrupted.into()),
            result = &mut move_fut => { result.map_err(crate::page::driver_error)?; false }
            _ = tokio::time::sleep(MOVE_ACK_WAIT) => true,
        };
        self.state.pointer = Some(at);
        if !move_pending { return self.down(button, click_count).await; }
        if self.page.blocking_dialog().is_some() { return Err(Interrupted.into()); }
        let bit = Self::button_bit(button);
        let page = self.page.as_ref();
        let down_armed = std::sync::atomic::AtomicBool::new(false);
        let cancel_guard = CancelButtonGuard { page, state: &mut self.state, bit, armed: &down_armed };
        let mut raw_down_fut = driver.pointer(PointerEvent::Down {
            x: at.x, y: at.y, button: MouseButton::from_name(button).unwrap_or(MouseButton::Left),
            click_count: click_count.max(1) as u32, modifiers,
        });
        let mut down_fut = std::pin::pin!(std::future::poll_fn(|cx| {
            // Arm before polling Down so cancellation after dispatch—even before ack—forces a reconciling Up.
            down_armed.store(true, std::sync::atomic::Ordering::Relaxed);
            raw_down_fut.as_mut().poll(cx)
        }));
        let (mut move_done, mut down_done) = (false, false);
        let (mut move_err, mut down_err, mut post_down_deadline) = (None, None, None);

        while !move_done || !down_done {
            let wait_timeout = async {
                match post_down_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                _ = page.dialog_pauses() => {
                    down_armed.store(false, std::sync::atomic::Ordering::Relaxed);
                    // Only mark pressed if Move finished cleanly before the dialog; otherwise pointer arrival
                    // (e.g. mouseenter) opened the dialog before the press.
                    if move_done && move_err.is_none() {
                        cancel_guard.state.buttons |= bit;
                        self.pressed = true;
                    }
                    return Err(Interrupted.into());
                }
                result = &mut move_fut, if !move_done => {
                    move_done = true;
                    match result.map_err(crate::page::driver_error) {
                        Ok(()) => {
                            tokio::task::yield_now().await;
                            if page.blocking_dialog().is_some() {
                                down_armed.store(false, std::sync::atomic::Ordering::Relaxed);
                                return Err(Interrupted.into());
                            }
                        }
                        Err(error) => {
                            if !down_armed.load(std::sync::atomic::Ordering::Relaxed) {
                                // Move failed before Down was ever polled; nothing was pressed.
                                return Err(error);
                            }
                            move_err = Some(error);
                            if !down_done {
                                // Wait briefly for in-flight Down so reset() knows whether to release the button.
                                post_down_deadline = Some(tokio::time::Instant::now() + BOUNDED_REPLY);
                            }
                        }
                    }
                }
                result = &mut down_fut, if !down_done => {
                    down_done = true;
                    match result.map_err(crate::page::driver_error) {
                        Ok(()) => {
                            if !move_done { post_down_deadline = Some(tokio::time::Instant::now() + BOUNDED_REPLY); }
                        }
                        Err(error) => {
                            down_armed.store(false, std::sync::atomic::Ordering::Relaxed);
                            down_err = Some(error);
                            if move_err.is_none() { break; }
                        }
                    }
                }
                _ = wait_timeout => {
                    down_armed.store(false, std::sync::atomic::Ordering::Relaxed);
                    cancel_guard.state.buttons |= bit;
                    cancel_guard.state.abandoned_buttons |= bit;
                    self.pressed = true;
                    self.dispatches = self.dispatches.saturating_add(1);
                    return Err(move_err.unwrap_or_else(|| anyhow!("pointer move did not complete after press")));
                }
            }
        }
        down_armed.store(false, std::sync::atomic::Ordering::Relaxed);
        // A Down that went out may have reached the page even if it failed or its Move did: count it as a press, as
        // `down` does, so a caller never presses a second time.
        self.pressed |= down_done;
        if let Some(error) = move_err {
            if down_done && down_err.is_none() {
                cancel_guard.state.buttons |= bit;
                cancel_guard.state.abandoned_buttons |= bit;
                self.dispatches = self.dispatches.saturating_add(1);
            } else if down_err.as_ref().is_some_and(lost_contact) {
                self.dispatches = self.dispatches.saturating_add(1);
            }
            return Err(error);
        }
        if let Some(error) = down_err {
            drop(cancel_guard);
            return self.record_delivery(Err(error), SideEffect::Click).into_result();
        }
        cancel_guard.state.buttons |= bit;
        self.pressed = true;
        self.dispatches = self.dispatches.saturating_add(1);
        Ok(())
    }

    pub async fn down(&mut self, button: &str, click_count: i64) -> Result<()> {
        self.release_abandoned().await?;
        let at = self.state.pointer.unwrap_or(Point { x: 0.0, y: 0.0 });
        if self.human {
            self.state.before_press().await;
        }
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let bit = Self::button_bit(button);
        let event = PointerEvent::Down {
            x: at.x,
            y: at.y,
            button: MouseButton::from_name(button).unwrap_or(MouseButton::Left),
            click_count: click_count.max(1) as u32,
            modifiers: self.modifiers,
        };
        let page = self.page.as_ref();
        let driver = self.driver.clone();
        let bounded = self.bounded;
        let armed = std::sync::atomic::AtomicBool::new(true);
        let cancel_guard = CancelButtonGuard { page, state: &mut self.state, bit, armed: &armed };
        self.pressed = true;
        let outcome = Self::dispatch_on(page, driver, bounded, move |d| async move { d.pointer(event).await }).await;
        armed.store(false, std::sync::atomic::Ordering::Relaxed);
        if outcome.is_ok() {
            cancel_guard.state.buttons |= bit;
        }
        drop(cancel_guard);
        self.record_delivery(outcome.map(|_| ()), SideEffect::Click).into_result()
    }

    pub async fn up(&mut self, button: &str, click_count: i64) -> Result<()> {
        let at = self.state.pointer.unwrap_or(Point { x: 0.0, y: 0.0 });
        let bit = Self::button_bit(button);
        let page = self.page.as_ref();
        let driver = self.driver.clone();
        let bounded = self.bounded;
        let was_pressed = self.state.buttons & bit != 0 || self.state.abandoned_buttons & bit != 0;
        let armed = std::sync::atomic::AtomicBool::new(was_pressed);
        let cancel_guard = CancelButtonGuard { page, state: &mut self.state, bit, armed: &armed };
        if self.human {
            cancel_guard.state.before_release().await;
        }
        let event = PointerEvent::Up {
            x: at.x,
            y: at.y,
            button: MouseButton::from_name(button).unwrap_or(MouseButton::Left),
            click_count: click_count.max(1) as u32,
            modifiers: self.modifiers,
        };
        self.released = true;
        let outcome = match Self::dispatch_on(page, driver, bounded, move |d| async move { d.pointer(event).await }).await {
            // The release was delivered and the page closed its own tab in response (`window.close()` in a click
            // handler): the click happened. Chrome drops the command's answer with the tab; Firefox answers first.
            Err(error)
                if error.downcast_ref::<Interrupted>().is_none()
                    && page.wait_until(std::time::Duration::from_millis(500), std::time::Duration::from_millis(25), |page| !page.alive()).await =>
            {
                Ok(DispatchOutcome::Acked)
            }
            other => other,
        };
        match outcome {
            Ok(DispatchOutcome::Acked) => {
                armed.store(false, std::sync::atomic::Ordering::Relaxed);
                cancel_guard.state.buttons &= !bit;
                cancel_guard.state.abandoned_buttons &= !bit;
                self.dispatches = self.dispatches.saturating_add(1);
                Ok(())
            }
            Ok(DispatchOutcome::TimedOut) => {
                // The bounded reply expired before the driver acknowledged Up: keep any pressed bit
                // marked abandoned (via cancel_guard on drop) so the next input action reconciles it.
                if page.dialog().is_some() {
                    armed.store(false, std::sync::atomic::Ordering::Relaxed);
                    cancel_guard.state.buttons &= !bit;
                    cancel_guard.state.abandoned_buttons &= !bit;
                }
                self.dispatches = self.dispatches.saturating_add(1);
                Ok(())
            }
            Err(error) => {
                if error.downcast_ref::<Interrupted>().is_some() || page.dialog().is_some() {
                    armed.store(false, std::sync::atomic::Ordering::Relaxed);
                    cancel_guard.state.buttons &= !bit;
                    cancel_guard.state.abandoned_buttons &= !bit;
                }
                drop(cancel_guard);
                self.record_delivery(Err(error), SideEffect::Click).into_result()
            }
        }
    }

    fn is_new_tab_click(button: &str, m: Modifiers) -> bool {
        button == "middle" || m.contains(Modifiers::CONTROL) || m.contains(Modifiers::META) || m.contains(Modifiers::SHIFT)
    }

    pub async fn click(&mut self, at: Point, button: &str, count: i64) -> Result<()> {
        if !self.human && self.page.driver().flushes_move_on_down() {
            let new_tab = Self::is_new_tab_click(button, self.modifiers);
            if self.sync_target_frame(at, at).await? {
                self.down(button, 1).await?;
            } else {
                self.move_and_down(at, button, 1).await?;
            }
            self.bounded |= new_tab;
            self.up(button, 1).await?;
            for n in 2..=count.max(1) {
                self.down(button, n).await?;
                self.bounded |= new_tab;
                self.up(button, n).await?;
            }
            return Ok(());
        }
        self.move_to(at, 1).await?;
        self.click_after_move(button, count).await
    }

    /// Presses `button` at `at`, keeps it down for `ms` milliseconds, then releases it: a long press (click's `hold`).
    pub async fn hold(&mut self, at: Point, button: &str, ms: u64) -> Result<()> {
        if !self.human && self.page.driver().flushes_move_on_down() {
            if self.sync_target_frame(at, at).await? {
                self.down(button, 1).await?;
            } else {
                self.move_and_down(at, button, 1).await?;
            }
        } else {
            self.move_to(at, 1).await?;
            self.down(button, 1).await?;
        }
        self.bounded |= Self::is_new_tab_click(button, self.modifiers);
        let bit = Self::button_bit(button);
        let page = self.page.as_ref();
        // While the button is held, a stopped call (the future dropped mid-sleep) leaves it marked abandoned, so the
        // next input action releases it; a dialog the press opened ends the hold, as it would end a drag.
        let armed = std::sync::atomic::AtomicBool::new(true);
        let cancel_guard = CancelButtonGuard { page, state: &mut self.state, bit, armed: &armed };
        let paused = tokio::select! {
            biased;
            _ = page.dialog_pauses() => true,
            _ = human::sleep_ms(ms as f64) => false,
        };
        armed.store(false, std::sync::atomic::Ordering::Relaxed);
        if paused {
            cancel_guard.state.buttons &= !bit;
            cancel_guard.state.abandoned_buttons &= !bit;
            return Err(Interrupted.into());
        }
        drop(cancel_guard);
        self.up(button, 1).await
    }

    /// Presses and releases at the pointer's current position, after a caller has moved it there.
    pub async fn click_after_move(&mut self, button: &str, count: i64) -> Result<()> {
        let new_tab = Self::is_new_tab_click(button, self.modifiers);
        // A driver that makes every click of a double or triple click from one press and release gets just that.
        let (first, count) = if count > 1 && self.page.driver().clicks_at_once() { (count, count) } else { (1, count.max(1)) };
        for n in first..=count {
            self.down(button, n).await?;
            self.bounded |= new_tab;
            self.up(button, n).await?;
            if n < count && self.human {
                human::sleep_ms(human::random(70.0, 140.0)).await;
            }
        }
        Ok(())
    }

    pub async fn wheel(&mut self, at: Point, dx: f64, dy: f64) -> Result<()> {
        self.wheel_timed(at, dx, dy).await.map(|_| ())
    }

    /// Sends a wheel gesture, waits for every notch's ack, and reports whether any ack was slow (throttled tab).
    pub(crate) async fn wheel_timed(&mut self, at: Point, dx: f64, dy: f64) -> Result<bool> {
        let landed = self.move_to(at, 1).await?;
        self.wheel_timed_at(landed, dx, dy).await
    }

    /// Sends a wheel gesture at an already-landed coordinate without re-aiming or moving the pointer again,
    /// preserving pacing and slow-ack detection.
    pub(crate) async fn wheel_timed_at(&mut self, at: Point, dx: f64, dy: f64) -> Result<bool> {
        self.release_abandoned().await?;
        let modifiers = self.modifiers;
        if self.human {
            let wait = if self.bounded { BOUNDED_REPLY } else { crate::scrolling::WHEEL_DRAIN_WAIT };
            crate::scrolling::send_glide(self.page, &self.driver, at, (dx, dy), modifiers, wait).await
        } else {
            let started = tokio::time::Instant::now();
            let event = PointerEvent::Wheel { x: at.x, y: at.y, delta_x: dx, delta_y: dy, modifiers };
            self.dispatch(move |d| async move { d.pointer(event).await }).await?;
            Ok(started.elapsed() >= crate::scrolling::WHEEL_SLOW_ACK)
        }
    }

    pub async fn wheel_direct(&mut self, at: Point, dx: f64, dy: f64) -> Result<()> {
        if self.human {
            return self.wheel(at, dx, dy).await;
        }
        self.release_abandoned().await?;
        let modifiers = self.modifiers;
        let mv = PointerEvent::Move { x: at.x, y: at.y, modifiers };
        self.dispatch(move |d| async move { d.pointer(mv).await }).await?;
        self.state.pointer = Some(at);
        let wh = PointerEvent::Wheel { x: at.x, y: at.y, delta_x: dx, delta_y: dy, modifiers };
        self.dispatch(move |d| async move { d.pointer(wh).await }).await
    }

    /// Awaits and consumes the pending human inter-key delay so callers can revalidate focus and document state
    /// right before dispatching the next key without sleeping a second time.
    pub(crate) async fn wait_key_gap(&mut self) {
        if self.human {
            self.state.wait_key_gap().await;
        }
    }

    pub async fn key_down(&mut self, key: &KeyDef) -> Result<()> {
        self.release_abandoned().await?;
        self.send_key_down(key).await
    }

    async fn send_key_down(&mut self, key: &KeyDef) -> Result<()> {
        if self.human {
            self.state.before_key().await;
        }
        self.dispatch_key_down(key).await
    }

    async fn dispatch_key_down(&mut self, key: &KeyDef) -> Result<()> {
        self.modifiers.insert(modifier_flag(&key.key));
        let event = KeyEvent {
            down: true,
            key: key.key.clone(),
            code: key.code.clone(),
            text: key.text.clone(),
            modifiers: self.modifiers,
            mac: self.mac,
        };
        self.dispatch(move |d| async move { d.key(event).await }).await
    }

    async fn dispatch_key_up(&mut self, key: &KeyDef, bounded: bool) -> Result<DispatchOutcome> {
        let mut next_modifiers = self.modifiers;
        next_modifiers.remove(modifier_flag(&key.key));
        let event = KeyEvent {
            down: false,
            key: key.key.clone(),
            code: key.code.clone(),
            text: String::new(),
            modifiers: next_modifiers,
            mac: self.mac,
        };
        let outcome = Self::dispatch_on(self.page, self.driver.clone(), bounded, move |d| async move { d.key(event).await }).await?;
        if matches!(outcome, DispatchOutcome::Acked) {
            self.modifiers = next_modifiers;
        }
        Ok(outcome)
    }

    pub async fn key_up(&mut self, key: &KeyDef) -> Result<()> {
        self.dispatch_key_up(key, self.bounded).await.map(|_| ())
    }

    async fn release_modifier(&mut self, key: &KeyDef) -> Result<()> {
        // Bound modifier-release cleanup independently of mouse-click `bounded` mode so a stalled
        // release after delivery yields a typed timeout instead of hitting the whole-tool timeout.
        match self.dispatch_key_up(key, true).await? {
            DispatchOutcome::Acked => Ok(()),
            DispatchOutcome::TimedOut => Err(anyhow::Error::new(DriverError::Timeout(BOUNDED_REPLY))
                .context(format!("timed out releasing {} modifier", key.code))),
        }
    }

    pub async fn press(&mut self, combo: &str) -> Result<()> {
        self.release_abandoned().await?;
        let mut chars = combo.chars();
        if let (Some(c), None) = (chars.next(), chars.next())
            && char_definition_in(c, self.layouts).is_none()
            && key_definition_in(combo, self.layouts).is_none()
        {
            if self.human {
                self.state.before_key().await;
            }
            return self.insert_text(combo).await;
        }
        let chord = KeyChord::parse_with_held(combo, self.mac, self.layouts, self.modifiers)?;
        let mut guard = HeldModifiersGuard { input: self, held: Vec::with_capacity(chord.held().len() + 1) };
        for &modifier in chord.held() {
            let def = if modifier == Modifier::Shift && chord.auto_shift() {
                shift_definition(guard.input.human)
            } else {
                modifier.key_def()
            };
            let acquired = guard.acquire(def).await;
            if let Err(err) = guard.input.record_delivery(acquired, SideEffect::Press).into_result() {
                let _ = guard.release_all().await;
                return Err(err);
            }
        }
        let def = chord.key().def();
        let primary_is_mod = modifier_flag(&def.key) != Modifiers::NONE;
        let down = if primary_is_mod {
            guard.acquire(def.clone()).await
        } else {
            guard.input.send_key_down(def).await
        };
        let outcome = match guard.input.record_delivery(down, SideEffect::Press) {
            Delivery::Acked(()) => {
                if guard.input.human {
                    guard.input.state.before_key_up().await;
                }
                if primary_is_mod { Ok(()) } else { guard.input.key_up(def).await }
            }
            failed => failed.into_result(),
        };
        // Modifiers come up even when the key itself failed; any failed release stays tracked and surfaces as an error.
        let cleanup = guard.release_all().await;
        drop(guard);
        outcome.and(cleanup)
    }

    pub async fn type_text(&mut self, text: &str, delay_ms: f64) -> Result<()> {
        self.release_abandoned().await?;
        let mut guard = HeldModifiersGuard { input: self, held: Vec::with_capacity(1) };
        let outcome = Self::type_run(&mut guard, text, delay_ms).await;
        // Shift always comes up, even when typing stopped part-way (a dialog, a failed command).
        let cleanup = guard.release_all().await;
        drop(guard);
        outcome.and(cleanup)
    }

    /// Types a run of characters, holding Shift down across neighbouring shifted keys as a person does.
    async fn type_run(guard: &mut HeldModifiersGuard<'_, 'a>, text: &str, delay_ms: f64) -> Result<()> {
        for c in text.chars() {
            match char_definition_in(c, guard.input.layouts) {
                Some((def, needs_shift)) => {
                    let needs_shift = needs_shift || (guard.input.shift_enter && def.key == "Enter");
                    if needs_shift && guard.held.is_empty() && !guard.input.modifiers.contains(Modifiers::SHIFT) {
                        let held = shift_definition(guard.input.human);
                        guard.acquire(held).await?;
                    } else if !needs_shift && !guard.held.is_empty() {
                        guard.release_all().await?;
                    }
                    let down = guard.input.send_key_down(&def).await;
                    guard.input.record_delivery(down, SideEffect::Type).into_result()?;
                    if guard.input.human {
                        guard.input.state.before_key_up().await;
                    }
                    guard.input.key_up(&def).await?;
                }
                None => {
                    // Inserted text is not a key: Shift must be up first.
                    if !guard.held.is_empty() {
                        guard.release_all().await?;
                    }
                    if guard.input.human {
                        guard.input.state.before_key().await;
                    }
                    guard.input.insert_text(&c.to_string()).await?;
                }
            }
            if delay_ms > 0.0 {
                human::sleep_ms(delay_ms).await;
            }
        }
        Ok(())
    }

    /// type's text: key by key, or with `insert` (execute's keyboard.insertText, not in type's schema) in one input
    /// event and no key events, as Playwright does, so a page that moves the focus on input can't split it across fields.
    pub async fn enter_text(&mut self, text: &str, delay_ms: f64, insert: bool) -> Result<()> {
        match insert {
            false => self.type_text(text, delay_ms).await,
            true if text.is_empty() => Ok(()),
            true => self.insert_text(text).await,
        }
    }

    pub async fn insert_text(&mut self, text: &str) -> Result<()> {
        self.release_abandoned().await?;
        let text = text.to_string();
        let res = self.dispatch(move |d| async move { d.insert_text(&text).await }).await;
        self.record_delivery(res, SideEffect::Type).into_result()
    }

    /// Performs a drag from `from` to `to`, delegating HTML5 drag interception to the driver.
    pub async fn drag(&mut self, from: Point, to: Point, steps: usize) -> Result<DragOutcome> {
        struct ClearWidths<'b, 'a>(&'b mut Input<'a>);
        impl Drop for ClearWidths<'_, '_> {
            fn drop(&mut self) { self.0.state.clear_target_widths(); }
        }
        let this = ClearWidths(self);
        this.0.release_abandoned().await?;
        let settled = if this.0.human {
            // Approach short of `from` without calling `move_to`'s final `Move` or re-aiming, so `sync_target_frame`
            // (for an OOPIF) or `driver.drag` issues the single arrival move to the already-located `from`.
            this.0.approach(from).await?;
            // Settle before revalidating so a hover menu opening during the pause cannot receive the press.
            this.0.state.before_press().await;
            if this.0.page.blocking_dialog().is_some() {
                return Err(Interrupted.into());
            }
            true
        } else {
            false
        };
        let synced = this.0.sync_target_frame_inner(from, from, settled).await?;
        let path: Vec<PointerStep> = if this.0.human {
            let bounds = this.0.viewport().await;
            this.0.state
                .trajectory(from, to, bounds)
                .into_iter()
                .map(|(p, delay_ms)| PointerStep { x: p.x, y: p.y, delay_ms })
                .collect()
        } else if steps > 1 {
            (1..steps)
                .map(|i| {
                    let t = i as f64 / steps as f64;
                    PointerStep {
                        x: from.x + (to.x - from.x) * t,
                        y: from.y + (to.y - from.y) * t,
                        delay_ms: 0.0,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        drop(this);
        if self.page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let bit = Self::button_bit("left");
        let page = self.page.as_ref();
        let driver = self.driver.clone();
        let modifiers = self.modifiers;
        let armed = std::sync::atomic::AtomicBool::new(false);
        let cancel_guard = CancelButtonGuard { page, state: &mut self.state, bit, armed: &armed };
        cancel_guard.state.drag_start = Some(from);
        let mut raw_drag_fut = if synced {
            driver.drag_from_current((from.x, from.y), (to.x, to.y), &path, modifiers)
        } else {
            driver.drag((from.x, from.y), (to.x, to.y), &path, modifiers)
        };
        let drag_fut = std::pin::pin!(std::future::poll_fn(|cx| {
            // Arm before polling drag so cancellation mid-flight forces a reconciling Up.
            armed.store(true, std::sync::atomic::Ordering::Relaxed);
            raw_drag_fut.as_mut().poll(cx)
        }));
        let outcome = tokio::select! {
            biased;
            delivery = drag_fut => Ok(delivery),
            _ = page.dialog_pauses() => Err(anyhow::Error::new(Interrupted)),
        };
        let (result, dispatched) = match outcome {
            Ok(DragDelivery::Acked(drag_outcome)) => {
                armed.store(false, std::sync::atomic::Ordering::Relaxed);
                cancel_guard.state.drag_start = None;
                cancel_guard.state.pointer = Some(to);
                (Ok(drag_outcome), true)
            }
            Ok(DragDelivery::NotSent(err)) => {
                armed.store(false, std::sync::atomic::Ordering::Relaxed);
                cancel_guard.state.drag_start = None;
                (Err(crate::page::driver_error(err)), false)
            }
            Ok(DragDelivery::Uncertain { err, button_may_be_held }) => {
                if button_may_be_held {
                    // The button is released later, by reset() or the next input action, outside the viewport so it
                    // neither drops on the target nor clicks where the drag started.
                    cancel_guard.state.pointer = Some(to);
                    cancel_guard.state.drag_start = Some(from);
                } else {
                    armed.store(false, std::sync::atomic::Ordering::Relaxed);
                    cancel_guard.state.drag_start = None;
                }
                (Err(crate::page::driver_error(err)), true)
            }
            Err(error) => {
                armed.store(false, std::sync::atomic::Ordering::Relaxed);
                cancel_guard.state.drag_start = None;
                (Err(error), false)
            }
        };
        drop(cancel_guard);
        if dispatched {
            self.dispatches = self.dispatches.saturating_add(1);
        }
        result
    }

    pub async fn reset(&mut self) {
        self.target_frame = None;
        self.state.clear_target_widths();
        for name in ["Shift", "Control", "Alt", "Meta"] {
            let flag = modifier_flag(name);
            if self.modifiers.contains(flag) && !self.state.abandoned_modifiers.iter().any(|m| modifier_flag(&m.key) == flag) {
                let def = key_definition(name).unwrap();
                let _ = self.key_up(&def).await;
            }
        }
        let held = self.state.buttons;
        self.state.abandoned_buttons |= held;
        let _ = self.release_abandoned().await;
    }

    pub fn set_pointer(&mut self, point: Point) {
        self.state.pointer = Some(point);
    }
}

#[cfg(test)]
pub(crate) fn is_interrupted(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.downcast_ref::<DriverError>().is_some_and(DriverError::is_interrupted))
}

pub(crate) fn lost_contact(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.downcast_ref::<DriverError>().is_some_and(DriverError::is_uncertain_delivery))
}

/// Whether a dispatched DOM-mutating helper call may already have fired `input`/`change` before failing.
pub(crate) fn may_have_run(error: &anyhow::Error) -> bool {
    lost_contact(error) || crate::target::is_input_interrupt(error)
}

/// Resolves a [`Delivery`] into a tool result. Once a side effect is uncertain, never pass on a popup,
/// interruption, stale-context, timeout, or disconnect message that could invite a blind retry.
pub(crate) fn after_dispatch<T>(delivery: Delivery<T, anyhow::Error>) -> Result<T> {
    match delivery {
        Delivery::Acked(value) => Ok(value),
        Delivery::NotSent(err) => Err(err),
        Delivery::Uncertain { err, effect } => {
            let protected_ui = crate::navigation::is_protected_ui_error(&err);
            if protected_ui || may_have_run(&err) {
                Err(anyhow!("{}", effect.uncertain_message(protected_ui)))
            } else {
                Err(err)
            }
        }
    }
}

/// The Shift key a run of shifted characters holds: people use either hand; without human input, the left one.
fn shift_definition(human: bool) -> KeyDef {
    let mut def = Modifier::Shift.key_def();
    if human && human::unit() < 0.5 {
        def.code = "ShiftRight".into();
    }
    def
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::broadcast;

    #[derive(Clone, Copy)]
    enum MoveBehavior { Immediate, FlushOnDown, DelayOk(std::time::Duration), DelayError(std::time::Duration) }

    enum KeyBehavior {
        Ok,
        Err(&'static str),
        /// Notifies once the key dispatch starts, then stays pending until cancelled.
        Pending(Arc<tokio::sync::Notify>),
    }

    /// A tab that records keys, text, and pointer ordering for input tests.
    struct RecordingTab {
        events: broadcast::Sender<browse_core::PageEvent>,
        keys: Mutex<Vec<KeyEvent>>,
        key_times: Mutex<Vec<std::time::Instant>>,
        key_behaviors: Mutex<std::collections::VecDeque<KeyBehavior>>,
        inserts: Mutex<Vec<String>>,
        order: Mutex<Vec<&'static str>>,
        moves: Mutex<Vec<(f64, f64)>>,
        move_times: Mutex<Vec<tokio::time::Instant>>,
        moves_before_sync: Mutex<Vec<usize>>,
        flush: tokio::sync::Notify,
        flushes_on_down: bool,
        move_behavior: MoveBehavior,
        drag_result: Mutex<Option<DragDelivery>>,
        drag_arrived: Mutex<Vec<bool>>,
        sync_result: Mutex<Option<browse_core::DriverResult<bool>>>,
        sync_calls: Mutex<Vec<((f64, f64), Modifiers)>>,
        frame_offset: Mutex<(f64, f64)>,
        hit_results: Mutex<std::collections::VecDeque<&'static str>>,
        hit_calls: Mutex<Vec<String>>,
        wheel_delay: Mutex<std::time::Duration>,
        wheel_sent: std::sync::atomic::AtomicUsize,
        wheel_acked: std::sync::atomic::AtomicUsize,
        wheels: Mutex<Vec<(f64, f64, f64, f64)>>,
        scroll_point: Mutex<Option<serde_json::Value>>,
        scroll_point_calls: Mutex<Vec<serde_json::Value>>,
        scroll_into_view_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl browse_core::CaptureDriver for RecordingTab {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
            Err(DriverError::Unsupported("console"))
        }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
            Err(DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl TabDriver for RecordingTab {
        fn events(&self) -> broadcast::Receiver<browse_core::PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            Ok(vec![
                browse_core::Frame {
                    id: browse_core::FrameId::from("top"),
                    parent: None,
                    url: "about:blank".into(),
                    name: String::new(),
                    document: browse_core::DocumentId(1),
                },
                browse_core::Frame {
                    id: browse_core::FrameId::from("sub"),
                    parent: Some(browse_core::FrameId::from("top")),
                    url: "about:blank".into(),
                    name: String::new(),
                    document: browse_core::DocumentId(2),
                },
            ])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
            Err(DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> {
            Err(DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &browse_core::Realm, _: &str, opts: browse_core::CallOptions) -> browse_core::Eval {
            if opts.returns == browse_core::Returns::Ref {
                let doc = if realm.frame.as_str() == "sub" { browse_core::DocumentId(2) } else { browse_core::DocumentId(1) };
                return Ok(Ok(browse_core::Evaluated::Object(browse_core::RemoteRef::new(
                    realm.frame.clone(),
                    browse_core::World::Isolated,
                    doc,
                    "helpers",
                ))));
            }
            Err(DriverError::Unsupported("evaluate"))
        }
        async fn call(&self, receiver: &browse_core::Receiver, decl: &str, args: &[browse_core::Arg], _: browse_core::CallOptions) -> browse_core::Eval {
            let token = match args.get(1) {
                Some(browse_core::Arg::Ref(r)) => r.token(),
                _ => "",
            };
            if decl.contains("return this.query(...args)") {
                let spec = match args.first() {
                    Some(browse_core::Arg::Json(serde_json::Value::String(s))) => s.as_str(),
                    _ => "",
                };
                let id = if spec.contains("#src") { Some("src") } else if spec.contains("#dst") { Some("dst") } else { None };
                if let Some(id) = id {
                    return Ok(Ok(browse_core::Evaluated::Node(browse_core::RemoteRef::new(
                        FrameId::from("top"),
                        browse_core::World::Isolated,
                        browse_core::DocumentId(1),
                        id,
                    ))));
                }
            }
            if decl.contains("return this.checkStates(...args)") {
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::json!("ok"))));
            }
            if decl.contains("return this.pageScrollPoint(...args)") {
                if let Some(browse_core::Arg::Json(serde_json::Value::String(spec))) = args.first() {
                    let parsed: serde_json::Value = serde_json::from_str(spec).unwrap_or(serde_json::Value::Null);
                    self.scroll_point_calls.lock().unwrap().push(parsed);
                }
                if let Some(res) = self.scroll_point.lock().unwrap().clone() {
                    return Ok(Ok(browse_core::Evaluated::Json(res)));
                }
            }
            if decl.contains("return this.viewport(...args)") {
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::json!({ "width": 800.0, "height": 600.0 }))));
            }
            if decl.contains("return this.scrollIntoView(...args)") {
                self.scroll_into_view_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::Value::Bool(false))));
            }
            if decl.contains("return this.scrollChain(...args)") && matches!(token, "nested" | "nested-far" | "nested-covered") {
                let (start_y, max_scroll) = if token == "nested-far" { (2000.0, 2000.0) } else { (450.0, 400.0) };
                let scrolled_y: f64 = self
                    .wheels
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(x, y, _, _)| (50.0..=350.0).contains(x) && (100.0..=300.0).contains(y))
                    .map(|(_, _, _, dy)| *dy)
                    .sum::<f64>()
                    .clamp(0.0, max_scroll);
                let elem_y = start_y - scrolled_y;
                let visible = elem_y >= 100.0 && elem_y + 30.0 <= 300.0;
                let point = if token == "nested-covered" {
                    serde_json::Value::Null
                } else {
                    serde_json::json!({ "x": 200.0, "y": 200.0 })
                };
                let scroller = if visible {
                    serde_json::Value::Null
                } else {
                    serde_json::json!({
                        "dx": 0.0,
                        "dy": (elem_y + 15.0) - 200.0,
                        "rect": { "x": 50.0, "y": 100.0, "width": 300.0, "height": 200.0 },
                        "box": { "x": 50.0, "y": 100.0, "width": 300.0, "height": 200.0 },
                        "point": point,
                        "hidden": false,
                    })
                };
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::json!({
                    "x": [0.0, 0.0],
                    "y": [scrolled_y, 0.0],
                    "visible": visible,
                    "scroller": scroller,
                }))));
            }
            if decl.contains("return this.rect(...args)") {
                let rect = match token {
                    "src" => serde_json::json!({ "x": 80.0, "y": 80.0, "width": 40.0, "height": 40.0 }),
                    "dst" if self.wheel_sent.load(std::sync::atomic::Ordering::SeqCst) == 0 => {
                        serde_json::json!({ "x": 200.0, "y": 1200.0, "width": 40.0, "height": 40.0 })
                    }
                    "dst" => serde_json::json!({ "x": 200.0, "y": 300.0, "width": 40.0, "height": 40.0 }),
                    "nested" | "nested-far" | "nested-covered" => {
                        let (start_y, max_scroll) = if token == "nested-far" { (2000.0, 2000.0) } else { (450.0, 400.0) };
                        let scrolled_y: f64 = self
                            .wheels
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|(x, y, _, _)| (50.0..=350.0).contains(x) && (100.0..=300.0).contains(y))
                            .map(|(_, _, _, dy)| *dy)
                            .sum::<f64>()
                            .clamp(0.0, max_scroll);
                        serde_json::json!({ "x": 60.0, "y": start_y - scrolled_y, "width": 120.0, "height": 30.0 })
                    }
                    _ => return Err(DriverError::Unsupported("call")),
                };
                return Ok(Ok(browse_core::Evaluated::Json(rect)));
            }
            if decl.contains("return this.clickPoint(...args)") {
                let pt = match token {
                    "src" => serde_json::json!({ "x": 100.0, "y": 100.0, "width": 40.0, "height": 40.0, "inViewport": true }),
                    "dst" => serde_json::json!({ "x": 220.0, "y": 320.0, "width": 40.0, "height": 40.0, "inViewport": true }),
                    _ => return Err(DriverError::Unsupported("call")),
                };
                return Ok(Ok(browse_core::Evaluated::Json(pt)));
            }
            if decl.contains("return this.frameOffset(...args)") {
                let (x, y) = *self.frame_offset.lock().unwrap();
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::json!({ "x": x, "y": y, "scaleX": 1.0, "scaleY": 1.0 }))));
            }
            if decl.contains("return this.hitTest(...args)") {
                let frame = match receiver {
                    browse_core::Receiver::Ref(r) => r.frame.as_str().to_string(),
                    browse_core::Receiver::Global(r) => r.frame.as_str().to_string(),
                };
                self.hit_calls.lock().unwrap().push(frame);
                let res = self.hit_results.lock().unwrap().pop_front().unwrap_or("done");
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::json!(res))));
            }
            if crate::scripts::parse_install_injected_frame_seq(decl).is_some() {
                return Ok(Ok(browse_core::Evaluated::Json(serde_json::Value::Bool(true))));
            }
            Err(DriverError::Unsupported("call"))
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, frame: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> {
            if frame.as_str() == "sub" {
                return Ok(browse_core::RemoteRef::new(
                    FrameId::from("top"),
                    browse_core::World::Isolated,
                    browse_core::DocumentId(1),
                    "iframe-sub",
                ));
            }
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &browse_core::RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
            Err(DriverError::Unsupported("set_files"))
        }
        fn flushes_move_on_down(&self) -> bool { self.flushes_on_down }
        async fn sync_hit_test(&self, _: &FrameId, _: (f64, f64), local: (f64, f64), modifiers: Modifiers, _: std::time::Duration) -> browse_core::DriverResult<bool> {
            let count = self.moves.lock().unwrap().len();
            self.moves_before_sync.lock().unwrap().push(count);
            self.sync_calls.lock().unwrap().push((local, modifiers));
            self.sync_result.lock().unwrap().take().unwrap_or(Ok(false))
        }
        async fn pointer(&self, event: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
            match event {
                browse_core::PointerEvent::Move { x, y, .. } => {
                    self.moves.lock().unwrap().push((x, y));
                    self.move_times.lock().unwrap().push(tokio::time::Instant::now());
                    self.order.lock().unwrap().push("move-sent");
                    match self.move_behavior {
                        MoveBehavior::Immediate => {}
                        MoveBehavior::FlushOnDown => self.flush.notified().await,
                        MoveBehavior::DelayOk(d) => tokio::time::sleep(d).await,
                        MoveBehavior::DelayError(d) => { tokio::time::sleep(d).await; return Err(DriverError::Protocol("hover boom".into())); }
                    }
                    self.order.lock().unwrap().push("move-ack");
                }
                browse_core::PointerEvent::Down { .. } => { self.order.lock().unwrap().push("down"); self.flush.notify_waiters(); }
                browse_core::PointerEvent::Up { .. } => self.order.lock().unwrap().push("up"),
                browse_core::PointerEvent::Wheel { x, y, delta_x, delta_y, .. } => {
                    self.wheels.lock().unwrap().push((x, y, delta_x, delta_y));
                    self.wheel_sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let delay = *self.wheel_delay.lock().unwrap();
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    self.wheel_acked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            Ok(())
        }
        async fn key(&self, event: KeyEvent) -> browse_core::DriverResult<()> {
            self.keys.lock().unwrap().push(event);
            self.key_times.lock().unwrap().push(std::time::Instant::now());
            let behavior = self.key_behaviors.lock().unwrap().pop_front().unwrap_or(KeyBehavior::Ok);
            match behavior {
                KeyBehavior::Ok => Ok(()),
                KeyBehavior::Err(msg) => Err(DriverError::Protocol(msg.into())),
                KeyBehavior::Pending(entered) => {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            }
        }
        async fn insert_text(&self, text: &str) -> browse_core::DriverResult<()> {
            self.inserts.lock().unwrap().push(text.to_string());
            Ok(())
        }
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[browse_core::PointerStep], _: Modifiers) -> DragDelivery {
            self.drag_arrived.lock().unwrap().push(false);
            self.drag_result.lock().unwrap().take().unwrap_or(DragDelivery::Acked(browse_core::DragOutcome::NotDraggable))
        }
        async fn drag_from_current(&self, _: (f64, f64), _: (f64, f64), _: &[browse_core::PointerStep], _: Modifiers) -> DragDelivery {
            self.drag_arrived.lock().unwrap().push(true);
            self.drag_result.lock().unwrap().take().unwrap_or(DragDelivery::Acked(browse_core::DragOutcome::NotDraggable))
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
            Err(DriverError::NoDialog)
        }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver {
            self
        }
    }

    async fn recording_page_with(flushes_on_down: bool, move_behavior: MoveBehavior) -> (Arc<TabPage>, Arc<RecordingTab>) {
        let tab = Arc::new(RecordingTab {
            events: broadcast::channel(16).0, keys: Mutex::new(Vec::new()), key_times: Mutex::new(Vec::new()),
            key_behaviors: Mutex::new(std::collections::VecDeque::new()),
            inserts: Mutex::new(Vec::new()), order: Mutex::new(Vec::new()),
            moves: Mutex::new(Vec::new()), move_times: Mutex::new(Vec::new()), moves_before_sync: Mutex::new(Vec::new()),
            flush: tokio::sync::Notify::new(),
            flushes_on_down, move_behavior, drag_result: Mutex::new(None), drag_arrived: Mutex::new(Vec::new()),
            sync_result: Mutex::new(None), sync_calls: Mutex::new(Vec::new()),
            frame_offset: Mutex::new((50.0, 100.0)),
            hit_results: Mutex::new(std::collections::VecDeque::new()),
            hit_calls: Mutex::new(Vec::new()),
            wheel_delay: Mutex::new(std::time::Duration::ZERO),
            wheel_sent: std::sync::atomic::AtomicUsize::new(0),
            wheel_acked: std::sync::atomic::AtomicUsize::new(0),
            wheels: Mutex::new(Vec::new()),
            scroll_point: Mutex::new(None),
            scroll_point_calls: Mutex::new(Vec::new()),
            scroll_into_view_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        (TabPage::attach(1, tab.clone()).await.unwrap(), tab)
    }
    async fn recording_page() -> (Arc<TabPage>, Arc<RecordingTab>) { recording_page_with(false, MoveBehavior::Immediate).await }

    #[tokio::test(start_paused = true)]
    async fn human_wheel_waits_for_every_frame_ack_and_reports_slow() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;

        *tab.wheel_delay.lock().unwrap() = std::time::Duration::from_millis(150);
        let slow = input.wheel_timed(Point { x: 100.0, y: 100.0 }, 0.0, 500.0).await.unwrap();
        let sent = tab.wheel_sent.load(std::sync::atomic::Ordering::SeqCst);
        let acked = tab.wheel_acked.load(std::sync::atomic::Ordering::SeqCst);
        assert!(sent >= 4, "expected multi-frame glide, got {sent}");
        assert_eq!(acked, sent, "wheel returned with unacked frames");
        assert!(slow, "150 ms wheel acks should be reported as slow");

        tab.wheel_sent.store(0, std::sync::atomic::Ordering::SeqCst);
        tab.wheel_acked.store(0, std::sync::atomic::Ordering::SeqCst);
        *tab.wheel_delay.lock().unwrap() = std::time::Duration::ZERO;
        let fast = input.wheel_timed(Point { x: 100.0, y: 100.0 }, 0.0, 500.0).await.unwrap();
        let sent = tab.wheel_sent.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(tab.wheel_acked.load(std::sync::atomic::Ordering::SeqCst), sent);
        assert!(!fast, "immediate wheel acks should not be reported as slow");
    }

    #[tokio::test(start_paused = true)]
    async fn wheel_direct_preserves_human_glide_and_non_human_determinism() {
        let (page, tab) = recording_page().await;
        let mut human_input = Input::new(&page, true).await;
        human_input.wheel_direct(Point { x: 100.0, y: 100.0 }, 0.0, 500.0).await.unwrap();
        let wheels = tab.wheels.lock().unwrap().clone();
        assert_eq!(wheels.len(), 5, "expected five 100 px notches on human wheel_direct, got {wheels:?}");
        assert_eq!(tab.wheel_acked.load(std::sync::atomic::Ordering::SeqCst), wheels.len());
        assert!(wheels.iter().all(|&(_, _, dx, dy)| dx == 0.0 && dy == 100.0), "{wheels:?}");
        assert_eq!(wheels.iter().map(|&(_, _, _, dy)| dy).sum::<f64>(), 500.0);
        drop(human_input);

        let (page, tab) = recording_page().await;
        let mut plain_input = Input::new(&page, false).await;
        plain_input.wheel_direct(Point { x: 100.0, y: 100.0 }, 0.0, 500.0).await.unwrap();
        assert_eq!(*tab.moves.lock().unwrap(), vec![(100.0, 100.0)]);
        assert_eq!(*tab.wheels.lock().unwrap(), vec![(100.0, 100.0, 0.0, 500.0)]);
        let slow = plain_input.wheel_timed(Point { x: 120.0, y: 140.0 }, 15.5, -250.0).await.unwrap();
        assert!(!slow);
        assert_eq!(*tab.wheels.lock().unwrap(), vec![(100.0, 100.0, 0.0, 500.0), (120.0, 140.0, 15.5, -250.0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn wheel_retry_reuses_landed_coordinate_without_reaiming() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;
        let target = Point { x: 250.0, y: 180.0 };
        input.mark_aimed(target);
        let first_slow = input.wheel_timed(target, 0.0, 300.0).await.unwrap();
        assert!(!first_slow);
        let landed = input.pointer().unwrap();
        assert_eq!(landed, target);
        let moves_after_first = tab.moves.lock().unwrap().len();
        assert_eq!(tab.wheels.lock().unwrap().len(), 3);

        *tab.wheel_delay.lock().unwrap() = std::time::Duration::from_millis(150);
        let retry_slow = input.wheel_timed_at(landed, 0.0, 300.0).await.unwrap();
        assert!(retry_slow, "retry should preserve slow-ack detection");
        assert_eq!(tab.moves.lock().unwrap().len(), moves_after_first, "retry must not move or re-aim");
        let all_wheels = tab.wheels.lock().unwrap().clone();
        assert_eq!(all_wheels.len(), 6, "retry should preserve discrete notch pacing");
        assert!(
            all_wheels.iter().all(|&(x, y, dx, dy)| x == landed.x && y == landed.y && dx == 0.0 && dy == 100.0),
            "expected identical landed coordinates across both attempts: {all_wheels:?}"
        );
        assert_eq!(tab.wheel_acked.load(std::sync::atomic::Ordering::SeqCst), 6);

        // When the first attempt was not pre-aimed (so `aim()` applied jitter), the retry keeps that exact pixel.
        tab.wheels.lock().unwrap().clear();
        *tab.wheel_delay.lock().unwrap() = std::time::Duration::ZERO;
        let _ = input.wheel_timed(Point { x: 400.0, y: 300.0 }, 0.0, 200.0).await.unwrap();
        let jittered = input.pointer().unwrap();
        let moves_before_retry = tab.moves.lock().unwrap().len();
        let _ = input.wheel_timed_at(jittered, 0.0, 200.0).await.unwrap();
        assert_eq!(tab.moves.lock().unwrap().len(), moves_before_retry);
        let retry_wheels = tab.wheels.lock().unwrap().clone();
        assert_eq!(retry_wheels.len(), 4);
        assert!(retry_wheels.iter().all(|&(x, y, _, _)| x == jittered.x && y == jittered.y), "{retry_wheels:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn page_scroll_point_falls_back_to_center_when_all_candidates_rejected() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;

        // Fresh page-level scroll sends a null preferred pointer and a varied central anchor.
        *tab.scroll_point.lock().unwrap() = Some(serde_json::json!({ "x": 420.0, "y": 310.0 }));
        let mut anchors = std::collections::HashSet::new();
        for _ in 0..12 {
            let picked = crate::scrolling::page_scroll_point(&page, "top", &mut input).await.unwrap();
            assert_eq!(picked, Point { x: 420.0, y: 310.0 });
            let call = tab.scroll_point_calls.lock().unwrap().last().unwrap().clone();
            assert_eq!(call[0]["v"], serde_json::Value::Null);
            let fx = call[1]["v"][0].as_f64().unwrap();
            let fy = call[1]["v"][1].as_f64().unwrap();
            assert!((0.35..=0.65).contains(&fx) && (0.35..=0.65).contains(&fy), "anchor out of band: {call}");
            anchors.insert(((fx * 800.0).round() as i64, (fy * 600.0).round() as i64));
        }
        assert!(anchors.len() >= 4, "expected varied central anchors, got {}", anchors.len());

        // Move pointer to (200, 150); when pageScrollPoint accepts it, reuse it.
        input.mark_aimed(Point { x: 200.0, y: 150.0 });
        input.move_to(Point { x: 200.0, y: 150.0 }, 1).await.unwrap();
        *tab.scroll_point.lock().unwrap() = Some(serde_json::json!({ "x": 200.0, "y": 150.0 }));
        let reused = crate::scrolling::page_scroll_point(&page, "top", &mut input).await.unwrap();
        assert_eq!(reused, Point { x: 200.0, y: 150.0 });
        let call = tab.scroll_point_calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(call[0]["v"], serde_json::json!({ "x": 200.0, "y": 150.0 }));

        assert_eq!(
            crate::scrolling::find_page_scroll_point(&page, "top", &mut input).await,
            Some(Point { x: 200.0, y: 150.0 }),
        );

        // When pageScrollPoint returns null (preferred and every grid candidate rejected), edge-scroll lookup
        // preserves None while normal page_scroll_point falls back to center instead of reusing the rejected pointer.
        *tab.scroll_point.lock().unwrap() = Some(serde_json::Value::Null);
        assert_eq!(crate::scrolling::find_page_scroll_point(&page, "top", &mut input).await, None);
        let fallback = crate::scrolling::page_scroll_point(&page, "top", &mut input).await.unwrap();
        assert_eq!(fallback, Point { x: 400.0, y: 300.0 });
        drop(input);

        // With human input off, no extra arguments are sent and null still falls back to center.
        let mut plain = Input::new(&page, false).await;
        let plain_fallback = crate::scrolling::page_scroll_point(&page, "top", &mut plain).await.unwrap();
        assert_eq!(plain_fallback, Point { x: 400.0, y: 300.0 });
        let last_call = tab.scroll_point_calls.lock().unwrap().last().unwrap().clone();
        assert_eq!(last_call, serde_json::json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn scroll_into_view_wheels_nested_scroller_and_stops_when_slow() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;
        let make_el = |id: &str| Element {
            frame: "top".into(),
            handle: browse_core::RemoteRef::new(
                FrameId::from("top"),
                browse_core::World::Isolated,
                browse_core::DocumentId(1),
                id,
            ),
        };

        let nested = make_el("nested");
        crate::actions::scroll_into_view(&page, &mut input, &nested).await.unwrap();
        let wheels = tab.wheels.lock().unwrap().clone();
        assert!(!wheels.is_empty(), "expected wheel flicks over the nested scroller");
        for (x, y, _, _) in &wheels {
            assert!((51.0..=349.0).contains(x) && (101.0..=299.0).contains(y), "wheel ({x}, {y}) missed nested box");
        }
        // Foreground tabs still call helpers.scrollIntoView so IntersectionObserver confirms visibility.
        assert_eq!(tab.scroll_into_view_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Already visible now: no wheel flick runs, and helpers.scrollIntoView still confirms via IntersectionObserver.
        let before = wheels.len();
        crate::actions::scroll_into_view(&page, &mut input, &nested).await.unwrap();
        assert_eq!(tab.wheels.lock().unwrap().len(), before);
        assert_eq!(tab.scroll_into_view_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Covered nested scroller (point: null): even with the pointer already inside the box, sends no wheel and
        // defers straight to native scrollIntoView.
        tab.wheels.lock().unwrap().clear();
        assert_eq!(input.pointer(), Some(Point { x: 200.0, y: 200.0 }));
        let covered = make_el("nested-covered");
        crate::actions::scroll_into_view(&page, &mut input, &covered).await.unwrap();
        assert!(tab.wheels.lock().unwrap().is_empty(), "must not wheel a covered nested scroller");
        assert_eq!(tab.scroll_into_view_calls.load(std::sync::atomic::Ordering::SeqCst), 3);

        // Throttled tab (slow wheel ack): stops after a single flick and lets scrollIntoView finish.
        tab.wheels.lock().unwrap().clear();
        *tab.wheel_delay.lock().unwrap() = std::time::Duration::from_millis(150);
        let far = make_el("nested-far");
        crate::actions::scroll_into_view(&page, &mut input, &far).await.unwrap();
        let total_dy: f64 = tab.wheels.lock().unwrap().iter().map(|(_, _, _, dy)| *dy).sum();
        assert!((450.0..=900.0).contains(&total_dy), "expected one bounded flick before slow break, got {total_dy}");
        assert_eq!(tab.scroll_into_view_calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn wheel_to_edge_uses_bounded_flicks_and_falls_back_when_far_stuck_or_slow() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;
        let at = Point { x: 400.0, y: 300.0 };
        let state_of = |y: f64, height: f64| {
            serde_json::json!({
                "x": 0.0,
                "y": y,
                "width": 800.0,
                "height": height,
                "clientWidth": 800.0,
                "clientHeight": 600.0,
                "hidden": false,
            })
        };

        // Already at top: no wheel and no fallback needed.
        let top = state_of(0.0, 2000.0);
        let read_top = || std::future::ready(Ok(state_of(0.0, 2000.0)));
        assert!(crate::scrolling::wheel_to_edge(&mut input, at, "top", &top, &read_top).await.unwrap());
        assert!(tab.wheels.lock().unwrap().is_empty());

        // Reachable bottom (1400 px): wheels across flicks at one landed coordinate without fallback.
        let read_2000 = || {
            let y = tab.wheels.lock().unwrap().iter().map(|(_, _, _, dy)| *dy).sum::<f64>().clamp(0.0, 1400.0);
            std::future::ready(Ok(state_of(y, 2000.0)))
        };
        assert!(crate::scrolling::wheel_to_edge(&mut input, at, "bottom", &top, &read_2000).await.unwrap());
        let wheels = tab.wheels.lock().unwrap().clone();
        assert!(!wheels.is_empty());
        let (first_x, first_y, _, _) = wheels[0];
        assert!(wheels.iter().all(|(x, y, _, _)| *x == first_x && *y == first_y), "re-aimed between flicks: {wheels:?}");
        let sum_dy: f64 = wheels.iter().map(|(_, _, _, dy)| *dy).sum();
        assert!((sum_dy - 1400.0).abs() <= 2.0, "expected ~1400 px, got {sum_dy}");

        // Too far (> EDGE_MAX_WHEEL_PX): returns false immediately without sending wheels.
        tab.wheels.lock().unwrap().clear();
        let huge = state_of(0.0, 20_000.0);
        let read_huge = || std::future::ready(Ok(state_of(0.0, 20_000.0)));
        assert!(!crate::scrolling::wheel_to_edge(&mut input, at, "bottom", &huge, &read_huge).await.unwrap());
        assert!(tab.wheels.lock().unwrap().is_empty());

        // Stuck scroller: stops after one flick and returns false.
        let stuck = state_of(0.0, 3000.0);
        let read_stuck = || std::future::ready(Ok(state_of(0.0, 3000.0)));
        assert!(!crate::scrolling::wheel_to_edge(&mut input, at, "bottom", &stuck, &read_stuck).await.unwrap());
        let stuck_dy: f64 = tab.wheels.lock().unwrap().iter().map(|(_, _, _, dy)| *dy).sum();
        assert!((700.0..=1000.0).contains(&stuck_dy), "expected one flick when stuck, got {stuck_dy}");

        // Slow/throttled ack: stops after one flick and returns false when still short of bottom.
        tab.wheels.lock().unwrap().clear();
        *tab.wheel_delay.lock().unwrap() = std::time::Duration::from_millis(150);
        let slow_start = state_of(0.0, 4000.0);
        let read_4000 = || {
            let y = tab.wheels.lock().unwrap().iter().map(|(_, _, _, dy)| *dy).sum::<f64>().clamp(0.0, 3400.0);
            std::future::ready(Ok(state_of(y, 4000.0)))
        };
        assert!(!crate::scrolling::wheel_to_edge(&mut input, at, "bottom", &slow_start, &read_4000).await.unwrap());
        let slow_dy: f64 = tab.wheels.lock().unwrap().iter().map(|(_, _, _, dy)| *dy).sum();
        assert!((700.0..=1000.0).contains(&slow_dy), "expected one flick when slow, got {slow_dy}");
    }

    #[tokio::test]
    async fn shift_is_held_across_a_run_of_shifted_keys() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        input.type_text("A?b", 0.0).await.unwrap();
        let keys = tab.keys.lock().unwrap();
        let codes: Vec<&str> = keys.iter().map(|key| key.code.as_str()).collect();
        assert_eq!(codes.len(), 8, "{codes:?}");
        let shift = codes[0];
        assert!(matches!(shift, "ShiftLeft" | "ShiftRight"), "{codes:?}");
        assert_eq!(codes, [shift, "KeyA", "KeyA", "Slash", "Slash", shift, "KeyB", "KeyB"]);
        let downs: Vec<bool> = keys.iter().map(|key| key.down).collect();
        assert_eq!(downs, [true, true, false, true, false, false, true, false]);
    }

    #[tokio::test]
    async fn newlines_are_shift_enter_only_when_asked() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        input.type_text("a\n", 0.0).await.unwrap();
        assert!(tab.keys.lock().unwrap().iter().all(|key| key.modifiers == Modifiers::NONE), "a plain Enter by default");
        tab.keys.lock().unwrap().clear();
        input.set_shift_enter(true);
        input.type_text("a\n\nb", 0.0).await.unwrap();
        let keys = tab.keys.lock().unwrap();
        let codes: Vec<&str> = keys.iter().map(|key| key.code.as_str()).collect();
        let shift = codes[2];
        assert!(matches!(shift, "ShiftLeft" | "ShiftRight"), "{codes:?}");
        assert_eq!(codes, ["KeyA", "KeyA", shift, "Enter", "Enter", "Enter", "Enter", shift, "KeyB", "KeyB"]);
        assert!(keys.iter().filter(|key| key.code == "Enter").all(|key| key.modifiers.contains(Modifiers::SHIFT)));
        assert_eq!(keys[9].modifiers, Modifiers::NONE, "Shift is up after the line breaks");
    }

    #[tokio::test]
    async fn shift_comes_up_before_inserted_text() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        input.type_text("Aé", 0.0).await.unwrap();
        let codes: Vec<String> = tab.keys.lock().unwrap().iter().map(|key| key.code.clone()).collect();
        assert_eq!(codes.len(), 4, "{codes:?}");
        assert!(matches!(codes[3].as_str(), "ShiftLeft" | "ShiftRight"), "Shift is up before the insert");
        assert_eq!(*tab.inserts.lock().unwrap(), vec!["é".to_string()]);
    }

    #[tokio::test]
    async fn press_emits_consistent_shift_state_and_no_duplicate_shift() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        let expected_bang = vec![
            ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
            ev(true, "Digit1", "!", Modifiers::SHIFT),
            ev(false, "Digit1", "!", Modifiers::SHIFT),
            ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
        ];
        for combo in ["!", "Shift+!", "Shift+1", "Shift+Digit1"] {
            input.press(combo).await.unwrap();
            assert_eq!(drain(&tab), expected_bang, "{combo}");
            assert_eq!(input.modifiers, Modifiers::NONE, "{combo}");
        }

        input.press("Control+A").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ControlLeft", "Control", Modifiers::CONTROL),
                ev(true, "KeyA", "a", Modifiers::CONTROL),
                ev(false, "KeyA", "a", Modifiers::CONTROL),
                ev(false, "ControlLeft", "Control", Modifiers::NONE),
            ]
        );

        let alt_shift = Modifiers(Modifiers::ALT.bits() | Modifiers::SHIFT.bits());
        input.press("Alt+!").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "AltLeft", "Alt", Modifiers::ALT),
                ev(true, "ShiftLeft", "Shift", alt_shift),
                ev(true, "Digit1", "!", alt_shift),
                ev(false, "Digit1", "!", alt_shift),
                ev(false, "ShiftLeft", "Shift", Modifiers::ALT),
                ev(false, "AltLeft", "Alt", Modifiers::NONE),
            ]
        );

        input.press("Shift").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
            ]
        );

        input.press("Shift+Tab").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "Tab", "Tab", Modifiers::SHIFT),
                ev(false, "Tab", "Tab", Modifiers::SHIFT),
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
            ]
        );

        // When Shift is already held, press("!") neither double-presses nor releases it.
        input.key_down(&Modifier::Shift.key_def()).await.unwrap();
        drain(&tab);
        input.press("!").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "Digit1", "!", Modifiers::SHIFT),
                ev(false, "Digit1", "!", Modifiers::SHIFT),
            ]
        );
        assert_eq!(input.modifiers, Modifiers::SHIFT);
    }

    #[tokio::test]
    async fn press_cancelled_after_shift_down_reconciles_before_next_key() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        let entered = Arc::new(tokio::sync::Notify::new());
        tab.key_behaviors.lock().unwrap().extend([KeyBehavior::Ok, KeyBehavior::Pending(entered.clone())]);
        {
            let mut input = Input::new(&page, false).await;
            {
                let press = input.press("!");
                tokio::pin!(press);
                tokio::select! {
                    biased;
                    res = &mut press => panic!("press unexpectedly completed: {res:?}"),
                    _ = entered.notified() => {}
                }
            }
            assert_eq!(input.modifiers, Modifiers::SHIFT);
            let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
            assert_eq!(codes, vec!["ShiftLeft"]);
        }
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "Digit1", "!", Modifiers::SHIFT),
            ]
        );

        // A new Input reconciles the exact abandoned Shift code before dispatching the next unshifted key.
        let mut next = Input::new(&page, false).await;
        assert_eq!(next.modifiers, Modifiers::NONE);
        assert!(next.state.abandoned_modifiers.is_empty());
        next.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        drop(next);

        // Exact physical code (e.g. ShiftRight from human-mode auto-shift) is preserved on reconciliation.
        page.input.lock().await.abandoned_modifiers.push(KeyDef {
            key: "Shift".into(),
            code: "ShiftRight".into(),
            text: String::new(),
        });
        let mut right = Input::new(&page, false).await;
        right.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftRight", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
    }

    #[tokio::test]
    async fn press_rejected_shift_up_surfaces_error_and_reconciles_before_next_key() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        // Reused Input: rejected Shift up returns an error, keeps the local bit and code, and reconciles before "a".
        let mut input = Input::new(&page, false).await;
        tab.key_behaviors.lock().unwrap().extend([
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Err("shift up boom"),
        ]);
        let err = input.press("!").await.unwrap_err();
        assert!(err.to_string().contains("shift up boom"), "{err}");
        assert_eq!(input.modifiers, Modifiers::SHIFT);
        assert_eq!(input.state.abandoned_modifiers.len(), 1);
        assert_eq!(input.state.abandoned_modifiers[0].code, "ShiftLeft");
        drain(&tab);

        input.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        assert_eq!(input.modifiers, Modifiers::NONE);
        assert!(input.state.abandoned_modifiers.is_empty());

        // New Input: if Input::new's reconcile also fails, Shift remains tracked and is released before "a".
        tab.key_behaviors.lock().unwrap().extend([
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Err("shift up boom 2"),
            KeyBehavior::Err("reconcile boom"),
        ]);
        let err = input.press("!").await.unwrap_err();
        assert!(err.to_string().contains("shift up boom 2"), "{err}");
        drop(input);
        drain(&tab);

        let mut next = Input::new(&page, false).await;
        assert_eq!(next.modifiers, Modifiers::SHIFT);
        assert_eq!(next.state.abandoned_modifiers.len(), 1);
        assert_eq!(drain(&tab), vec![ev(false, "ShiftLeft", "Shift", Modifiers::NONE)]);

        next.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        assert_eq!(next.modifiers, Modifiers::NONE);
        assert!(next.state.abandoned_modifiers.is_empty());
    }

    #[tokio::test]
    async fn press_dialog_after_shift_down_retains_shift_until_dismissed() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };
        let open_dialog = |tab: &RecordingTab| {
            let dialog = browse_core::Dialog {
                kind: browse_core::DialogKind::Confirm,
                message: "sure?".into(),
                default_prompt: String::new(),
                url: "about:blank".into(),
            };
            let _ = tab.events.send(browse_core::PageEvent::DialogOpened(dialog));
        };

        // ShiftLeft down succeeds, then a dialog opens while "!" down is in flight.
        let entered = Arc::new(tokio::sync::Notify::new());
        tab.key_behaviors.lock().unwrap().extend([KeyBehavior::Ok, KeyBehavior::Pending(entered.clone())]);
        let mut input = Input::new(&page, false).await;
        let (res, ()) = tokio::join!(input.press("!"), async {
            entered.notified().await;
            open_dialog(&tab);
        });
        assert!(res.unwrap_err().downcast_ref::<Interrupted>().is_some());
        assert_eq!(input.modifiers, Modifiers::SHIFT);
        let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
        assert_eq!(codes, vec!["ShiftLeft"]);
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "Digit1", "!", Modifiers::SHIFT),
            ]
        );
        drop(input);

        // Reconciliation while the dialog is still open must retain the held Shift code.
        let mut during = Input::new(&page, false).await;
        assert_eq!(during.modifiers, Modifiers::SHIFT);
        assert_eq!(during.state.abandoned_modifiers.len(), 1);
        assert_eq!(during.state.abandoned_modifiers[0].code, "ShiftLeft");
        assert!(drain(&tab).is_empty());

        // Once dismissed, the exact ShiftLeft up precedes the next unshifted key.
        let _ = tab.events.send(browse_core::PageEvent::DialogClosed { accepted: false });
        assert!(page.wait_until(std::time::Duration::from_secs(2), std::time::Duration::from_millis(5), |p| p.dialog().is_none()).await);
        during.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        assert_eq!(during.modifiers, Modifiers::NONE);
        assert!(during.state.abandoned_modifiers.is_empty());
        drop(during);

        // A dialog opening while an abandoned ShiftRight release is in flight also retains that exact code.
        page.input.lock().await.abandoned_modifiers.push(KeyDef {
            key: "Shift".into(),
            code: "ShiftRight".into(),
            text: String::new(),
        });
        let releasing = Arc::new(tokio::sync::Notify::new());
        tab.key_behaviors.lock().unwrap().push_back(KeyBehavior::Pending(releasing.clone()));
        let (mut right, ()) = tokio::join!(Input::new(&page, false), async {
            releasing.notified().await;
            open_dialog(&tab);
        });
        assert_eq!(right.modifiers, Modifiers::SHIFT);
        assert_eq!(right.state.abandoned_modifiers.len(), 1);
        assert_eq!(right.state.abandoned_modifiers[0].code, "ShiftRight");
        assert_eq!(drain(&tab), vec![ev(false, "ShiftRight", "Shift", Modifiers::NONE)]);

        let _ = tab.events.send(browse_core::PageEvent::DialogClosed { accepted: false });
        assert!(page.wait_until(std::time::Duration::from_secs(2), std::time::Duration::from_millis(5), |p| p.dialog().is_none()).await);
        right.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftRight", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        assert_eq!(right.modifiers, Modifiers::NONE);
        assert!(right.state.abandoned_modifiers.is_empty());
    }

    #[tokio::test]
    async fn type_text_rejected_final_shift_up_blocks_submit_and_reconciles() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        let mut input = Input::new(&page, false).await;
        tab.key_behaviors.lock().unwrap().extend([
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Err("shift up boom"),
        ]);
        let budget = browse_core::EvictionBudget::new(page.tab());
        let err = crate::actions::type_and_submit(&budget, &mut input, "A", 0.0, false, true).await.unwrap_err();
        assert!(err.to_string().contains("shift up boom"), "{err}");
        assert_eq!(input.modifiers, Modifiers::SHIFT);
        let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
        assert_eq!(codes, vec!["ShiftLeft"]);
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "KeyA", "A", Modifiers::SHIFT),
                ev(false, "KeyA", "A", Modifiers::SHIFT),
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
            ]
        );

        // Once the driver accepts the release, Enter is preceded by ShiftLeft up rather than sent as Shift+Enter.
        input.press("Enter").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "Enter", "Enter", Modifiers::NONE),
                ev(false, "Enter", "Enter", Modifiers::NONE),
            ]
        );
        assert_eq!(input.modifiers, Modifiers::NONE);
        assert!(input.state.abandoned_modifiers.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn press_stalled_shift_up_times_out_when_unbounded_and_warns_against_replay() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        let stalled = Arc::new(tokio::sync::Notify::new());
        tab.key_behaviors.lock().unwrap().extend([
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Ok,
            KeyBehavior::Pending(stalled),
        ]);

        let mut input = Input::new(&page, false).await;
        assert!(!input.bounded, "normal press calls run with bounded = false");
        let started = tokio::time::Instant::now();
        let mut phase = input.phase(SideEffect::Press);
        let res = tokio::time::timeout(BOUNDED_REPLY * 4, phase.press("!"))
            .await
            .expect("modifier release must time out even when bounded = false");
        let elapsed = started.elapsed();
        assert!(elapsed >= BOUNDED_REPLY && elapsed < BOUNDED_REPLY * 4, "unexpected elapsed: {elapsed:?}");

        let err = res.as_ref().unwrap_err();
        assert!(
            err.chain().any(|e| matches!(e.downcast_ref::<DriverError>(), Some(DriverError::Timeout(d)) if *d == BOUNDED_REPLY)),
            "expected typed DriverError::Timeout, got: {err:?}"
        );
        assert!(lost_contact(err), "expected lost_contact for modifier release timeout: {err:?}");

        let surfaced = after_dispatch(phase.finish(res)).unwrap_err().to_string();
        assert!(surfaced.contains("may already have handled it"), "{surfaced}");
        let lower = surfaced.to_ascii_lowercase();
        assert!(!lower.contains("try again") && !lower.contains("retry"), "{surfaced}");

        assert_eq!(input.modifiers, Modifiers::SHIFT);
        let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
        assert_eq!(codes, vec!["ShiftLeft"]);
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "Digit1", "!", Modifiers::SHIFT),
                ev(false, "Digit1", "!", Modifiers::SHIFT),
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
            ]
        );
        drop(input);

        // Next Input reconciles the unacknowledged ShiftLeft before dispatching the next key.
        let mut next = Input::new(&page, false).await;
        assert_eq!(next.modifiers, Modifiers::NONE);
        assert!(next.state.abandoned_modifiers.is_empty());
        next.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn type_text_cancelled_during_delay_retains_shift_for_next_input() {
        let (page, tab) = recording_page().await;
        let drain = |tab: &RecordingTab| -> Vec<(bool, String, String, Modifiers)> {
            let mut keys = tab.keys.lock().unwrap();
            let out = keys.iter().map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers)).collect();
            keys.clear();
            out
        };
        let ev = |down: bool, code: &str, key: &str, modifiers: Modifiers| {
            (down, code.to_string(), key.to_string(), modifiers)
        };

        // Cancel type_text("A", 2000.0) during the post-character delay after KeyA up, while ShiftLeft is still held.
        {
            let mut input = Input::new(&page, false).await;
            let cancelled = tokio::time::timeout(std::time::Duration::from_millis(500), input.type_text("A", 2000.0)).await;
            assert!(cancelled.is_err(), "type_text should still be sleeping in the 2000 ms delay");
            assert_eq!(input.modifiers, Modifiers::SHIFT);
            let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
            assert_eq!(codes, vec!["ShiftLeft"]);
        }
        assert_eq!(
            drain(&tab),
            vec![
                ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT),
                ev(true, "KeyA", "A", Modifiers::SHIFT),
                ev(false, "KeyA", "A", Modifiers::SHIFT),
            ]
        );

        // The next Input releases the retained ShiftLeft before dispatching its own key.
        let mut next = Input::new(&page, false).await;
        assert_eq!(next.modifiers, Modifiers::NONE);
        assert!(next.state.abandoned_modifiers.is_empty());
        next.type_text("a", 0.0).await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
        drop(next);

        // Cancelling while ShiftLeft down itself is still in flight also retains ShiftLeft for reconciliation.
        let entered = Arc::new(tokio::sync::Notify::new());
        tab.key_behaviors.lock().unwrap().push_back(KeyBehavior::Pending(entered.clone()));
        {
            let mut input = Input::new(&page, false).await;
            {
                let typing = input.type_text("A", 0.0);
                tokio::pin!(typing);
                tokio::select! {
                    biased;
                    res = &mut typing => panic!("type_text unexpectedly completed: {res:?}"),
                    _ = entered.notified() => {}
                }
            }
            assert_eq!(input.modifiers, Modifiers::SHIFT);
            let codes: Vec<&str> = input.state.abandoned_modifiers.iter().map(|k| k.code.as_str()).collect();
            assert_eq!(codes, vec!["ShiftLeft"]);
        }
        assert_eq!(drain(&tab), vec![ev(true, "ShiftLeft", "Shift", Modifiers::SHIFT)]);

        let mut after = Input::new(&page, false).await;
        assert_eq!(after.modifiers, Modifiers::NONE);
        assert!(after.state.abandoned_modifiers.is_empty());
        after.press("a").await.unwrap();
        assert_eq!(
            drain(&tab),
            vec![
                ev(false, "ShiftLeft", "Shift", Modifiers::NONE),
                ev(true, "KeyA", "a", Modifiers::NONE),
                ev(false, "KeyA", "a", Modifiers::NONE),
            ]
        );
    }

    #[tokio::test]
    async fn press_rejects_already_held_primary_modifier_without_dispatch() {
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        input.key_down(&Modifier::Shift.key_def()).await.unwrap();
        tab.keys.lock().unwrap().clear();

        for combo in ["Shift", "Control+Shift", "Shift+Shift"] {
            let err = input.press(combo).await.unwrap_err();
            assert!(err.to_string().contains("already held"), "{combo}: {err}");
            assert!(tab.keys.lock().unwrap().is_empty(), "{combo} must not dispatch any key event");
            assert_eq!(input.modifiers, Modifiers::SHIFT, "{combo}");
        }

        // A different primary modifier still presses cleanly while preserving the caller's Shift.
        input.press("Control").await.unwrap();
        let ctrl_shift = Modifiers(Modifiers::CONTROL.bits() | Modifiers::SHIFT.bits());
        let recorded: Vec<(bool, String, String, Modifiers)> = tab
            .keys
            .lock()
            .unwrap()
            .iter()
            .map(|k| (k.down, k.code.clone(), k.key.clone(), k.modifiers))
            .collect();
        assert_eq!(
            recorded,
            vec![
                (true, "ControlLeft".to_string(), "Control".to_string(), ctrl_shift),
                (false, "ControlLeft".to_string(), "Control".to_string(), Modifiers::SHIFT),
            ]
        );
        assert_eq!(input.modifiers, Modifiers::SHIFT);
    }

    #[tokio::test]
    async fn human_keys_hold_dwell_while_non_human_stays_instant() {
        let (page, tab) = recording_page().await;
        let mut human_input = Input::new(&page, true).await;
        human_input.type_text("ab", 0.0).await.unwrap();
        human_input.press("Enter").await.unwrap();
        let keys = tab.keys.lock().unwrap().clone();
        let times = tab.key_times.lock().unwrap().clone();
        assert_eq!(keys.len(), 6);
        for pair in 0..3 {
            assert!(keys[pair * 2].down && !keys[pair * 2 + 1].down);
            let dwell = times[pair * 2 + 1].duration_since(times[pair * 2]).as_millis();
            assert!(dwell >= 30, "human key {} dwell {dwell} ms < 30 ms", keys[pair * 2].code);
        }

        let (fast_page, fast_tab) = recording_page().await;
        let mut fast_input = Input::new(&fast_page, false).await;
        fast_input.type_text("ab", 0.0).await.unwrap();
        fast_input.press("Enter").await.unwrap();
        let fast_times = fast_tab.key_times.lock().unwrap().clone();
        assert_eq!(fast_times.len(), 6);
        for pair in 0..3 {
            let dwell = fast_times[pair * 2 + 1].duration_since(fast_times[pair * 2]).as_millis();
            assert!(dwell < 15, "non-human key dwell {dwell} ms should be instant");
        }
    }

    #[tokio::test]
    async fn held_move_ack_is_flushed_by_down_while_hover_and_non_flushing_await_move() {
        let (page, tab) = recording_page_with(true, MoveBehavior::FlushOnDown).await;
        let mut input = Input::new(&page, false).await;
        tokio::time::timeout(std::time::Duration::from_millis(250), input.click(Point { x: 10.0, y: 20.0 }, "left", 1)).await.expect("click stalled").unwrap();
        assert!(input.pressed() && input.state.buttons == 0);
        assert_eq!(*tab.order.lock().unwrap(), vec!["move-sent", "down", "move-ack", "up"]);

        let delay = std::time::Duration::from_millis(45);
        let (page, tab) = recording_page_with(true, MoveBehavior::DelayOk(delay)).await;
        let mut input = Input::new(&page, false).await;
        let started = std::time::Instant::now();
        input.move_to(Point { x: 12.0, y: 34.0 }, 1).await.unwrap();
        assert!(started.elapsed() >= std::time::Duration::from_millis(35) && *tab.order.lock().unwrap() == vec!["move-sent", "move-ack"]);

        let (page, _) = recording_page_with(true, MoveBehavior::DelayError(delay)).await;
        assert!(Input::new(&page, false).await.move_to(Point { x: 12.0, y: 34.0 }, 1).await.unwrap_err().to_string().contains("hover boom"));

        let (page, bidi) = recording_page_with(false, MoveBehavior::DelayOk(delay)).await;
        Input::new(&page, false).await.click(Point { x: 10.0, y: 20.0 }, "left", 1).await.unwrap();
        assert_eq!(*bidi.order.lock().unwrap(), vec!["move-sent", "move-ack", "down", "up"]);
    }

    #[tokio::test]
    async fn hold_keeps_the_button_down_before_releasing() {
        for flushes_on_down in [false, true] {
            let (page, tab) = recording_page_with(flushes_on_down, MoveBehavior::Immediate).await;
            let mut input = Input::new(&page, false).await;
            let started = std::time::Instant::now();
            input.hold(Point { x: 10.0, y: 20.0 }, "left", 120).await.unwrap();
            assert!(started.elapsed() >= std::time::Duration::from_millis(120), "released too soon");
            assert!(input.pressed() && input.state.buttons == 0, "the button is up afterwards");
            assert_eq!(*tab.order.lock().unwrap(), vec!["move-sent", "move-ack", "down", "up"]);
        }
    }

    #[tokio::test]
    async fn a_hold_stopped_mid_press_is_released_by_the_next_action() {
        let (page, tab) = recording_page().await;
        {
            let mut input = Input::new(&page, false).await;
            let stopped = tokio::time::timeout(std::time::Duration::from_millis(60), input.hold(Point { x: 10.0, y: 20.0 }, "left", 30_000)).await;
            assert!(stopped.is_err(), "the hold was still pressing");
        }
        assert_eq!(*tab.order.lock().unwrap(), vec!["move-sent", "move-ack", "down"]);
        let input = Input::new(&page, false).await;
        assert_eq!(*tab.order.lock().unwrap(), vec!["move-sent", "move-ack", "down", "up"], "the next action lets go first");
        assert_eq!((input.state.buttons, input.state.abandoned_buttons), (0, 0));
    }

    #[tokio::test]
    async fn a_dialog_opened_by_the_press_ends_the_hold() {
        let (page, tab) = recording_page().await;
        let events = tab.events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let dialog = browse_core::Dialog { kind: browse_core::DialogKind::Confirm, message: "sure?".into(), default_prompt: String::new(), url: "about:blank".into() };
            let _ = events.send(browse_core::PageEvent::DialogOpened(dialog));
        });
        let mut input = Input::new(&page, false).await;
        let held = tokio::time::timeout(std::time::Duration::from_secs(5), input.hold(Point { x: 10.0, y: 20.0 }, "left", 30_000)).await.expect("the hold ignored the dialog");
        assert!(held.unwrap_err().downcast_ref::<Interrupted>().is_some());
        assert_eq!((input.state.buttons, input.state.abandoned_buttons), (0, 0));
    }

    #[derive(Clone, Copy)]
    enum RealCdpCase {
        ImmediateOk,
        DialogBlocksDown,
        DialogAfterFastDown,
        MoveErrorAfterDown,
        DownError,
        MoveHangsAfterDown,
        DownHangsAfterDispatch,
    }

    #[derive(Clone, Copy)]
    enum UpAction { Ok, Fail, Pend }

    struct RealPointerCdp {
        events: broadcast::Sender<browse_cdp::CdpEvent>,
        mouse_events: Mutex<Vec<serde_json::Value>>,
        flush: tokio::sync::Notify,
        down_sent: tokio::sync::Notify,
        up_sent: tokio::sync::Notify,
        up_actions: Mutex<std::collections::VecDeque<UpAction>>,
        first_move_held: std::sync::atomic::AtomicBool,
        /// Moves with a button held never answer, like a hidden tab's stalled ones.
        held_moves_pend: std::sync::atomic::AtomicBool,
        case: RealCdpCase,
    }

    impl RealPointerCdp {
        async fn attach(case: RealCdpCase) -> (Arc<Self>, Arc<TabPage>) {
            let cdp = Arc::new(Self {
                events: broadcast::channel(32).0,
                mouse_events: Mutex::new(Vec::new()),
                flush: tokio::sync::Notify::new(),
                down_sent: tokio::sync::Notify::new(),
                up_sent: tokio::sync::Notify::new(),
                up_actions: Mutex::new(std::collections::VecDeque::new()),
                first_move_held: false.into(),
                held_moves_pend: false.into(),
                case,
            });
            let driver: Arc<dyn browse_core::TabDriver> = browse_cdp::CdpTabDriver::new(cdp.clone());
            (cdp, TabPage::attach(1, driver).await.unwrap())
        }
        fn queue_up(&self, actions: &[UpAction]) {
            self.up_actions.lock().unwrap().extend(actions.iter().copied());
        }
        fn emit_dialog(&self, open: bool) {
            let (method, params) = if open {
                ("Page.javascriptDialogOpening", serde_json::json!({ "type": "alert", "message": "Hovered", "url": "about:blank" }))
            } else { ("Page.javascriptDialogClosed", serde_json::json!({ "result": true })) };
            let _ = self.events.send(browse_cdp::CdpEvent { session_id: None, method: method.into(), params });
        }

        async fn assert_next_move_clean(&self, page: &Arc<TabPage>) {
            let mut input = Input::new(page, false).await;
            input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
            let events = self.mouse_events.lock().unwrap();
            let last = events.last().unwrap();
            assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)), "CDP leaked buttons: {last}");
        }
    }

    #[async_trait::async_trait]
    impl browse_cdp::Cdp for RealPointerCdp {
        async fn send(&self, method: &str, params: serde_json::Value, _: Option<&str>) -> Result<serde_json::Value, browse_cdp::CdpError> {
            if method == "Page.getFrameTree" {
                return Ok(serde_json::json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } }));
            }
            if method == "Input.dispatchMouseEvent" {
                self.mouse_events.lock().unwrap().push(params.clone());
                match params["type"].as_str() {
                    Some("mouseMoved")
                        if params["buttons"] != 0 && self.held_moves_pend.load(std::sync::atomic::Ordering::SeqCst) =>
                    {
                        std::future::pending::<()>().await
                    }
                    Some("mouseMoved")
                        if !matches!(self.case, RealCdpCase::ImmediateOk)
                            && !self.first_move_held.swap(true, std::sync::atomic::Ordering::SeqCst) =>
                    {
                        self.flush.notified().await;
                        match self.case {
                            RealCdpCase::ImmediateOk => {}
                            RealCdpCase::DialogBlocksDown | RealCdpCase::MoveHangsAfterDown | RealCdpCase::DownHangsAfterDispatch => std::future::pending().await,
                            RealCdpCase::DialogAfterFastDown => { self.emit_dialog(true); tokio::time::sleep(std::time::Duration::from_millis(10)).await; }
                            RealCdpCase::MoveErrorAfterDown => return Err(browse_cdp::CdpError::Protocol("move failed".into())),
                            RealCdpCase::DownError => {}
                        }
                    }
                    Some("mousePressed") => {
                        self.flush.notify_waiters();
                        self.down_sent.notify_waiters();
                        match self.case {
                            RealCdpCase::DialogBlocksDown => { self.emit_dialog(true); std::future::pending().await }
                            RealCdpCase::DownHangsAfterDispatch => std::future::pending().await,
                            RealCdpCase::MoveErrorAfterDown => tokio::time::sleep(std::time::Duration::from_millis(15)).await,
                            RealCdpCase::DownError => return Err(browse_cdp::CdpError::Protocol("down failed".into())),
                            RealCdpCase::ImmediateOk | RealCdpCase::DialogAfterFastDown | RealCdpCase::MoveHangsAfterDown => {}
                        }
                    }
                    Some("mouseReleased") => {
                        self.up_sent.notify_waiters();
                        let action = self.up_actions.lock().unwrap().pop_front().unwrap_or(UpAction::Ok);
                        match action {
                            UpAction::Ok => {}
                            UpAction::Fail => return Err(browse_cdp::CdpError::Protocol("release failed".into())),
                            UpAction::Pend => std::future::pending().await,
                        }
                    }
                    _ => {}
                }
            }
            Ok(serde_json::json!({}))
        }
        fn events(&self) -> broadcast::Receiver<browse_cdp::CdpEvent> { self.events.subscribe() }
    }

    #[tokio::test]
    async fn cdp_delayed_dialogs_and_errors_reconcile_button_state() {
        async fn click_err(page: &Arc<TabPage>) -> (anyhow::Error, (bool, i64), i64) {
            let mut input = Input::new(page, false).await;
            let err = tokio::time::timeout(std::time::Duration::from_millis(500), input.click(Point { x: 10.0, y: 20.0 }, "left", 1))
                .await.expect("click timed out").unwrap_err();
            let state = (input.pressed(), input.state.buttons);
            input.reset().await;
            (err, state, input.state.buttons)
        }

        for case in [RealCdpCase::DialogBlocksDown, RealCdpCase::DialogAfterFastDown] {
            let (cdp, page) = RealPointerCdp::attach(case).await;
            let (err, (pressed, btns), _) = click_err(&page).await;
            assert!(err.downcast_ref::<Interrupted>().is_some() && !pressed && btns == 0, "{err:?}");
            assert!(!cdp.mouse_events.lock().unwrap().iter().any(|e| e["type"] == "mouseReleased"));
            cdp.emit_dialog(false);
            assert!(page.wait_until(std::time::Duration::from_millis(300), std::time::Duration::from_millis(5), |p| p.dialog().is_none()).await);
            cdp.assert_next_move_clean(&page).await;
        }

        for (case, msg, expected_btns, released) in [
            (RealCdpCase::MoveErrorAfterDown, "move failed", 1, true),
            (RealCdpCase::DownError, "down failed", 0, false),
        ] {
            let (cdp, page) = RealPointerCdp::attach(case).await;
            let (err, (pressed, btns), after_reset) = click_err(&page).await;
            // The Down went out, so the click counts as pressed and a caller doesn't press again (#745).
            assert!(err.to_string().contains(msg) && pressed && btns == expected_btns && after_reset == 0, "{err}");
            assert_eq!(cdp.mouse_events.lock().unwrap().iter().any(|e| e["type"] == "mouseReleased"), released);
            cdp.assert_next_move_clean(&page).await;
        }

        // Cancelling a click after Down succeeds while Move remains pending must release the button before the next move.
        for reuse_input in [false, true] {
            let (cdp, page) = RealPointerCdp::attach(RealCdpCase::MoveHangsAfterDown).await;
            let mut input = Input::new(&page, false).await;
            assert!(tokio::time::timeout(std::time::Duration::from_millis(45), input.click(Point { x: 10.0, y: 20.0 }, "left", 1)).await.is_err());
            if reuse_input {
                input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
                let events = cdp.mouse_events.lock().unwrap();
                let last = events.last().unwrap();
                assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                    (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));
            } else {
                drop(input);
                cdp.assert_next_move_clean(&page).await;
            }
            assert!(cdp.mouse_events.lock().unwrap().iter().any(|e| e["type"] == "mouseReleased"));
        }
    }

    #[tokio::test]
    async fn cdp_unacked_down_cancel_and_interrupted_release_reconcile_until_ok() {
        async fn cancel_after_down_dispatched(cdp: &RealPointerCdp, input: &mut Input<'_>) {
            let down_sent = cdp.down_sent.notified();
            tokio::pin!(down_sent);
            down_sent.as_mut().enable();
            let click = input.click(Point { x: 10.0, y: 20.0 }, "left", 1);
            tokio::pin!(click);
            tokio::select! {
                biased;
                _ = down_sent => {}
                _ = &mut click => panic!("click unexpectedly finished before cancel"),
            }
            // Drop click while Down is in-flight (or Move is still pending).
        }

        // (a) Cancellation after Down dispatch before Down acknowledgement forces a reconciling Up on the next action.
        for reuse_input in [false, true] {
            let (cdp, page) = RealPointerCdp::attach(RealCdpCase::DownHangsAfterDispatch).await;
            let mut input = Input::new(&page, false).await;
            cancel_after_down_dispatched(&cdp, &mut input).await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            assert!(!cdp.mouse_events.lock().unwrap().iter().any(|e| e["type"] == "mouseReleased"));
            if reuse_input {
                input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
                assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
                let events = cdp.mouse_events.lock().unwrap();
                let last = events.last().unwrap();
                assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                    (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));
            } else {
                drop(input);
                cdp.assert_next_move_clean(&page).await;
                let st = page.input.lock().await;
                assert_eq!((st.abandoned_buttons, st.buttons), (0, 0));
            }
            let events = cdp.mouse_events.lock().unwrap();
            let rel_idx = events.iter().position(|e| e["type"] == "mouseReleased").expect("reconciling Up missing");
            assert_eq!(events.last().unwrap()["type"], "mouseMoved");
            assert!(rel_idx < events.len() - 1);
        }

        // (b1) Failing release_abandoned retains the abandoned bit until a subsequent release succeeds.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::MoveHangsAfterDown).await;
        {
            let mut input = Input::new(&page, false).await;
            assert!(tokio::time::timeout(std::time::Duration::from_millis(45), input.click(Point { x: 10.0, y: 20.0 }, "left", 1)).await.is_err());
        }
        cdp.queue_up(&[UpAction::Fail, UpAction::Ok]);
        let mut input = Input::new(&page, false).await;
        assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1), "error must not clear abandoned bit");
        input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
        assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
        assert_eq!(cdp.mouse_events.lock().unwrap().iter().filter(|e| e["type"] == "mouseReleased").count(), 2);
        let last = cdp.mouse_events.lock().unwrap().last().unwrap().clone();
        assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
            (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));

        // (b2) Timed-out release_abandoned retains the abandoned bit until a subsequent release succeeds.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::MoveHangsAfterDown).await;
        {
            let mut input = Input::new(&page, false).await;
            assert!(tokio::time::timeout(std::time::Duration::from_millis(45), input.click(Point { x: 10.0, y: 20.0 }, "left", 1)).await.is_err());
        }
        cdp.queue_up(&[UpAction::Pend, UpAction::Ok]);
        let mut input = Input::new(&page, false).await;
        assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1), "timeout must not clear abandoned bit");
        input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
        assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
        assert_eq!(cdp.mouse_events.lock().unwrap().iter().filter(|e| e["type"] == "mouseReleased").count(), 2);
        let last = cdp.mouse_events.lock().unwrap().last().unwrap().clone();
        assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
            (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));

        // (b3) Cancelled mid-flight release_abandoned retains the abandoned bit until a subsequent release succeeds.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::DownHangsAfterDispatch).await;
        {
            let mut input = Input::new(&page, false).await;
            cancel_after_down_dispatched(&cdp, &mut input).await;
        }
        cdp.queue_up(&[UpAction::Pend, UpAction::Ok]);
        {
            let up_sent = cdp.up_sent.notified();
            tokio::pin!(up_sent);
            up_sent.as_mut().enable();
            let next = Input::new(&page, false);
            tokio::pin!(next);
            tokio::select! {
                biased;
                _ = up_sent => {}
                _ = &mut next => panic!("Input::new unexpectedly finished before cancel"),
            }
        }
        {
            let st = page.input.lock().await;
            assert_eq!((st.abandoned_buttons, st.buttons), (1, 1), "cancelled release must retain abandoned bit");
        }
        cdp.assert_next_move_clean(&page).await;
        {
            let st = page.input.lock().await;
            assert_eq!((st.abandoned_buttons, st.buttons), (0, 0));
        }
        assert_eq!(cdp.mouse_events.lock().unwrap().iter().filter(|e| e["type"] == "mouseReleased").count(), 2);

        // (b4) A modal dialog opening while release_abandoned is pending clears the abandoned bit.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::DownHangsAfterDispatch).await;
        {
            let mut input = Input::new(&page, false).await;
            cancel_after_down_dispatched(&cdp, &mut input).await;
        }
        cdp.queue_up(&[UpAction::Pend]);
        let up_sent = cdp.up_sent.notified();
        tokio::pin!(up_sent);
        up_sent.as_mut().enable();
        let (input, ()) = tokio::join!(Input::new(&page, false), async {
            up_sent.await;
            cdp.emit_dialog(true);
        });
        assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
    }

    #[tokio::test]
    async fn cdp_failed_reconcile_blocks_move_and_bounded_or_drag_release_recovers() {
        // Blocker 1: When release_abandoned fails or times out inside move_to on a reused Input after an
        // acknowledged Down, move_to returns Err and never dispatches a pressed mouseMoved (buttons != 0).
        for failure in [UpAction::Fail, UpAction::Pend] {
            let (cdp, page) = RealPointerCdp::attach(RealCdpCase::MoveHangsAfterDown).await;
            let mut input = Input::new(&page, false).await;
            assert!(tokio::time::timeout(std::time::Duration::from_millis(45), input.click(Point { x: 10.0, y: 20.0 }, "left", 1)).await.is_err());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            cdp.queue_up(&[failure, UpAction::Ok]);
            let moves_before = cdp.mouse_events.lock().unwrap().iter().filter(|e| e["type"] == "mouseMoved").count();
            assert!(input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.is_err(), "move_to must fail when reconciling Up does not succeed");
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            let moves_after_err = cdp.mouse_events.lock().unwrap().iter().filter(|e| e["type"] == "mouseMoved").count();
            assert_eq!(moves_after_err, moves_before, "move_to must not dispatch mouseMoved while button is still pressed");
            assert!(cdp.mouse_events.lock().unwrap().iter().all(|e| e["type"] != "mouseMoved" || e["buttons"] == 0));

            input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
            let events = cdp.mouse_events.lock().unwrap();
            let last = events.last().unwrap();
            assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));
        }

        // Blocker 2: Bounded releases (middle-click and modifier-click) that time out after BOUNDED_REPLY
        // return Ok(()) to the caller while preserving abandoned/pressed state so subsequent moves reconcile.
        for (button, modifiers, expected_bit) in [
            ("middle", Modifiers::NONE, 4),
            ("left", Modifiers::CONTROL, 1),
        ] {
            let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
            cdp.queue_up(&[UpAction::Pend, UpAction::Fail, UpAction::Ok]);
            let mut input = Input::new(&page, false).await;
            input.modifiers = modifiers;
            input.click(Point { x: 10.0, y: 20.0 }, button, 1).await.unwrap();
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (expected_bit, expected_bit));
            // Reconcile fails once: move_to refuses to send a pressed mouseMoved.
            assert!(input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.is_err());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (expected_bit, expected_bit));
            assert!(cdp.mouse_events.lock().unwrap().iter().all(|e| e["type"] != "mouseMoved" || e["buttons"] == 0));
            // Reconcile succeeds next: clears both CDP and InputState and moves cleanly.
            input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
            let events = cdp.mouse_events.lock().unwrap();
            let last = events.last().unwrap();
            assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));
        }

        // Blocker 3: Failed drag release tracks the left-button press so reset() and release_abandoned() reconcile CDP.
        // (a) reset() succeeds in reconciling the failed drag Up.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        cdp.queue_up(&[UpAction::Fail, UpAction::Ok]);
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(Point { x: 10.0, y: 20.0 }, Point { x: 80.0, y: 90.0 }, 1).await.is_err());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            input.reset().await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
        }
        cdp.assert_next_move_clean(&page).await;

        // (b) When reset() also fails to release (or is bypassed), abandoned_buttons remains set and blocks pressed moves until Up succeeds.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        cdp.queue_up(&[UpAction::Fail, UpAction::Fail, UpAction::Fail, UpAction::Ok]);
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(Point { x: 10.0, y: 20.0 }, Point { x: 80.0, y: 90.0 }, 1).await.is_err());
            input.reset().await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            assert!(input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.is_err());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (1, 1));
            input.move_to(Point { x: 50.0, y: 60.0 }, 1).await.unwrap();
            assert_eq!((input.state.abandoned_buttons, input.state.buttons), (0, 0));
            let events = cdp.mouse_events.lock().unwrap();
            let last = events.last().unwrap();
            assert_eq!((&last["type"], &last["buttons"], &last["button"], &last["force"]),
                (&serde_json::json!("mouseMoved"), &serde_json::json!(0), &serde_json::json!("none"), &serde_json::json!(0.0)));
        }
    }

    #[tokio::test]
    async fn abandoned_press_releases_outside_viewport_without_poisoning_pointer() {
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        {
            let mut input = Input::new(&page, false).await;
            let stopped = tokio::time::timeout(std::time::Duration::from_millis(60), input.hold(Point { x: 10.0, y: 20.0 }, "left", 30_000)).await;
            assert!(stopped.is_err());
        }
        let input = Input::new(&page, false).await;
        assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.pointer), (0, 0, None));
        drop(input);
        {
            let events = cdp.mouse_events.lock().unwrap();
            let released = events.iter().find(|e| e["type"] == "mouseReleased").expect("missing release");
            assert_eq!((&released["x"], &released["y"], &released["clickCount"]),
                (&serde_json::json!(-1.0), &serde_json::json!(-1.0), &serde_json::json!(0)));
            assert!(events.iter().all(|e| e["type"] != "mouseMoved" || e["buttons"] == 0), "{events:?}");
        }

        // reset() after a failed click also releases outside the viewport rather than clicking the pressed point.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::MoveErrorAfterDown).await;
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.click(Point { x: 10.0, y: 20.0 }, "left", 1).await.is_err());
            input.reset().await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.pointer), (0, 0, None));
        }
        let events = cdp.mouse_events.lock().unwrap();
        let released = events.iter().find(|e| e["type"] == "mouseReleased").expect("missing release");
        assert_eq!((&released["x"], &released["y"], &released["clickCount"]),
            (&serde_json::json!(-1.0), &serde_json::json!(-1.0), &serde_json::json!(0)));
    }

    #[tokio::test]
    async fn failed_drag_moves_outside_viewport_before_releasing() {
        // A popup took over before the release at the target went out. Neither the cleanup nor the next action
        // (Escape, say) may drop it on the target or click the start: move outside the viewport, then release.
        fn assert_released_outside(events: &[serde_json::Value]) {
            let after: Vec<_> = events.iter().skip_while(|e| e["type"] != "mousePressed").skip(1).collect();
            let release = after.iter().rposition(|e| e["type"] == "mouseReleased").expect("no release");
            assert!(release > 0, "{after:?}");
            let (moved, released) = (after[release - 1], after[release]);
            assert_eq!((&moved["type"], &moved["x"], &moved["y"], &moved["buttons"]),
                (&serde_json::json!("mouseMoved"), &serde_json::json!(-1.0), &serde_json::json!(-1.0), &serde_json::json!(1)), "{after:?}");
            assert_eq!((&released["x"], &released["y"], &released["clickCount"]),
                (&serde_json::json!(-1.0), &serde_json::json!(-1.0), &serde_json::json!(0)));
            // After the drag's own failed release, nothing else goes out at the target or start.
            let drag_release = after.iter().position(|e| e["type"] == "mouseReleased").unwrap();
            assert!(after[drag_release + 1..].iter().all(|e| {
                let pt = (&e["x"], &e["y"]);
                pt != (&serde_json::json!(80.0), &serde_json::json!(90.0))
                    && pt != (&serde_json::json!(10.0), &serde_json::json!(20.0))
            }), "{after:?}");
        }
        let (from, to) = (Point { x: 10.0, y: 20.0 }, Point { x: 80.0, y: 90.0 });

        // The next action releases it.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        cdp.queue_up(&[UpAction::Fail]);
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(from, to, 1).await.is_err());
        }
        drop(Input::new(&page, false).await);
        assert_released_outside(&cdp.mouse_events.lock().unwrap());
        assert_eq!(page.input.lock().await.pointer, None);

        // reset() after the failed drag releases it.
        let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        cdp.queue_up(&[UpAction::Fail]);
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(from, to, 1).await.is_err());
            input.reset().await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.pointer), (0, 0, None));
        }
        assert_released_outside(&cdp.mouse_events.lock().unwrap());

        // In a hidden tab the move out can stall: the release still goes out outside the viewport, so the button isn't stuck.
        for use_reset in [false, true] {
            let (cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
            cdp.queue_up(&[UpAction::Fail]);
            {
                let mut input = Input::new(&page, false).await;
                assert!(input.drag(from, to, 1).await.is_err());
                cdp.held_moves_pend.store(true, std::sync::atomic::Ordering::SeqCst);
                if use_reset {
                    input.reset().await;
                }
            }
            drop(Input::new(&page, false).await);
            assert_released_outside(&cdp.mouse_events.lock().unwrap());
            {
                let st = page.input.lock().await;
                assert_eq!((st.abandoned_buttons, st.buttons, st.pointer), (0, 0, None), "reset: {use_reset}");
            }
            cdp.held_moves_pend.store(false, std::sync::atomic::Ordering::SeqCst);
            cdp.assert_next_move_clean(&page).await;
        }
    }

    #[test]
    fn after_dispatch_hides_retry_advice_for_stale_uncertain_delivery() {
        let err = anyhow::Error::new(crate::page::StaleContext)
            .context("The page navigated or re-rendered while browse was reading it; try again.");
        let out = after_dispatch::<()>(Delivery::Uncertain { err, effect: SideEffect::Fill }).unwrap_err();
        let text = out.to_string();
        let lower = text.to_ascii_lowercase();
        assert!(text.contains("may already have handled it"), "{text}");
        assert!(!lower.contains("try again") && !lower.contains("retry"), "{text}");
    }

    #[tokio::test]
    async fn scoped_phases_preserve_cumulative_dispatch() {
        let (_cdp, page) = RealPointerCdp::attach(RealCdpCase::ImmediateOk).await;
        let mut input = Input::new(&page, false).await;
        assert!(!input.dispatched());

        // Nested phase: an inner phase that dispatches nothing must not erase an outer dispatch
        // (e.g. fill's focus click or Select All followed by a first-key popup refusal).
        let mut outer = input.phase(SideEffect::Fill);
        outer.mark_dispatched();
        let inner = outer.phase(SideEffect::Fill);
        assert!(!inner.phase_dispatched());
        let inner_delivery = inner.finish::<()>(Err(anyhow!("popup")));
        assert!(matches!(inner_delivery, Delivery::NotSent(_)));
        assert!(outer.phase_dispatched());
        let outer_delivery = outer.finish(inner_delivery.into_result());
        assert!(matches!(outer_delivery, Delivery::Uncertain { effect: SideEffect::Fill, .. }));
        assert!(input.dispatched());

        // Sequential phase: stays phase-local for retry checks, while finish_with_prior preserves
        // the earlier step's delivery and never downgrades to NotSent.
        let next = input.phase(SideEffect::Type);
        assert!(!next.phase_dispatched());
        assert!(matches!(next.finish::<()>(Err(anyhow!("popup"))), Delivery::NotSent(_)));
        assert!(input.dispatched());

        let next = input.phase(SideEffect::Type);
        let delivery = next.finish_with_prior::<()>(Err(anyhow!("popup")), SideEffect::Click);
        assert!(matches!(delivery, Delivery::Uncertain { effect: SideEffect::Click, .. }));

        // Once the later phase itself dispatches, its own SideEffect wins.
        let mut next = input.phase(SideEffect::Type);
        next.mark_dispatched();
        let delivery = next.finish_with_prior::<()>(Err(anyhow!("popup")), SideEffect::Click);
        assert!(matches!(delivery, Delivery::Uncertain { effect: SideEffect::Type, .. }));
    }

    #[tokio::test]
    async fn uncertain_drag_only_reconciles_when_button_may_be_held() {
        let (from, to) = (Point { x: 10.0, y: 20.0 }, Point { x: 80.0, y: 90.0 });

        let (page, tab) = recording_page().await;
        *tab.drag_result.lock().unwrap() = Some(DragDelivery::Uncertain {
            err: DriverError::Unsupported("a drag the page cancelled or did not accept"),
            button_may_be_held: false,
        });
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(from, to, 1).await.is_err());
            assert!(input.dispatched());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.drag_start, input.state.pointer), (0, 0, None, None));
            input.reset().await;
        }
        drop(Input::new(&page, false).await);
        let order = tab.order.lock().unwrap().clone();
        assert!(order.is_empty(), "unexpected cleanup pointer events: {order:?}");

        let (page, tab) = recording_page().await;
        *tab.drag_result.lock().unwrap() = Some(DragDelivery::Uncertain {
            err: DriverError::Interrupted { message: "cut off".into(), reattached: false },
            button_may_be_held: true,
        });
        {
            let mut input = Input::new(&page, false).await;
            assert!(input.drag(from, to, 1).await.is_err());
            assert!(input.dispatched());
            assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.drag_start), (1, 1, Some(from)));
            input.reset().await;
            assert_eq!((input.state.abandoned_buttons, input.state.buttons, input.state.drag_start, input.state.pointer), (0, 0, None, None));
        }
        assert_eq!(*tab.order.lock().unwrap(), vec!["move-sent", "move-ack", "up"]);
    }

    fn sub_element() -> Element {
        Element {
            frame: "sub".into(),
            handle: browse_core::RemoteRef::new(FrameId::from("sub"), browse_core::World::Isolated, browse_core::DocumentId(2), "el"),
        }
    }

    #[tokio::test]
    async fn sync_hit_test_timeout_and_stale_never_press_and_hover_skips_unbounded_move() {
        let (at, local) = (Point { x: 150.0, y: 300.0 }, Point { x: 100.0, y: 200.0 });
        let wait = std::time::Duration::from_millis(250);

        for (failure, check_msg) in [(DriverError::Timeout(wait), true), (DriverError::Stale, false)] {
            let (page, tab) = recording_page_with(true, MoveBehavior::Immediate).await;
            *tab.sync_result.lock().unwrap() = Some(Err(failure));
            let mut input = Input::new(&page, false).await;
            input.modifiers = Modifiers::SHIFT;
            input.expect_frame(sub_element(), "Buy".into(), at, local, wait);
            let err = input.click(at, "left", 1).await.unwrap_err();
            if check_msg {
                assert!(err.to_string().contains("nothing was clicked"), "{err}");
            }
            assert!(!input.pressed());
            assert!(!tab.order.lock().unwrap().contains(&"down"));
            assert_eq!(*tab.sync_calls.lock().unwrap(), vec![((100.0, 200.0), Modifiers::SHIFT)]);
        }

        let (page, tab) = recording_page_with(true, MoveBehavior::FlushOnDown).await;
        *tab.sync_result.lock().unwrap() = Some(Ok(true));
        let mut input = Input::new(&page, false).await;
        input.expect_frame(sub_element(), "Buy".into(), at, local, wait);
        tokio::time::timeout(std::time::Duration::from_millis(200), input.move_to(at, 1)).await.unwrap().unwrap();
        assert!(tab.order.lock().unwrap().is_empty(), "armed OOPIF hover must not await an unbounded initial move");
        assert_eq!(*tab.hit_calls.lock().unwrap(), vec!["sub", "top"]);
    }

    #[tokio::test]
    async fn sync_hit_test_revalidates_element_and_ancestor_before_pressing() {
        let (at, local) = (Point { x: 150.0, y: 300.0 }, Point { x: 100.0, y: 200.0 });
        let wait = std::time::Duration::from_millis(250);

        for (hits, offset, needle) in [
            (vec!["<div>local overlay</div>"], (50.0, 100.0), "local overlay"),
            (vec!["done", "<div>parent modal</div>"], (50.0, 100.0), "parent modal"),
            (vec!["notconnected"], (50.0, 100.0), "document changed"),
            (vec!["done", "notconnected"], (50.0, 100.0), "document changed"),
            (vec!["done", "done"], (50.0, 140.0), "iframe moved"),
        ] {
            let (page, tab) = recording_page_with(true, MoveBehavior::Immediate).await;
            *tab.sync_result.lock().unwrap() = Some(Ok(true));
            *tab.frame_offset.lock().unwrap() = offset;
            *tab.hit_results.lock().unwrap() = hits.into();
            let mut input = Input::new(&page, false).await;
            input.expect_frame(sub_element(), "Buy".into(), at, local, wait);
            let err = input.click(at, "left", 1).await.unwrap_err();
            assert!(err.to_string().contains(needle), "expected {needle:?} in {err}");
            assert!(!input.pressed());
            assert!(!tab.order.lock().unwrap().contains(&"down"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn human_drag_approaches_before_sync_without_duplicate_arrival() {
        let (from, local, to) = (Point { x: 150.0, y: 300.0 }, Point { x: 100.0, y: 200.0 }, Point { x: 260.0, y: 340.0 });
        let wait = std::time::Duration::from_millis(250);

        let (page, tab) = recording_page().await;
        *tab.sync_result.lock().unwrap() = Some(Ok(true));
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        input.expect_frame(sub_element(), "Card".into(), from, local, wait);
        input.drag(from, to, 1).await.unwrap();
        let moves = tab.moves.lock().unwrap().clone();
        assert!(!moves.is_empty(), "expected human approach moves before OOPIF sync");
        assert_eq!(*tab.moves_before_sync.lock().unwrap(), vec![moves.len()]);
        assert_ne!(moves.last(), Some(&(from.x, from.y)), "approach must stop short of from: {moves:?}");
        assert_eq!(*tab.sync_calls.lock().unwrap(), vec![((100.0, 200.0), Modifiers::NONE)]);
        assert_eq!(*tab.drag_arrived.lock().unwrap(), vec![true], "synced drag must skip driver's initial move to from");

        // Same-process iframe / non-OOPIF driver: sync returns false, so driver.drag issues the arrival move to from.
        let (page, tab) = recording_page().await;
        *tab.sync_result.lock().unwrap() = Some(Ok(false));
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        input.expect_frame(sub_element(), "Card".into(), from, local, wait);
        input.drag(from, to, 1).await.unwrap();
        let moves = tab.moves.lock().unwrap().clone();
        assert!(!moves.is_empty() && moves.last() != Some(&(from.x, from.y)));
        assert_eq!(*tab.drag_arrived.lock().unwrap(), vec![false]);

        // Unarmed (point or forced) drag: approach stops short of from and driver.drag sends the arrival move.
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        input.drag(from, to, 1).await.unwrap();
        let moves = tab.moves.lock().unwrap().clone();
        assert!(!moves.is_empty(), "expected human approach moves before drag");
        assert_ne!(moves.last(), Some(&(from.x, from.y)), "driver.drag sends the final move to from: {moves:?}");
        assert_eq!(*tab.drag_arrived.lock().unwrap(), vec![false]);
    }

    #[tokio::test(start_paused = true)]
    async fn human_drag_revalidates_origin_after_approach() {
        let (from, local, to) = (Point { x: 150.0, y: 300.0 }, Point { x: 100.0, y: 200.0 }, Point { x: 260.0, y: 340.0 });
        let wait = std::time::Duration::from_millis(250);
        let top_element = || Element {
            frame: "top".into(),
            handle: browse_core::RemoteRef::new(FrameId::from("top"), browse_core::World::Isolated, browse_core::DocumentId(1), "card"),
        };

        // Main-frame element covered by a hover menu or detached during approach is rejected before dragging.
        for (hit, needle) in [("<div>hover menu</div>", "hover menu"), ("notconnected", "document changed")] {
            let (page, tab) = recording_page().await;
            *tab.hit_results.lock().unwrap() = vec![hit].into();
            let mut input = Input::new(&page, true).await;
            input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
            input.expect_hit_target(top_element(), "Card".into(), from, from);
            let err = input.drag(from, to, 1).await.unwrap_err();
            assert!(err.to_string().contains(needle), "expected {needle:?} in {err}");
            assert!(tab.drag_arrived.lock().unwrap().is_empty(), "must not start drag after failed revalidation");
            assert!(tab.sync_calls.lock().unwrap().is_empty(), "unscrolled target must not call sync_hit_test");
        }

        // Unscrolled child frame shifted during approach is rejected before dragging.
        let (page, tab) = recording_page().await;
        *tab.frame_offset.lock().unwrap() = (50.0, 140.0);
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        input.expect_hit_target(sub_element(), "Card".into(), from, local);
        let err = input.drag(from, to, 1).await.unwrap_err();
        assert!(err.to_string().contains("iframe moved"), "{err}");
        assert!(tab.drag_arrived.lock().unwrap().is_empty());

        // Scrolled same-process / non-OOPIF frame (sync returns false) still revalidates after approach.
        let (page, tab) = recording_page().await;
        *tab.sync_result.lock().unwrap() = Some(Ok(false));
        *tab.hit_results.lock().unwrap() = vec!["<div>menu</div>"].into();
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        input.expect_frame(sub_element(), "Card".into(), from, local, wait);
        let err = input.drag(from, to, 1).await.unwrap_err();
        assert!(err.to_string().contains("menu"), "{err}");
        assert!(tab.drag_arrived.lock().unwrap().is_empty());

        // Source covered mid-settle (before_press) is rejected without pressing for both unsynced and synced drags.
        for synced in [false, true] {
            let (page, tab) = recording_page().await;
            let mut input = Input::new(&page, true).await;
            input.state.pointer = Some(from);
            if synced {
                *tab.sync_result.lock().unwrap() = Some(Ok(true));
                input.expect_frame(sub_element(), "Card".into(), from, local, wait);
            } else {
                input.expect_hit_target(top_element(), "Card".into(), from, from);
            }
            let mut drag = std::pin::pin!(input.drag(from, to, 1));
            tokio::select! {
                biased;
                res = &mut drag => panic!("drag finished before settle completed (synced={synced}): {res:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            }
            assert!(tab.hit_calls.lock().unwrap().is_empty(), "revalidation must run after settle (synced={synced})");
            *tab.hit_results.lock().unwrap() = vec!["<div>hover menu</div>"].into();
            let err = drag.await.unwrap_err();
            assert!(err.to_string().contains("hover menu"), "expected cover rejection (synced={synced}), got {err}");
            assert!(tab.drag_arrived.lock().unwrap().is_empty(), "must not press when covered during settle (synced={synced})");
        }

        // Non-human drag skips approach and therefore does not issue an extra hit-test.
        let (page, tab) = recording_page().await;
        let mut input = Input::new(&page, false).await;
        input.expect_hit_target(top_element(), "Card".into(), from, from);
        input.drag(from, to, 1).await.unwrap();
        assert!(tab.hit_calls.lock().unwrap().is_empty());
        assert_eq!(*tab.drag_arrived.lock().unwrap(), vec![false]);
    }

    #[tokio::test(start_paused = true)]
    async fn drag_ends_preserves_source_expectation_across_destination_scroll() {
        let (page, tab) = recording_page().await;
        let ctx = browse_core::ToolContext {
            browser: Arc::new(browse_core::testing::SingleTabBrowser::new(tab.clone())),
            file_roots: vec![],
        };
        let tab_state = crate::state::tab(&ctx, 1).await.unwrap();
        // Initial source hit-test passes; post-approach revalidation during drag sees a cover over the fixed source.
        *tab.hit_results.lock().unwrap() = vec!["done", "<div>hover menu</div>"].into();
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 400.0, y: 300.0 });
        let from_spec = crate::target::Spec::Selector("#src".into());
        let to_spec = crate::target::Spec::Selector("#dst".into());
        let options = crate::actions::PointerOptions {
            timeout: std::time::Duration::from_secs(2),
            force: false,
            position: None,
            hit_test: true,
            enabled: false,
        };

        let (from, to) = crate::actions::drag_ends(
            &page,
            &tab_state,
            &mut input,
            (Some(&from_spec), None),
            (Some(&to_spec), None),
            options,
        )
        .await
        .unwrap();
        assert!(tab.wheel_sent.load(std::sync::atomic::Ordering::SeqCst) > 0, "expected destination lookup to scroll");
        assert!(input.target_frame.is_some(), "source expectation must survive destination wheel scroll");

        let err = input.drag(from.at, to.at, 1).await.unwrap_err();
        assert!(err.to_string().contains("hover menu"), "expected cover rejection, got {err}");
        assert_eq!(tab.hit_calls.lock().unwrap().len(), 2, "expected initial hit-test and post-approach revalidation");
        assert!(tab.drag_arrived.lock().unwrap().is_empty(), "must not press when source is covered during approach");
    }

    #[tokio::test(start_paused = true)]
    async fn walk_path_waits_delay_before_each_move_and_overlaps_ack() {
        let path = [
            (Point { x: 10.0, y: 10.0 }, 10.0),
            // Duplicate-pixel dwell folded into the next step's pre-delay must pause on (10, 10), not (11, 10).
            (Point { x: 11.0, y: 10.0 }, 35.0),
            (Point { x: 12.0, y: 10.0 }, 10.0),
        ];

        let (page, tab) = recording_page().await;
        let input = Input::new(&page, true).await;
        let start = tokio::time::Instant::now();
        input.walk_path(&path).await.unwrap();
        let times: Vec<u128> = tab.move_times.lock().unwrap().iter().map(|t| t.duration_since(start).as_millis()).collect();
        assert_eq!(times, vec![10, 45, 55]);
        assert_eq!(start.elapsed().as_millis(), 55);

        let (page, tab) = recording_page_with(false, MoveBehavior::DelayOk(std::time::Duration::from_millis(5))).await;
        let input = Input::new(&page, true).await;
        let start = tokio::time::Instant::now();
        input.walk_path(&path).await.unwrap();
        let times: Vec<u128> = tab.move_times.lock().unwrap().iter().map(|t| t.duration_since(start).as_millis()).collect();
        assert_eq!(times, vec![10, 45, 55]);
        assert_eq!(start.elapsed().as_millis(), 60);

        let (page, tab) = recording_page_with(false, MoveBehavior::FlushOnDown).await;
        let input = Input::new(&page, true).await;
        let start = tokio::time::Instant::now();
        input.walk_path(&path).await.unwrap();
        let times: Vec<u128> = tab.move_times.lock().unwrap().iter().map(|t| t.duration_since(start).as_millis()).collect();
        assert_eq!(times, vec![10, 45, 55]);
        assert_eq!(start.elapsed().as_millis(), 55 + MOVE_ACK_WAIT.as_millis());
    }

    #[tokio::test(start_paused = true)]
    async fn retarget_expected_point_remaps_slider_target_width() {
        let (page, _tab) = recording_page().await;
        let mut input = Input::new(&page, true).await;
        let slider = Element {
            frame: "top".into(),
            handle: browse_core::RemoteRef::new(FrameId::from("top"), browse_core::World::Isolated, browse_core::DocumentId(1), "slider"),
        };
        // 116x20 slider at (10, 20): center is (68, 30), effective width is min(116, 20) = 20 px.
        let center = Point { x: 68.0, y: 30.0 };
        let track = Point { x: 18.0, y: 30.0 };

        // Main-frame slider with no pending `target_frame` expectation.
        let aimed = input.aim_in_box(center, 116.0, 20.0);
        input.mark_aimed(aimed);
        assert_ne!(aimed, track);
        input.retarget_expected_point(&slider, aimed, track, track);
        input.mark_aimed(track);
        assert_eq!(input.state.take_target_width(aimed), None, "old aimed point width must not remain");
        assert_eq!(input.state.take_target_width(track), Some(20.0), "track point must keep 20 px width, not fall back to 40 px");

        // Iframe slider with an armed `expect_frame` expectation (offset by (50, 100)).
        let sub = sub_element();
        let local_aimed = input.aim_in_box(center, 116.0, 20.0);
        let page_aimed = Point { x: local_aimed.x + 50.0, y: local_aimed.y + 100.0 };
        let page_track = Point { x: track.x + 50.0, y: track.y + 100.0 };
        input.mark_aimed(page_aimed);
        input.expect_frame(sub.clone(), "Slider".into(), page_aimed, local_aimed, std::time::Duration::from_millis(250));
        input.retarget_expected_point(&sub, page_aimed, page_track, track);
        input.mark_aimed(page_track);
        assert_eq!(input.target_frame.as_ref().map(|t| (t.point, t.local)), Some((page_track, track)));
        assert_eq!(input.state.take_target_width(page_aimed), None, "old iframe aimed point width must not remain");
        assert_eq!(input.state.take_target_width(page_track), Some(20.0));
    }

    #[tokio::test(start_paused = true)]
    async fn unconsumed_target_widths_do_not_leak_across_actions() {
        let (page, tab) = recording_page().await;
        let from = Point { x: 400.0, y: 300.0 };
        let to = Point { x: 600.0, y: 300.0 };

        // (a) A drag cancelled during `approach` clears unconsumed widths for both the same and next `Input`.
        let mut input = Input::new(&page, true).await;
        input.state.pointer = Some(Point { x: 10.0, y: 10.0 });
        let _ = input.aim_in_box(from, 16.0, 16.0);
        input.mark_aimed(from);
        let _ = input.aim_in_box(to, 24.0, 24.0);
        input.mark_aimed(to);
        {
            let mut drag = std::pin::pin!(input.drag(from, to, 1));
            tokio::select! {
                biased;
                res = &mut drag => panic!("drag finished before cancel during approach: {res:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
            }
        }
        assert_eq!(input.state.take_target_width(from), None);
        assert_eq!(input.state.take_target_width(to), None);

        // Dropping an `Input` with an unconsumed (and still-pending) box aim clears it on drop.
        let aimed_to = input.aim_in_box(to, 24.0, 24.0);
        drop(input);
        {
            let mut st = page.input.lock().await;
            st.mark_aimed(to);
            assert_eq!(st.take_target_width(aimed_to), None);
            assert_eq!(st.take_target_width(to), None);
        }

        // `Input::new` also clears any stale width and `pending_box_aim` left in `InputState`.
        {
            let mut st = page.input.lock().await;
            let _ = st.aim_in_box(to, 14.0, 14.0);
            st.mark_aimed(to);
        }
        let mut next = Input::new(&page, true).await;
        let _ = next.aim_in_box(to, 80.0, 80.0);
        next.mark_aimed(to);
        assert_eq!(next.state.take_target_width(to), Some(80.0));
        assert_eq!(next.state.take_target_width(to), None);

        // (b) An unconsumed width from a keyboard-only fill is cleared before the next action at the same pixel,
        // both across `ensure_reachable` on the same `Input` and across a new `Input`.
        let same = Point { x: 220.0, y: 180.0 };
        let _ = next.aim_in_box(same, 18.0, 18.0);
        next.mark_aimed(same);
        next.type_text("hi", 0.0).await.unwrap();
        let ctx = browse_core::ToolContext {
            browser: Arc::new(browse_core::testing::SingleTabBrowser::new(tab)),
            file_roots: vec![],
        };
        let tab_state = crate::state::tab(&ctx, 1).await.unwrap();
        let spec = crate::target::Spec::Selector("#src".into());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let _ = crate::actions::ensure_reachable(&page, &tab_state, &mut next, &spec, deadline, true).await.unwrap();
        let _ = next.aim_in_box(same, 64.0, 64.0);
        next.mark_aimed(same);
        assert_eq!(next.state.take_target_width(same), Some(64.0));
        assert_eq!(next.state.take_target_width(same), None);

        // A drag's (from, to) pair, including identical-pixel endpoints, still preserves both widths in FIFO order.
        let _ = next.aim_in_box(same, 12.0, 12.0);
        next.mark_aimed(same);
        let _ = next.aim_in_box(same, 90.0, 90.0);
        next.mark_aimed(same);
        assert_eq!(next.state.take_target_width(same), Some(12.0));
        assert_eq!(next.state.take_target_width(same), Some(90.0));
        assert_eq!(next.state.take_target_width(same), None);
    }
}
