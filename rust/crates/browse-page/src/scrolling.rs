//! Waiting for a wheel scroll to land. A visible tab scrolls within a frame or two, but a hidden tab gets few frames,
//! so Chrome delivers its wheel late (a second or more) and in bursts. The wait is longer there, and done as soon as
//! the scroller reaches where the wheel should take it, so a late wheel is neither reported early nor sent twice.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use browse_core::{DriverError, Modifiers, PointerEvent, TabDriver};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::human::{self, Point};
use crate::input::{Input, Interrupted};
use crate::page::{Arg, TabPage};

/// A wheel frame ack at or above this means input delivery is throttled (for example, a background tab's ~1 Hz
/// compositor tick, even when `Emulation.setFocusEmulationEnabled(true)` makes `document.hidden` report `false`).
pub(crate) const WHEEL_SLOW_ACK: Duration = Duration::from_millis(100);
/// Upper bound on draining already-sent human wheel frames so a completely paused hidden tab cannot hang.
pub(crate) const WHEEL_DRAIN_WAIT: Duration = Duration::from_secs(5);

/// How long to wait for scrolling to start, to stay still before it counts as done, and at most.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Patience {
    idle: Duration,
    still: Duration,
    cap: Duration,
}

impl Patience {
    /// A visible tab, or a scroll that isn't a wheel (it lands at once).
    pub(crate) const VISIBLE: Patience =
        Patience { idle: Duration::from_millis(400), still: Duration::from_millis(150), cap: Duration::from_millis(1_200) };
    /// A hidden or throttled tab: Chromium commits queued wheel deltas on a ~1 Hz tick, so a partial scroll can pause
    /// slightly over 1 s before the rest lands.
    pub(crate) const HIDDEN: Patience =
        Patience { idle: Duration::from_millis(3_000), still: Duration::from_millis(1_500), cap: Duration::from_millis(5_000) };

    /// For a wheel in the tab whose `scrollState` is `state`, also using the longer wait when wheel acks were slow.
    pub(crate) fn for_wheel(state: &Value, slow: bool) -> Patience {
        if slow || state["hidden"].as_bool().unwrap_or(false) { Patience::HIDDEN } else { Patience::VISIBLE }
    }

    /// For a wheel in the tab whose `scrollState` is `state`.
    #[cfg(test)]
    pub(crate) fn for_tab(state: &Value) -> Patience {
        Self::for_wheel(state, false)
    }
}

/// Sends discrete human wheel notches with inter-notch pauses without dropping slow in-flight ticks, then waits for
/// every tick's ack up to `drain_wait`. Returns `true` when any tick ack took at least `WHEEL_SLOW_ACK` or draining
/// timed out.
pub(crate) async fn send_glide(
    page: &TabPage,
    driver: &Arc<dyn TabDriver>,
    at: Point,
    delta: (f64, f64),
    modifiers: Modifiers,
    drain_wait: Duration,
) -> Result<bool> {
    let frames = human::glide(delta.0, delta.1);
    let last = frames.len().saturating_sub(1);
    let mut pending = tokio::task::JoinSet::new();
    let mut slow = false;
    let mut last_err: Option<DriverError> = None;
    let record = |joined: std::result::Result<(std::result::Result<(), DriverError>, Duration), tokio::task::JoinError>,
                  slow: &mut bool,
                  last_err: &mut Option<DriverError>| {
        if let Ok((res, took)) = joined {
            *slow |= took >= WHEEL_SLOW_ACK;
            if let Err(err) = res {
                *last_err = Some(err);
            }
        }
    };
    for (i, frame) in frames.into_iter().enumerate() {
        if page.blocking_dialog().is_some() {
            return Err(Interrupted.into());
        }
        let event = PointerEvent::Wheel {
            x: at.x,
            y: at.y,
            delta_x: frame.x,
            delta_y: frame.y,
            modifiers,
        };
        let d = driver.clone();
        pending.spawn(async move {
            let sent = Instant::now();
            let res = d.pointer(event).await;
            (res, sent.elapsed())
        });
        while let Some(joined) = pending.try_join_next() {
            record(joined, &mut slow, &mut last_err);
        }
        if i < last {
            human::sleep_ms(human::wheel_notch_pause_ms()).await;
        }
    }
    let deadline = tokio::time::sleep(drain_wait);
    tokio::pin!(deadline);
    while !pending.is_empty() {
        tokio::select! {
            biased;
            _ = page.dialog_pauses() => return Err(Interrupted.into()),
            Some(joined) = pending.join_next() => record(joined, &mut slow, &mut last_err),
            _ = &mut deadline => {
                slow = true;
                break;
            }
        }
    }
    match last_err {
        Some(err) => Err(crate::page::driver_error(err)),
        None => Ok(slow),
    }
}

fn point_from_value(v: &Value) -> Option<Point> {
    Some(Point { x: v["x"].as_f64()?, y: v["y"].as_f64()? })
}

/// Picks a viewport point over the page's own scroller, not an iframe or nested scrollable area.
/// With `human` on, reuses the current pointer only when `pageScrollPoint` accepts it, otherwise trying a varied
/// point in the central band before the standard fallback grid. Returns `None` when every candidate is rejected (for
/// example, a full-viewport scrollable modal).
pub(crate) async fn find_page_scroll_point(page: &TabPage, frame: &str, input: &mut Input<'_>) -> Option<Point> {
    let human = input.human();
    let args = if human {
        let preferred = input.pointer().map(|p| json!({ "x": p.x, "y": p.y })).unwrap_or(Value::Null);
        let anchor = json!([human::random(0.35, 0.65), human::random(0.35, 0.65)]);
        vec![Arg::Value(preferred), Arg::Value(anchor)]
    } else {
        Vec::new()
    };
    let point = page.call_value(frame, "pageScrollPoint", args, false).await.ok()?;
    let at = point_from_value(&point)?;
    if human {
        input.mark_aimed(at);
    }
    Some(at)
}

/// Like [`find_page_scroll_point`], falling back to the viewport center when no safe point is found rather than
/// reusing a rejected pointer.
pub(crate) async fn page_scroll_point(page: &TabPage, frame: &str, input: &mut Input<'_>) -> Result<Point> {
    if let Some(at) = find_page_scroll_point(page, frame, input).await {
        return Ok(at);
    }
    let vp = page.call_value(frame, "viewport", vec![], false).await?;
    let width = vp["width"].as_f64().unwrap_or(800.0);
    let height = vp["height"].as_f64().unwrap_or(600.0);
    let at = Point { x: width / 2.0, y: height / 2.0 };
    if input.human() {
        input.mark_aimed(at);
    }
    Ok(at)
}

/// Picks a viewport point inside an already-visible, wheel-eligible element on `axis` (`"x"` or `"y"`) for a human
/// wheel scroll, or `None` when it cannot receive wheel events directly (e.g. `overflow: hidden`/`clip`, clipped away,
/// covered, or intercepted by a nested scroller on that axis), so `scroll({ to })` falls back to `scrollTo` without
/// scrolling the outer page.
pub(crate) async fn element_scroll_point(
    page: &TabPage,
    element: &crate::page::Element,
    axis: &str,
    input: &mut Input<'_>,
) -> Option<Point> {
    let anchor = json!([human::random(0.35, 0.65), human::random(0.35, 0.65)]);
    let pt = page
        .call_element(element, "elementScrollPoint", vec![Arg::Value(json!(axis)), Arg::Value(anchor)], false)
        .await
        .ok()?;
    let at = point_from_value(&pt)?;
    input.mark_aimed(at);
    Some(at)
}

/// A rectangle in viewport CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

impl Rect {
    pub(crate) fn from_value(v: &Value) -> Option<Self> {
        let (x, y, width, height) = (v["x"].as_f64()?, v["y"].as_f64()?, v["width"].as_f64()?, v["height"].as_f64()?);
        (width > 0.0 && height > 0.0).then_some(Self { x, y, width, height })
    }

    pub(crate) fn contains_inside(self, p: Point) -> bool {
        p.x >= self.x + 1.0 && p.x <= self.x + self.width - 1.0 && p.y >= self.y + 1.0 && p.y <= self.y + self.height - 1.0
    }
}

/// Nearest scrollable ancestor currently clipping an element, reported by `helpers.scrollChain(element, true)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NestedScroller {
    pub(crate) dx: f64,
    pub(crate) dy: f64,
    /// The scroller's full padding box in viewport coordinates (used to scroll the page toward it when offscreen).
    pub(crate) rect: Rect,
    /// The part of `rect` visible in the viewport and outer scrollers, or `None` when offscreen.
    pub(crate) visible_box: Option<Rect>,
    /// Hit-tested viewport point that delivers wheel events directly to this scroller, or `None` when covered/offscreen.
    pub(crate) point: Option<Point>,
    pub(crate) hidden: bool,
}

impl NestedScroller {
    pub(crate) fn from_value(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        Some(Self {
            dx: v["dx"].as_f64()?,
            dy: v["dy"].as_f64()?,
            rect: Rect::from_value(&v["rect"])?,
            visible_box: Rect::from_value(&v["box"]),
            point: point_from_value(&v["point"]),
            hidden: v["hidden"].as_bool().unwrap_or(false),
        })
    }
}

/// Once the scroller is here it stops waiting: within 150 ms of still.
const LANDED_STILL: Duration = Duration::from_millis(150);
/// Wheel steps are rounded, so the goal counts as reached this close.
const SLOP: f64 = 2.0;
/// Maximum wheel flicks used for a human `scroll({ to })` before falling back to `scrollTo`.
const EDGE_MAX_FLICKS: usize = 8;
/// Distances beyond this skip wheel flicks for `scroll({ to })` and jump straight via `scrollTo`.
pub(crate) const EDGE_MAX_WHEEL_PX: f64 = 6_000.0;

/// Signed horizontal scroll bounds `(min_left, max_left)` for `state` (`scrollState`).
/// Modern Chromium and Firefox represent horizontal RTL `scrollLeft` in `[-max_x, 0]`, with `0` at the right edge.
fn x_bounds(state: &Value, max_x: f64) -> (f64, f64) {
    if state["rtl"].as_bool().unwrap_or(false) { (-max_x, 0.0) } else { (0.0, max_x) }
}

/// Remaining `(dx, dy)` from `state` (`scrollState`) to `edge` (`"top"`, `"bottom"`, `"left"`, `"right"`), or `None`
/// when `state` lacks a scroll range, uses a vertical writing mode (callers fall back to `scrollTo`), or `edge` is
/// unknown.
pub(crate) fn edge_delta(state: &Value, edge: &str) -> Option<(f64, f64)> {
    if state["vertical"].as_bool().unwrap_or(false) {
        return None;
    }
    let num = |key: &str| state[key].as_f64();
    let (x, y) = (num("x")?, num("y")?);
    let max_x = (num("width")? - num("clientWidth")?).max(0.0);
    let max_y = (num("height")? - num("clientHeight")?).max(0.0);
    let (min_left, max_left) = x_bounds(state, max_x);
    match edge {
        "top" => Some((0.0, 0.0 - y)),
        "bottom" => Some((0.0, (max_y - y).max(0.0))),
        "left" => Some(((min_left - x).min(0.0), 0.0)),
        "right" => Some(((max_left - x).max(0.0), 0.0)),
        _ => None,
    }
}

/// Whether `state` is already at `edge` within `tol` CSS pixels.
pub(crate) fn at_edge(state: &Value, edge: &str, tol: f64) -> bool {
    edge_delta(state, edge).is_some_and(|(dx, dy)| dx.abs() <= tol && dy.abs() <= tol)
}

/// Scrolls toward `edge` with bounded human wheel flicks positioned at `at`. Returns `true` when the scroller reached
/// `edge` (within `SLOP`), or `false` when the caller should fall back to `scrollTo` (too far, stuck, slow/throttled
/// ack, or flick budget exhausted).
pub(crate) async fn wheel_to_edge<F, Fut>(
    input: &mut Input<'_>,
    at: Point,
    edge: &str,
    start: &Value,
    read: &F,
) -> Result<bool>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let Some((dx, dy)) = edge_delta(start, edge) else { return Ok(false) };
    if dx.abs() <= 0.5 && dy.abs() <= 0.5 {
        return Ok(true);
    }
    if dx.abs().max(dy.abs()) > EDGE_MAX_WHEEL_PX {
        return Ok(false);
    }
    let mut state = start.clone();
    let mut landed: Option<Point> = None;
    for _ in 0..EDGE_MAX_FLICKS {
        let Some((rx, ry)) = edge_delta(&state, edge) else { return Ok(false) };
        if landed.is_some() && rx.abs() <= SLOP && ry.abs() <= SLOP {
            return Ok(true);
        }
        // Stay at or below 1000 px so `human::glide` emits crisp 100 px notches instead of widening them.
        let cap = human::random(700.0, 1000.0);
        let step_x = if rx == 0.0 { 0.0 } else { rx.signum() * rx.abs().min(cap) };
        let step_y = if ry == 0.0 { 0.0 } else { ry.signum() * ry.abs().min(cap) };
        let slow = match landed {
            Some(p) => input.wheel_timed_at(p, step_x, step_y).await?,
            None => {
                let slow = input.wheel_timed(at, step_x, step_y).await?;
                landed = Some(input.pointer().unwrap_or(at));
                slow
            }
        };
        let settle_began = Instant::now();
        let patience = Patience::for_wheel(&state, slow);
        let next = settle_scroll(read, &state, goal(&state, step_x, step_y), patience).await?;
        if at_edge(&next, edge, SLOP) {
            return Ok(true);
        }
        let moved = match (state["x"].as_f64(), state["y"].as_f64(), next["x"].as_f64(), next["y"].as_f64()) {
            (Some(sx), Some(sy), Some(nx), Some(ny)) => (nx - sx).abs() >= 1.0 || (ny - sy).abs() >= 1.0,
            _ => next["x"] != state["x"] || next["y"] != state["y"],
        };
        state = next;
        if slow || !moved {
            break;
        }
        human::sleep_ms(human::random(90.0, 240.0) - settle_began.elapsed().as_secs_f64() * 1000.0).await;
    }
    Ok(at_edge(&state, edge, SLOP))
}

/// Where a wheel of `dx`/`dy` should take the scroller whose `scrollState` is `start`, clamped to its edges; `None`
/// for a state without a scroll range.
pub(crate) fn goal(start: &Value, dx: f64, dy: f64) -> Option<(f64, f64)> {
    let num = |key: &str| start[key].as_f64();
    let (x, y) = (num("x")?, num("y")?);
    let max_x = (num("width")? - num("clientWidth")?).max(0.0);
    let max_y = (num("height")? - num("clientHeight")?).max(0.0);
    let (min_left, max_left) = x_bounds(start, max_x);
    Some(((x + dx).clamp(min_left.min(x), max_left.max(x)), (y + dy).clamp(0.0, max_y.max(y))))
}

/// Whether a wheel of `dx`/`dy` has room to move the scroller whose `scrollState` is `start`.
pub(crate) fn has_room(start: &Value, dx: f64, dy: f64) -> bool {
    let num = |key: &str| start[key].as_f64().unwrap_or(0.0);
    if dy > 0.0 {
        num("y") + num("clientHeight") < num("height") - SLOP
    } else if dy < 0.0 {
        num("y") > 0.0
    } else {
        let max_x = (num("width") - num("clientWidth")).max(0.0);
        let (min_left, max_left) = x_bounds(start, max_x);
        if dx > 0.0 { num("x") < max_left - SLOP } else { num("x") > min_left }
    }
}

fn reached(state: &Value, start: &Value, goal: (f64, f64)) -> bool {
    let axis = |key: &str, to: f64| {
        let (Some(from), Some(at)) = (start[key].as_f64(), state[key].as_f64()) else { return false };
        if to > from + SLOP {
            at >= to - SLOP
        } else if to < from - SLOP {
            at <= to + SLOP
        } else {
            true
        }
    };
    axis("x", goal.0) && axis("y", goal.1)
}

/// The scroll position once scrolling settles: it reached `goal` and held still briefly, it moved and held still for
/// `patience.still`, or it never moved within `patience.idle`; at most `patience.cap`.
pub(crate) async fn settle_scroll<F, Fut>(read: &F, start: &Value, goal: Option<(f64, f64)>, patience: Patience) -> Result<Value>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let began = Instant::now();
    let mut state = read().await?;
    let mut still_since = Instant::now();
    while began.elapsed() < patience.cap {
        let moved = state["x"] != start["x"] || state["y"] != start["y"];
        if moved {
            let landed = goal.is_some_and(|goal| reached(&state, start, goal));
            if still_since.elapsed() >= if landed { LANDED_STILL } else { patience.still } {
                break;
            }
        } else if began.elapsed() >= patience.idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let next = read().await?;
        if next["x"] != state["x"] || next["y"] != state["y"] {
            still_since = Instant::now();
        }
        state = next;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(y: f64, hidden: bool) -> Value {
        json!({ "x": 0.0, "y": y, "width": 800.0, "height": 6000.0, "clientWidth": 800.0, "clientHeight": 600.0, "hidden": hidden })
    }

    /// A page whose scroll position follows `steps` (milliseconds after the start, position).
    fn timeline(steps: Vec<(u64, f64)>) -> impl Fn() -> std::future::Ready<Result<Value>> {
        let began = Instant::now();
        move || {
            let ms = began.elapsed().as_millis() as u64;
            let y = steps.iter().rfind(|(at, _)| *at <= ms).map_or(0.0, |(_, y)| *y);
            std::future::ready(Ok(page(y, true)))
        }
    }

    #[test]
    fn goal_is_clamped_to_the_scroll_range() {
        assert_eq!(goal(&page(400.0, false), 0.0, 400.0), Some((0.0, 800.0)));
        assert_eq!(goal(&page(5200.0, false), 0.0, 400.0), Some((0.0, 5400.0)));
        assert_eq!(goal(&page(100.0, false), 0.0, -400.0), Some((0.0, 0.0)));
        assert_eq!(goal(&json!({ "x": [0], "y": [0] }), 0.0, 400.0), None);
    }

    #[test]
    fn room_follows_the_wheel_direction() {
        assert!(has_room(&page(0.0, false), 0.0, 400.0));
        assert!(!has_room(&page(5400.0, false), 0.0, 400.0));
        assert!(!has_room(&page(0.0, false), 0.0, -400.0));
    }

    #[test]
    fn edge_delta_and_at_edge_cover_all_four_edges() {
        let state = json!({ "x": 120.0, "y": 400.0, "width": 2000.0, "height": 6000.0, "clientWidth": 800.0, "clientHeight": 600.0 });
        assert_eq!(edge_delta(&state, "top"), Some((0.0, -400.0)));
        assert_eq!(edge_delta(&state, "bottom"), Some((0.0, 5000.0)));
        assert_eq!(edge_delta(&state, "left"), Some((-120.0, 0.0)));
        assert_eq!(edge_delta(&state, "right"), Some((1080.0, 0.0)));
        assert_eq!(edge_delta(&state, "middle"), None);
        assert_eq!(edge_delta(&json!({ "x": 0.0 }), "top"), None);

        assert!(at_edge(&page(0.0, false), "top", 0.5));
        assert!(!at_edge(&page(1.0, false), "top", 0.5));
        assert!(at_edge(&page(5399.0, false), "bottom", SLOP));
        assert!(!at_edge(&page(5390.0, false), "bottom", SLOP));
    }

    #[test]
    fn rtl_and_vertical_writing_mode_scroll_bounds() {
        let rtl = |x: f64| {
            json!({ "x": x, "y": 0.0, "width": 2000.0, "height": 600.0, "clientWidth": 800.0, "clientHeight": 600.0, "rtl": true })
        };
        assert_eq!(edge_delta(&rtl(0.0), "left"), Some((-1200.0, 0.0)));
        assert_eq!(edge_delta(&rtl(0.0), "right"), Some((0.0, 0.0)));
        assert!(at_edge(&rtl(0.0), "right", 0.5));
        assert!(!at_edge(&rtl(0.0), "left", 0.5));
        assert_eq!(goal(&rtl(0.0), -400.0, 0.0), Some((-400.0, 0.0)));
        assert_eq!(goal(&rtl(0.0), 400.0, 0.0), Some((0.0, 0.0)));
        assert!(has_room(&rtl(0.0), -400.0, 0.0));
        assert!(!has_room(&rtl(0.0), 400.0, 0.0));

        assert_eq!(edge_delta(&rtl(-100.0), "left"), Some((-1100.0, 0.0)));
        assert_eq!(edge_delta(&rtl(-100.0), "right"), Some((100.0, 0.0)));
        assert_eq!(goal(&rtl(-100.0), 400.0, 0.0), Some((0.0, 0.0)));
        assert_eq!(goal(&rtl(-100.0), -2000.0, 0.0), Some((-1200.0, 0.0)));
        assert!(has_room(&rtl(-100.0), 400.0, 0.0));
        assert!(has_room(&rtl(-100.0), -400.0, 0.0));

        assert!(at_edge(&rtl(-1200.0), "left", 0.5));
        assert!(!has_room(&rtl(-1200.0), -400.0, 0.0));

        let vertical = json!({ "x": 0.0, "y": 0.0, "width": 2000.0, "height": 600.0, "clientWidth": 800.0, "clientHeight": 600.0, "vertical": true });
        assert_eq!(edge_delta(&vertical, "left"), None);
        assert_eq!(edge_delta(&vertical, "right"), None);
        assert!(!at_edge(&vertical, "left", 0.5));
    }

    #[test]
    fn nested_scroller_parses_visible_and_offscreen_boxes() {
        assert_eq!(NestedScroller::from_value(&Value::Null), None);
        let visible = NestedScroller::from_value(&json!({
            "dx": 0.0,
            "dy": 260.0,
            "rect": { "x": 50.0, "y": 100.0, "width": 300.0, "height": 200.0 },
            "box": { "x": 50.0, "y": 120.0, "width": 300.0, "height": 180.0 },
            "point": { "x": 200.0, "y": 210.0 },
            "hidden": false,
        }))
        .unwrap();
        let vis = visible.visible_box.unwrap();
        assert_eq!(visible.point, Some(Point { x: 200.0, y: 210.0 }));
        assert!(vis.contains_inside(Point { x: 200.0, y: 210.0 }));
        assert!(!vis.contains_inside(Point { x: 50.0, y: 210.0 }));

        let covered = NestedScroller::from_value(&json!({
            "dx": 0.0,
            "dy": 260.0,
            "rect": { "x": 50.0, "y": 100.0, "width": 300.0, "height": 200.0 },
            "box": { "x": 50.0, "y": 120.0, "width": 300.0, "height": 180.0 },
            "point": null,
            "hidden": false,
        }))
        .unwrap();
        assert!(covered.visible_box.is_some());
        assert_eq!(covered.point, None);

        let offscreen = NestedScroller::from_value(&json!({
            "dx": 0.0,
            "dy": 150.0,
            "rect": { "x": 50.0, "y": 1200.0, "width": 300.0, "height": 200.0 },
            "box": null,
            "point": null,
            "hidden": true,
        }))
        .unwrap();
        assert_eq!(offscreen.visible_box, None);
        assert_eq!(offscreen.point, None);
        assert!(offscreen.hidden);
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_wheel_in_a_hidden_tab_counts_as_moved() {
        // The wheel lands 1.5 s after it was sent: a visible tab's 400 ms wait would call it dropped and wheel again.
        let start = page(400.0, true);
        let read = timeline(vec![(0, 400.0), (1_500, 600.0), (1_550, 800.0)]);
        let state = settle_scroll(&read, &start, goal(&start, 0.0, 400.0), Patience::for_tab(&start)).await.unwrap();
        assert_eq!(state["y"], 800.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_partway_in_a_hidden_tab_is_not_reported_as_the_end() {
        let start = page(0.0, true);
        let read = timeline(vec![(0, 0.0), (100, 54.0), (700, 250.0), (900, 400.0)]);
        let began = Instant::now();
        let state = settle_scroll(&read, &start, goal(&start, 0.0, 400.0), Patience::for_tab(&start)).await.unwrap();
        assert_eq!(state["y"], 400.0);
        assert!(began.elapsed() < Duration::from_millis(1_200), "done soon after it reaches the goal");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wheel_that_stops_short_settles_after_holding_still() {
        // Scroll snapping or a page handling the wheel itself: it never reaches the goal.
        let start = page(0.0, true);
        let read = timeline(vec![(0, 0.0), (100, 300.0)]);
        let state = settle_scroll(&read, &start, goal(&start, 0.0, 400.0), Patience::for_tab(&start)).await.unwrap();
        assert_eq!(state["y"], 300.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_visible_tab_keeps_its_short_waits() {
        let start = page(0.0, false);
        let began = Instant::now();
        let read = || std::future::ready(Ok(page(0.0, false)));
        settle_scroll(&read, &start, goal(&start, 0.0, 400.0), Patience::for_tab(&start)).await.unwrap();
        assert!(began.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_wheel_with_hidden_false_waits_past_a_one_second_pause() {
        // Focus emulation reports `hidden: false` on a background tab while Chromium still commits the rest of a
        // partially applied wheel on the next ~1 Hz tick (just over 1 s after the ack).
        let start = page(0.0, false);
        let read = timeline(vec![(0, 150.0), (1_100, 500.0)]);
        let state = settle_scroll(&read, &start, goal(&start, 0.0, 500.0), Patience::for_wheel(&start, true)).await.unwrap();
        assert_eq!(state["y"], 500.0);
    }
}
