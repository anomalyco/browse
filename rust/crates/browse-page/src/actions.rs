//! Actionability and pointer targeting: wait for the element to be visible, enabled and stable, scroll it into
//! view, pick a point in it, translate that point through iframes to the page, and check that the element (not an
//! overlay) would receive the input there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Map, Value, json};

use crate::human::{self, Point};
use crate::input::Input;
use crate::page::{Element, TabPage, v};
use crate::state::PageTab;
use crate::target::{self, Resolved, ResolveOptions, Spec};

const RETRY: Duration = Duration::from_millis(100);
/// Covered-element checks retried before failing: enough for a fading toast or a layout shift, not for a modal. A
/// check where the element moved since the last one doesn't count, for up to MOVE_WAIT: it is still animating into
/// place (a menu sliding out from under a header).
const HIT_RETRIES: usize = 3;
/// How long covered checks keep waiting for a moving element to settle. Bounded so an element that never stops
/// moving (a carousel behind a cookie banner) still fails in a few seconds, not after the whole action timeout.
const MOVE_WAIT: Duration = Duration::from_secs(3);
/// Upper bound on waiting for the browser's compositor to route pointer input into a scrolled child frame.
const HIT_SYNC_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct PointerOptions {
    pub timeout: Duration,
    pub force: bool,
    /// Offset from the element's top-left corner, in CSS pixels.
    pub position: Option<Point>,
    pub hit_test: bool,
    pub enabled: bool,
}

enum Prepare {
    Detached,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Prepare {
    fn from(error: anyhow::Error) -> Self {
        let message = error.to_string();
        if crate::page::is_stale(&error) || message.contains("document changed") || message.contains("navigated or re-rendered") {
            Prepare::Detached
        } else {
            Prepare::Failed(error)
        }
    }
}

/// Resolves the target and returns it with the page point to send input to.
pub async fn locate(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, spec: &Spec, options: PointerOptions) -> Result<(Resolved, Point)> {
    let deadline = Instant::now() + options.timeout;
    let mut first = true;
    loop {
        // The first attempt gets the whole timeout, so a failure reports the timeout the caller gave (not the
        // microseconds-shorter remainder, which reads as "waited 499 ms").
        let remaining = if std::mem::take(&mut first) {
            options.timeout
        } else {
            deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100))
        };
        let resolved = target::resolve(page, tab_state, spec, ResolveOptions { timeout: remaining, act: true }).await?;
        match prepare(page, input, &resolved, deadline, options).await {
            Ok(point) => return Ok((resolved, point)),
            Err(Prepare::Detached) if Instant::now() < deadline => {
                tokio::time::sleep(RETRY).await;
                continue;
            }
            Err(Prepare::Detached) => return Err(target::miss(format!("{} kept re-rendering or detaching from the page; take a new snapshot and retry", describe(&resolved, spec)))),
            Err(Prepare::Failed(error)) => return Err(error),
        }
    }
}

fn describe(resolved: &Resolved, spec: &Spec) -> String {
    if resolved.label.is_empty() { spec.label() } else { format!("{} ({})", resolved.label, spec.label()) }
}

/// Fails when input at the element's click point would reach something else: the same "Can't reach" check and
/// message as click, for callers that write to a field without clicking it (fill on text fields). Scrolls the
/// element into view and hit-tests the point; it waits for nothing else, the caller having waited for visible,
/// enabled and editable. When the element detaches or re-renders it resolves the spec again and checks the new
/// element, until the deadline, and returns the element it checked, which is the one to write to. force does no
/// check and just returns the element.
pub async fn ensure_reachable(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, spec: &Spec, deadline: Instant, force: bool) -> Result<(Resolved, Option<Point>)> {
    loop {
        input.clear_target_widths();
        let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
        let resolved = target::resolve(page, tab_state, spec, ResolveOptions { timeout: remaining, act: true }).await?;
        if force {
            return Ok((resolved, None));
        }
        let options = PointerOptions { timeout: remaining, force: false, position: None, hit_test: true, enabled: true };
        match reach(page, input, &resolved, deadline, options, false).await {
            Ok(point) => return Ok((resolved, point)),
            Err(Prepare::Detached) if Instant::now() < deadline => {
                tokio::time::sleep(RETRY).await;
                continue;
            }
            Err(Prepare::Detached) => return Err(target::miss(format!("{} kept re-rendering or detaching from the page; take a new snapshot and retry", describe(&resolved, spec)))),
            Err(Prepare::Failed(error)) => return Err(error),
        }
    }
}

async fn prepare(page: &Arc<TabPage>, input: &mut Input<'_>, resolved: &Resolved, deadline: Instant, options: PointerOptions) -> std::result::Result<Point, Prepare> {
    let element = &resolved.element;
    let name = if resolved.label.is_empty() { "the element".to_string() } else { resolved.label.clone() };
    if !options.force {
        let states: Vec<&str> = if options.enabled { vec!["visible", "enabled", "stable"] } else { vec!["visible", "stable"] };
        loop {
            let state = page.call_element(element, "checkStates", vec![v(&states)], true).await?;
            match state.as_str().unwrap_or("ok") {
                "ok" => break,
                "notconnected" => return Err(Prepare::Detached),
                missing => {
                    if Instant::now() >= deadline {
                        let reason = match missing {
                            "visible" => "is not visible",
                            "enabled" => "is disabled",
                            "editable" => "is not editable",
                            "stable" => "keeps moving (it is animating)",
                            other => other,
                        };
                        return Err(Prepare::Failed(target::miss(format!("{name} {reason}; waited {} ms", options.timeout.as_millis()))));
                    }
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }
    match reach(page, input, resolved, deadline, options, true).await? {
        Some(point) => Ok(point),
        None => Err(Prepare::Failed(target::miss(format!("{name} has no visible box to click")))),
    }
}

/// Scrolls the element into view, picks a point in it and checks that nothing covers that point, retrying a fade or
/// a shift until the deadline. Returns None when it has no box to hit-test; wait_for_point says whether to retry
/// that until the deadline or answer at once. No state waits: the states are prepare's job.
async fn reach(page: &Arc<TabPage>, input: &mut Input<'_>, resolved: &Resolved, deadline: Instant, options: PointerOptions, wait_for_point: bool) -> std::result::Result<Option<Point>, Prepare> {
    let element = &resolved.element;
    let name = if resolved.label.is_empty() { "the element".to_string() } else { resolved.label.clone() };
    let track_scroll = options.hit_test && !options.force && element.frame != page.main_frame();
    // Record a child frame's origin before scrolling so `ScrollOutcome::Called` can tell whether an ancestor moved,
    // without reusing a pre-scroll `clickPoint` or probing unscrolled hidden frames.
    let (before_origin, mut scroll) = if track_scroll {
        let origin = page.offset_to_page_with_origin(element, Point { x: 0.0, y: 0.0 }).await?.origin;
        (Some(origin), scroll_child_into_view(page, element).await?)
    } else {
        scroll_into_view(page, input, element).await?;
        (None, ScrollOutcome::Skipped)
    };
    let mut hit_attempts = 0;
    let mut rescrolled = false;
    let mut last_box: Option<[f64; 4]> = None;
    let move_deadline = Instant::now() + MOVE_WAIT;
    loop {
        let point = page.call_element(element, "clickPoint", vec![v(options.position.map(|p| json!({ "x": p.x, "y": p.y })))], true).await?;
        if point.is_null() {
            if !wait_for_point || Instant::now() >= deadline || options.force {
                return Ok(None);
            }
            tokio::time::sleep(RETRY).await;
            if track_scroll {
                scroll = scroll.max(scroll_child_into_view(page, element).await?);
            } else {
                scroll_into_view(page, input, element).await?;
            }
            continue;
        }
        let center = Point { x: point["x"].as_f64().unwrap_or(0.0), y: point["y"].as_f64().unwrap_or(0.0) };
        if !point["inViewport"].as_bool().unwrap_or(true) {
            if track_scroll {
                if !rescrolled {
                    rescrolled = true;
                    let again = scroll_child_into_view(page, element).await.unwrap_or(ScrollOutcome::Moved);
                    scroll = scroll.max(again);
                    if again != ScrollOutcome::Skipped {
                        continue;
                    }
                }
            } else {
                let _ = page.scroll_element_into_view(element).await;
            }
        }
        let scattered = input.human() && options.position.is_none();
        let candidate = match (scattered, point["width"].as_f64(), point["height"].as_f64()) {
            (true, Some(width), Some(height)) if width > 0.0 && height > 0.0 => input.aim_in_box(center, width, height),
            _ => center,
        };
        let mut mapped = page.offset_to_page_with_origin(element, candidate).await?;
        if !options.hit_test || options.force {
            if scattered {
                input.mark_aimed(mapped.point);
            }
            return Ok(Some(mapped.point));
        }
        let mut local_point = candidate;
        let mut hit = hit_test(page, element, candidate, &mapped.chain).await?;
        if hit.is_some() && candidate != center {
            let center_mapped = page.offset_to_page_with_origin(element, center).await?;
            if hit_test(page, element, center, &center_mapped.chain).await?.is_none() {
                mapped = center_mapped;
                local_point = center;
                hit = None;
            }
        }
        match hit {
            None => {
                if scattered {
                    input.mark_aimed(mapped.point);
                }
                let frame_moved = match scroll {
                    ScrollOutcome::Skipped => false,
                    ScrollOutcome::Called => before_origin.is_none_or(|b| (b.x - mapped.origin.x).hypot(b.y - mapped.origin.y) >= 0.5),
                    ScrollOutcome::Moved => true,
                };
                if frame_moved {
                    let wait = deadline
                        .saturating_duration_since(Instant::now())
                        .clamp(Duration::from_millis(250), HIT_SYNC_WAIT);
                    input.expect_frame(element.clone(), name, mapped.point, local_point, wait);
                } else {
                    input.expect_hit_target(element.clone(), name, mapped.point, local_point);
                }
                return Ok(Some(mapped.point));
            }
            Some(cover) => {
                // prepare's "stable" check can pass while the element is still animating: it samples two frames
                // once, and a missed frame (a throttled or occluded window) reads as no movement. So a cover over
                // an element that moved since the last check is retried while it settles, up to MOVE_WAIT.
                let now_box = [center.x, center.y, point["width"].as_f64().unwrap_or(0.0), point["height"].as_f64().unwrap_or(0.0)];
                let moving = moved(last_box, now_box);
                last_box = Some(now_box);
                if !moving || Instant::now() >= move_deadline {
                    hit_attempts += 1;
                }
                if hit_attempts >= HIT_RETRIES || Instant::now() >= deadline {
                    return Err(Prepare::Failed(covered_error(&name, &cover, mapped.point, moving)));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ScrollOutcome {
    /// Already fully in view; `scrollIntoView` was not called.
    Skipped,
    /// `scrollIntoView` ran without shifting the element inside its own frame (an ancestor may have scrolled).
    Called,
    /// The element shifted inside its own frame (or an older helper did not report an outcome).
    Moved,
}

async fn scroll_child_into_view(page: &Arc<TabPage>, element: &Element) -> Result<ScrollOutcome> {
    let result = page.call_element(element, "scrollIntoView", vec![], false).await?;
    Ok(match &result {
        Value::Bool(false) => ScrollOutcome::Skipped,
        Value::String(s) if s == "called" => ScrollOutcome::Called,
        _ => ScrollOutcome::Moved,
    })
}

pub(crate) fn covered_error(name: &str, cover: &str, at: Point, moving: bool) -> anyhow::Error {
    let animating = if moving { " (it is still moving: it is animating)" } else { "" };
    target::miss(format!(
        "Can't reach {name}: {cover} is on top of it at ({:.0}, {:.0}){animating}. Close or dismiss what covers it (for example press Escape, or click its close button), scroll, or pass force: true to send the input anyway.",
        at.x, at.y
    ))
}

/// Whether the element's box (center x, y, width, height) changed since the previous covered check.
fn moved(last: Option<[f64; 4]>, now: [f64; 4]) -> bool {
    last.is_some_and(|last| last.iter().zip(now).any(|(a, b)| (a - b).abs() >= 0.5))
}

pub(crate) async fn hit_test(page: &Arc<TabPage>, element: &Element, local: Point, chain: &[(Element, Point)]) -> Result<Option<String>> {
    let result = page.call_element(element, "hitTest", vec![v(local.x), v(local.y)], true).await?;
    match result.as_str() {
        Some("done") => {}
        Some("notconnected") => bail!("The element's document changed while checking it"),
        Some(cover) => return Ok(Some(cover.to_string())),
        None => {}
    }
    // An overlay in a parent document can cover the whole iframe.
    for (owner, point) in chain {
        let result = page.call_element(owner, "hitTest", vec![v(point.x), v(point.y)], true).await?;
        match result.as_str() {
            Some("done") | None => {}
            Some("notconnected") => bail!("The element's document changed while checking it"),
            Some(cover) => return Ok(Some(cover.to_string())),
        }
    }
    Ok(None)
}

/// Scrolls an element into view; with human input, the page (or a clipping nested scroller) first scrolls toward it in
/// wheel flicks, then `scroll_element_into_view` confirms visibility (via `IntersectionObserver` on foreground tabs,
/// falling back to the synchronous check when hidden or timed out).
pub async fn scroll_into_view(page: &Arc<TabPage>, input: &mut Input<'_>, element: &Element) -> Result<()> {
    if input.human() && element.frame == page.main_frame() {
        human_scroll(page, input, element).await?;
    }
    page.scroll_element_into_view(element).await
}

async fn human_scroll(page: &Arc<TabPage>, input: &mut Input<'_>, element: &Element) -> Result<()> {
    let viewport = page.call_value(&element.frame, "viewport", vec![], false).await?;
    let (width, height) = (viewport["width"].as_f64().unwrap_or(0.0), viewport["height"].as_f64().unwrap_or(0.0));
    if width <= 0.0 || height <= 0.0 {
        return Ok(());
    }
    let goal = height * human::random(0.35, 0.5);
    let read_rect = || async {
        let rect = page.call_element(element, "rect", vec![], false).await.ok()?;
        let x = rect["x"].as_f64()?;
        let y = rect["y"].as_f64()?;
        let h = rect["height"].as_f64()?;
        Some((x, y, y + h))
    };
    let read_info = |pointer: Option<Point>| async move {
        let preferred = pointer.map(|p| json!({ "x": p.x, "y": p.y })).unwrap_or(Value::Null);
        let anchor = json!([human::random(0.35, 0.65), human::random(0.35, 0.65)]);
        page.call_element(element, "scrollChain", vec![v(true), v(preferred), v(anchor)], false).await.ok()
    };
    let read_scroll = || page.call_value(&element.frame, "scrollState", vec![v(Value::Null)], false);
    let read_chain = || page.call_element(element, "scrollChain", vec![], false);

    let mut info = read_info(input.pointer()).await;
    if info.as_ref().and_then(|val| val["visible"].as_bool()) == Some(true) {
        return Ok(());
    }
    let Some(mut elem_rect) = read_rect().await else { return Ok(()) };
    let mut page_pointer: Option<Point> = None;
    let mut scrolled_nested = false;

    for _ in 0..12 {
        let scroller = info.as_ref().and_then(|val| crate::scrolling::NestedScroller::from_value(&val["scroller"]));
        if let Some(sc) = scroller
            && let Some(vis) = sc.visible_box
        {
            // Defer straight to native `scrollIntoView` when the visible nested scroller has no verified wheel point
            // (for example, covered by a scrollable overlay).
            let Some(at) = sc.point else {
                break;
            };
            let cap = human::random(450.0, 900.0);
            let step_x = if sc.dx.abs() < 1.0 { 0.0 } else { sc.dx.signum() * sc.dx.abs().min(cap) };
            let step_y = if sc.dy.abs() < 1.0 { 0.0 } else { sc.dy.signum() * sc.dy.abs().min(cap) };
            if step_x == 0.0 && step_y == 0.0 {
                break;
            }
            let chain_start = info.clone();
            let slow = match input.pointer() {
                Some(p) if vis.contains_inside(p) && p.x.round() == at.x && p.y.round() == at.y => {
                    input.wheel_timed_at(at, step_x, step_y).await?
                }
                _ => {
                    input.mark_aimed(at);
                    input.wheel_timed(at, step_x, step_y).await?
                }
            };
            scrolled_nested = true;
            let settle_began = Instant::now();
            if let Some(ref start) = chain_start {
                let patience = if slow || sc.hidden {
                    crate::scrolling::Patience::HIDDEN
                } else {
                    crate::scrolling::Patience::VISIBLE
                };
                let _ = crate::scrolling::settle_scroll(&read_chain, start, None, patience).await;
            }
            info = read_info(input.pointer()).await;
            if info.as_ref().and_then(|val| val["visible"].as_bool()) == Some(true) {
                break;
            }
            let Some(next_rect) = read_rect().await else { break };
            if (next_rect.0 - elem_rect.0).abs() < 1.0 && (next_rect.1 - elem_rect.1).abs() < 1.0 {
                break;
            }
            elem_rect = next_rect;
            // Once a throttled tab's flick has landed, let `scroll_element_into_view` finish the jump instead of
            // queueing more ~1 Hz flicks.
            if slow {
                break;
            }
            human::sleep_ms(human::random(90.0, 240.0) - settle_began.elapsed().as_secs_f64() * 1000.0).await;
            continue;
        }

        // Scroll the page toward an offscreen clipping scroller when one exists, otherwise toward the element itself.
        let (top, bottom) = match scroller {
            Some(sc) => (sc.rect.y, sc.rect.y + sc.rect.height),
            None => (elem_rect.1, elem_rect.2),
        };
        let delta = (top + bottom) / 2.0 - goal;
        if (top >= 0.0 && bottom <= height) || delta.abs() <= 2.0 {
            break;
        }
        let pointer = match page_pointer {
            Some(p) => p,
            None if scrolled_nested => crate::scrolling::page_scroll_point(page, &element.frame, input).await?,
            None => match input.pointer() {
                Some(p) => p,
                None => {
                    let rest = Point { x: width * human::random(0.35, 0.65), y: height * human::random(0.35, 0.65) };
                    input.move_to(rest, 1).await?
                }
            },
        };
        page_pointer = Some(pointer);
        let amount = delta.signum() * delta.abs().min(human::random(450.0, 900.0));
        let start = read_scroll().await.ok();
        let room = start.as_ref().is_some_and(|s| crate::scrolling::has_room(s, 0.0, amount));
        let chain_start = if room { None } else { info.clone() };
        let slow = input.wheel_timed(pointer, 0.0, amount).await?;
        let settle_began = Instant::now();
        // Chromium can ack `mouseWheel` a full compositor tick before committing the scroll offset, so wait for the
        // sent flick to settle before `scroll_element_into_view` or a click reads coordinates.
        if let Some(ref start) = start
            && room
        {
            let patience = crate::scrolling::Patience::for_wheel(start, slow);
            let _ = crate::scrolling::settle_scroll(&read_scroll, start, crate::scrolling::goal(start, 0.0, amount), patience).await;
        } else if slow && let Some(ref chain_start) = chain_start {
            let _ = crate::scrolling::settle_scroll(&read_chain, chain_start, None, crate::scrolling::Patience::HIDDEN).await;
        }
        info = read_info(input.pointer()).await;
        if info.as_ref().and_then(|val| val["visible"].as_bool()) == Some(true) {
            break;
        }
        let Some(next_rect) = read_rect().await else { break };
        if (next_rect.1 - elem_rect.1).abs() < 1.0 {
            break;
        }
        elem_rect = next_rect;
        // Once a throttled tab's flick has landed, let `scroll_element_into_view` finish the jump instead of
        // queueing more ~1 Hz flicks.
        if slow {
            break;
        }
        let next_has_scroller = info
            .as_ref()
            .and_then(|val| crate::scrolling::NestedScroller::from_value(&val["scroller"]))
            .is_some();
        if !next_has_scroller && elem_rect.1 >= 0.0 && elem_rect.2 <= height {
            break;
        }
        human::sleep_ms(human::random(90.0, 240.0) - settle_began.elapsed().as_secs_f64() * 1000.0).await;
    }
    Ok(())
}

/// What `click` presses, where, and how.
pub(crate) struct ClickPlan {
    pub spec: Option<Spec>,
    pub point: Option<Point>,
    pub button: String,
    pub count: i64,
    pub hold: Option<u64>,
    pub modifiers: Vec<String>,
    pub options: PointerOptions,
}

/// Clicks as `plan` says. Another extension's popup (an autofill menu) can take the debugger while browse finds the
/// element or moves the pointer, which human-like input makes slower; browse is attached again then, and as long as
/// nothing was pressed yet the page hasn't seen the click, so it goes once more.
pub(crate) async fn click(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, out: &mut Map<String, Value>, plan: &ClickPlan) -> Result<()> {
    let attachment = page.attachment();
    let error = match click_once(page, tab_state, input, out, plan).await {
        Err(error) if !input.pressed() && !input.dispatched() => error,
        result => return result,
    };
    let retry = match &plan.spec {
        Some(spec) => target::retry_after_interrupt(page, tab_state, spec, &error, attachment).await,
        None => target::is_input_interrupt(&error),
    };
    if !retry {
        return Err(error);
    }
    // Lets go of modifiers the first try held, so the second presses them afresh.
    input.reset().await;
    let result = click_once(page, tab_state, input, out, plan).await;
    match result {
        Err(error)
            if !input.pressed()
                && !input.dispatched()
                && target::is_input_interrupt(&error)
                && (page.attachment() != attachment || crate::page::is_reattached_interrupt(&error)) =>
        {
            let what = plan.spec.as_ref().map(Spec::label).unwrap_or_else(|| "the point".into());
            Err(anyhow!(
                "Another extension's popup (an autofill menu, for example) took over the page while browse was about to click {what}, and browse still couldn't click after trying once more, so nothing was clicked. Press Escape (without a ref or selector) to dismiss an unwanted popup, or call snapshot again for fresh refs, then retry. ({error})"
            ))
        }
        result => result,
    }
}

async fn click_once(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, out: &mut Map<String, Value>, plan: &ClickPlan) -> Result<()> {
    let (label, at) = match (&plan.spec, plan.point) {
        (Some(spec), _) => {
            let (resolved, at) = locate(page, tab_state, input, spec, plan.options).await?;
            (Some(crate::tools::target_label(spec, &resolved.label)), at)
        }
        (None, Some(point)) => {
            if let Some((width, height)) = input.viewport_size().await
                && (point.x < 0.0 || point.y < 0.0 || point.x > width || point.y > height)
            {
                bail!("x/y ({}, {}) is outside the viewport ({width}×{height} CSS pixels); x/y are viewport coordinates. Scroll first, or click a ref", point.x, point.y);
            }
            (None, point)
        }
        (None, None) => bail!("click needs a ref, a selector, or x and y"),
    };
    let held = with_modifiers(input, &plan.modifiers).await?;
    let clicked = match plan.hold {
        Some(ms) => input.hold(at, &plan.button, ms).await,
        None => input.click(at, &plan.button, plan.count).await,
    };
    // A dialog that opened before the press (on mouseenter, say) stopped the click.
    if let Some(label) = label.filter(|_| input.pressed()) {
        out.insert("clicked".into(), label);
    }
    finish_click(clicked, input, &held).await
}

/// Presses modifier keys for the duration of a pointer action.
pub async fn with_modifiers(input: &mut Input<'_>, modifiers: &[String]) -> Result<Vec<crate::input::KeyDef>> {
    let mut held = Vec::new();
    for name in modifiers {
        let name = match name.as_str() {
            "ControlOrMeta" => if input.mac() { "Meta" } else { "Control" },
            other => other,
        };
        let def = crate::input::key_definition(name).filter(|_| crate::input::modifier_flag(name) != browse_core::Modifiers::NONE).ok_or_else(|| anyhow!("Unknown modifier {name:?}; use Shift, Control, Alt, Meta or ControlOrMeta"))?;
        input.key_down(&def).await?;
        held.push(def);
    }
    Ok(held)
}

pub async fn release_modifiers(input: &mut Input<'_>, held: &[crate::input::KeyDef]) -> Result<()> {
    for def in held.iter().rev() {
        input.key_up(def).await?;
    }
    Ok(())
}

/// Inspects an editable field for human `fill` without calling `selectText()` first, returning its fill state and
/// whether it currently holds content that needs `ControlOrMeta+a`. Returns `None` when the caller should fall back
/// to the standard `fill` helper (for example, to report its exact validation error).
async fn inspect_human_fill(page: &TabPage, element: &Element, text: &str) -> Option<(String, bool)> {
    const DECLARATION: &str = r#"function (element, value) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected) return { state: "error:notconnected", nonEmpty: false };
        const tag = target.nodeName.toLowerCase();
        if (tag === "input") {
            const type = typeof target.type === "string" ? target.type.toLowerCase() : "";
            if (["color", "date", "time", "datetime-local", "month", "range", "week"].includes(type)) {
                return { state: "needsvalue", nonEmpty: false };
            }
            if (!["", "email", "number", "password", "search", "tel", "text", "url"].includes(type)) {
                return null;
            }
            if (type === "number" && isNaN(Number(String(value).trim()))) {
                return null;
            }
            const nonEmpty = (typeof target.value === "string" && target.value.length > 0) || !!(target.validity && target.validity.badInput);
            return { state: "needsinput", nonEmpty };
        }
        if (tag === "textarea") {
            return { state: "needsinput", nonEmpty: typeof target.value === "string" && target.value.length > 0 };
        }
        if (target.isContentEditable) {
            return { state: "needsinput", nonEmpty: (target.textContent || "").length > 0 || target.children.length > 0 };
        }
        return null;
    }"#;
    let args = [browse_core::Arg::Ref(element.handle.clone()), browse_core::Arg::Json(json!(text))];
    let info = page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true).await.ok()?;
    let state = info.get("state")?.as_str()?.to_string();
    let non_empty = info.get("nonEmpty").and_then(Value::as_bool).unwrap_or(false);
    Some((state, non_empty))
}

/// Whether a focused editable field's selection covers its full value after `ControlOrMeta+a`.
async fn is_all_selected(page: &TabPage, element: &Element) -> bool {
    const DECLARATION: &str = r#"function (element) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected) return false;
        if (target instanceof HTMLInputElement || target instanceof HTMLTextAreaElement) {
            try {
                if (target.selectionStart === null || target.selectionEnd === null) {
                    // email and number inputs expose null selectionStart/End per the HTML spec, so selection cannot be
                    // verified (a keydown handler may have called preventDefault()); fall back to selectText().
                    return false;
                }
                return target.selectionStart === 0 && target.selectionEnd === target.value.length;
            } catch {
                return false;
            }
        }
        if (target.isContentEditable) {
            const doc = target.ownerDocument;
            const sel = doc && doc.getSelection();
            if (!sel || sel.rangeCount !== 1 || sel.isCollapsed) return false;
            try {
                const range = sel.getRangeAt(0);
                const full = doc.createRange();
                full.selectNodeContents(target);
                return range.compareBoundaryPoints(Range.START_TO_START, full) <= 0
                    && range.compareBoundaryPoints(Range.END_TO_END, full) >= 0;
            } catch {
                return false;
            }
        }
        return false;
    }"#;
    let args = [browse_core::Arg::Ref(element.handle.clone())];
    page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true)
        .await
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Prepare a field for replacement. CodeMirror can discard a DOM selection while its iframe lacks browser focus.
pub async fn prepare_fill(page: &TabPage, input: &mut Input<'_>, element: &Element, point: Option<Point>, kind: &str, text: &str) -> Result<Value> {
    let frame_editor = kind == "contenteditable" && element.frame != page.main_frame();
    let focused = || page.call_element(element, "isFocused", vec![v(true)], false);
    if frame_editor && let Some(at) = point && focused().await?.as_bool() != Some(true) {
        // Click only at a hit-tested point, then give the child process a moment to observe focus.
        input.click(at, "left", 1).await?;
        let deadline = Instant::now() + Duration::from_millis(300);
        while focused().await?.as_bool() != Some(true) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    // `fill` only selects text for keyboard-typed kinds; for date/time/color/range/etc. ("other") it assigns
    // `input.value` and dispatches `input`/`change` before returning `"done"`. Pass `selectOnly = true` on drivers
    // that inject this relay's own `helpers.js` (`native_keyboard()`) so an input that flips type between `kind` and
    // `fill` returns `"needsvalue"` instead of mutating inside a retryable call; older Firefox add-ons may ignore the
    // third argument, so fail closed there.
    let mut dom_mutating = !matches!(kind, "text-input" | "number" | "textarea" | "contenteditable")
        || !page.driver().native_keyboard();
    // With human input on native-keyboard drivers, select existing content via ControlOrMeta+a and keep
    // `selectText()` only as a fallback when the shortcut did not select the whole field. Child-frame
    // contenteditable editors keep the path below so virtualized editors retain their full-document selection.
    if input.human() && !dom_mutating && !frame_editor {
        match inspect_human_fill(page, element, text).await {
            Some((state, _)) if state == "error:notconnected" => return Ok(json!("error:notconnected")),
            Some((state, _)) if state == "needsvalue" => dom_mutating = true,
            Some((state, non_empty)) if state == "needsinput" => {
                let mut is_focused = page.call_element(element, "isFocused", vec![], false).await?.as_bool() == Some(true);
                if !is_focused {
                    let res = page.call_element(element, "focusForTyping", vec![], true).await?;
                    if res.as_str() == Some("error:notconnected") {
                        return Ok(json!("error:notconnected"));
                    }
                    is_focused = page.call_element(element, "isFocused", vec![], false).await?.as_bool() == Some(true);
                }
                if non_empty && is_focused {
                    input.press("ControlOrMeta+a").await?;
                    if !is_all_selected(page, element).await {
                        let res = page.call_element(element, "selectText", vec![], true).await?;
                        if res.as_str() == Some("error:notconnected") {
                            return Ok(json!("error:notconnected"));
                        }
                    }
                }
                return Ok(json!("needsinput"));
            }
            _ => {}
        }
    }
    if input.human()
        && page.driver().native_keyboard()
        && dom_mutating
        && let Some(state) = crate::fill_controls::try_fill(page, input, element, point, text).await?
    {
        return Ok(state);
    }
    let mut filled = if dom_mutating {
        page.call_element(element, "fill", vec![v(text)], true).await
    } else {
        page.call_element(element, "fill", vec![v(text), v(true)], true).await
    };
    if !dom_mutating && matches!(&filled, Ok(state) if state.as_str() == Some("needsvalue")) {
        dom_mutating = true;
        filled = page.call_element(element, "fill", vec![v(text)], true).await;
    }
    if matches!(&filled, Ok(state) if state.as_str() == Some("done"))
        || (dom_mutating && filled.as_ref().is_err_and(crate::input::may_have_run))
    {
        input.mark_dispatched();
    }
    let state = filled?;
    // Let virtualized editors select their whole document. The DOM range covers pages that cancel the shortcut.
    if frame_editor && state == "needsinput" && focused().await?.as_bool() == Some(true) {
        input.press("ControlOrMeta+a").await?;
    }
    Ok(state)
}

/// Waits until the element is visible, enabled and editable.
pub async fn wait_editable(page: &Arc<TabPage>, resolved: &Resolved, deadline: Instant, force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    let timeout = deadline.saturating_duration_since(Instant::now());
    loop {
        let state = page.call_element(&resolved.element, "checkStates", vec![v(["visible", "enabled", "editable"])], true).await?;
        match state.as_str().unwrap_or("ok") {
            "ok" => return Ok(()),
            "notconnected" => return Err(target::miss(format!("{} was removed from the page; take a new snapshot", resolved.label))),
            missing => {
                if Instant::now() >= deadline {
                    let reason = match missing {
                        "visible" => "is not visible",
                        "enabled" => "is disabled",
                        "editable" => "is read-only",
                        other => other,
                    };
                    return Err(target::miss(format!("{} {reason}; waited {} ms", if resolved.label.is_empty() { "the field" } else { &resolved.label }, timeout.as_millis())));
                }
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// One end of a drag after locating it: the label to report (for a ref or selector) and the page point.
pub(crate) struct DragEnd {
    pub label: Option<Value>,
    pub at: Point,
}

/// Finds both ends of a drag. Finding `to` scrolls it into view, which can move `from` away from the point found
/// for it, and a press there would pick up whatever scrolled under it (#773). So when `from` moved, it is scrolled
/// back into view as little as possible and both ends are found again; when finding `to` then moves `from` once
/// more, the two don't fit on screen together and the drag fails rather than pressing something else.
pub(crate) async fn drag_ends(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, from: (Option<&Spec>, Option<Point>), to: (Option<&Spec>, Option<Point>), options: PointerOptions) -> Result<(DragEnd, DragEnd)> {
    let to_options = PointerOptions { hit_test: false, ..options };
    let (Some(from_spec), Some(to_spec)) = (from.0, to.0) else {
        // A point stays where it is, so finding the one element can't move the other end.
        let from_end = locate_end(page, tab_state, input, from, options, "from").await?;
        let to_end = locate_end(page, tab_state, input, to, to_options, "to").await?;
        return Ok((from_end, to_end));
    };
    let mut retried = false;
    loop {
        let (source, from_at) = locate(page, tab_state, input, from_spec, options).await?;
        // Hold the source's pending hit-test expectation across destination lookup so scrolling `to` into view
        // (`human_scroll` -> `wheel_timed` -> `move_to`) cannot consume it before `Input::drag` approaches `from`.
        let source_target = input.take_expected_target();
        let before = page_box(page, &source).await;
        let (target, to_at) = locate(page, tab_state, input, to_spec, to_options).await?;
        if !box_moved(before, page_box(page, &source).await) {
            input.restore_expected_target(source_target);
            let end = |spec: &Spec, resolved: &Resolved, at| DragEnd { label: Some(crate::tools::target_label(spec, &resolved.label)), at };
            return Ok((end(from_spec, &source, from_at), end(to_spec, &target, to_at)));
        }
        if retried {
            return Err(target::miss(format!(
                "Can't drag {} onto {}: they don't fit on screen together, and scrolling to one moves the other out of view, so nothing was dragged. Make the viewport taller (emulate with viewport), zoom out, or drag in shorter steps.",
                describe(&source, from_spec),
                describe(&target, to_spec)
            )));
        }
        // Back to `from` with as little scrolling as possible, so `to` stays on screen when both fit.
        let _ = page.call_element(&source.element, "scrollIntoViewNearest", vec![], false).await;
        retried = true;
    }
}

/// One end of a drag given as a ref or selector (found and labelled) or as a point (used as is).
async fn locate_end(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, end: (Option<&Spec>, Option<Point>), options: PointerOptions, name: &str) -> Result<DragEnd> {
    match end {
        (Some(spec), _) => {
            let (resolved, at) = locate(page, tab_state, input, spec, options).await?;
            Ok(DragEnd { label: Some(crate::tools::target_label(spec, &resolved.label)), at })
        }
        (None, Some(at)) => Ok(DragEnd { label: None, at }),
        (None, None) => bail!("drag needs {name}: a ref, a selector, or x and y"),
    }
}

/// The element's box (x, y, width, height) in page coordinates, through its iframes; None when it can't be read (it
/// detached), which counts as moved.
async fn page_box(page: &Arc<TabPage>, resolved: &Resolved) -> Option<[f64; 4]> {
    let rect = page.call_element(&resolved.element, "rect", vec![], false).await.ok()?;
    let local = Point { x: rect["x"].as_f64()?, y: rect["y"].as_f64()? };
    let (corner, _) = page.offset_to_page(&resolved.element, local).await.ok()?;
    Some([corner.x, corner.y, rect["width"].as_f64()?, rect["height"].as_f64()?])
}

fn box_moved(before: Option<[f64; 4]>, now: Option<[f64; 4]>) -> bool {
    match (before, now) {
        (Some(before), Some(now)) => moved(Some(before), now),
        _ => true,
    }
}

pub fn point_arg(args: &Value) -> Option<Point> {
    Some(Point { x: args.get("x")?.as_f64()?, y: args.get("y")?.as_f64()? })
}

/// The Labs feature `hold` on click belongs to (`browse_relay::settings::LAB_ARGS`).
pub(crate) const HOLD_LAB: &str = browse_core::features_gen::LAB_HOLD;
/// Longest press `hold` takes, in milliseconds.
pub(crate) const MAX_HOLD_MS: u64 = 30_000;
const HOLD_OFF: &str = "Press and hold is a browse Labs feature and it's off in this browser. The user can turn on \"Press and hold\" under labs on the browse extension's options page.";

/// click's `hold`: milliseconds to keep the button down, refused while its Labs feature is off. `delay` is
/// Playwright's click delay from execute scripts: a soft hold, used only for a single click with the lab on (rounded
/// and capped), and otherwise ignored as it always was.
pub(crate) async fn hold_arg(ctx: &browse_core::ToolContext, args: &Value, count: i64) -> Result<Option<u64>> {
    let hold = match args.get("hold") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().filter(|ms| (1..=MAX_HOLD_MS).contains(ms)) {
            Some(ms) => Some(ms),
            None => bail!("hold must be a whole number of milliseconds from 1 to {MAX_HOLD_MS}"),
        },
    };
    if let Some(hold) = hold {
        if count > 1 {
            bail!("hold presses once: leave out clickCount");
        }
        if !ctx.browser.lab_enabled(browse_core::require_tab(args)?, HOLD_LAB).await {
            bail!("{HOLD_OFF}");
        }
        return Ok(Some(hold));
    }
    let delay = args.get("delay").and_then(Value::as_f64).filter(|ms| ms.is_finite()).map(|ms| ms.round().min(MAX_HOLD_MS as f64));
    match delay {
        Some(ms) if ms >= 1.0 && count == 1 => {
            let Ok(tab) = browse_core::require_tab(args) else { return Ok(None) };
            Ok(ctx.browser.lab_enabled(tab, HOLD_LAB).await.then_some(ms as u64))
        }
        _ => Ok(None),
    }
}

/// The Labs feature `shiftEnter` on type belongs to (`browse_relay::settings::LAB_ARGS`).
pub(crate) const SHIFT_ENTER_LAB: &str = browse_core::features_gen::LAB_SHIFT_ENTER;
const SHIFT_ENTER_OFF: &str = "shiftEnter on type is a browse Labs feature and it's off in this browser. The user can turn on \"Shift+Enter for new lines\" under labs on the browse extension's options page. Until then, type each line and press \"Shift+Enter\" between them.";

/// type's `shiftEnter`: newlines become Shift+Enter instead of Enter, refused while its Labs feature is off.
pub(crate) async fn shift_enter_arg(ctx: &browse_core::ToolContext, args: &Value) -> Result<bool> {
    match args.get("shiftEnter") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) if ctx.browser.lab_enabled(browse_core::require_tab(args)?, SHIFT_ENTER_LAB).await => Ok(true),
        Some(Value::Bool(true)) => bail!("{SHIFT_ENTER_OFF}"),
        Some(_) => bail!("shiftEnter must be true or false"),
    }
}

/// The Labs feature `frame` on the input tools belongs to (`browse_relay::settings::LAB_ARGS`).
pub(crate) const FRAME_LAB: &str = browse_core::features_gen::LAB_INPUT_FRAME;
/// The input tools that take `frame` with that lab on.
const FRAME_TOOLS: [&str; 6] = ["click", "fill", "type", "press", "select", "hover"];
const FRAME_OFF: &str = "frame on input tools is a browse Labs feature and it's off in this browser. The user can turn on \"Iframe option for input tools\" under labs on the browse extension's options page. Until then, chain the selector instead: `iframe[title=\"Pay\"] >> frame >> role=button[name=\"Pay\"]`, or use a ref from snapshot.";

/// An input tool's `frame` (the selector of an <iframe>, as eval takes it), refused while its Labs feature is off:
/// its selectors (each field's, for fill) become `<frame> >> frame >> <selector>`, so they resolve inside that iframe
/// exactly as a chained selector does. Refs already know their iframe, so they don't take it.
pub(crate) async fn frame_arg(ctx: &browse_core::ToolContext, tool: &str, mut args: Value) -> Result<Value> {
    if !FRAME_TOOLS.contains(&tool) {
        return Ok(args);
    }
    let frame = match args.get("frame") {
        None | Some(Value::Null) => return Ok(args),
        Some(Value::String(frame)) if !frame.trim().is_empty() => frame.trim().to_string(),
        Some(_) => bail!("frame must be the selector of an <iframe>, like iframe[title=\"Pay\"]"),
    };
    if !ctx.browser.lab_enabled(browse_core::require_tab(&args)?, FRAME_LAB).await {
        bail!("{FRAME_OFF}");
    }
    let scope = |target: &mut Value| -> bool {
        let Some(selector) = target.get("selector").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else { return false };
        let has_ref = target.get("ref").and_then(Value::as_str).is_some_and(|r| !r.trim().is_empty());
        if has_ref {
            return false;
        }
        let chained = format!("{frame} >> frame >> {selector}");
        target["selector"] = Value::String(chained);
        true
    };
    if let Some(fields) = args.get_mut("fields").and_then(Value::as_array_mut) {
        let scoped = fields.iter_mut().map(scope).filter(|&done| done).count();
        if scoped == 0 {
            bail!("frame applies to the fields' selectors, and no field has a selector (refs already know their iframe)");
        }
    } else if args.get("ref").and_then(Value::as_str).is_some_and(|r| !r.trim().is_empty()) {
        bail!("a ref already knows its iframe: leave out frame, or pass frame with a selector instead of the ref");
    } else if !scope(&mut args) {
        bail!("frame goes with selector: pass the selector of the element inside the iframe");
    }
    if let Some(map) = args.as_object_mut() {
        map.remove("frame");
    }
    Ok(args)
}

/// Time `type` and `press` spend on their keys, on top of their timeout: human-like typing runs at about ten keys a
/// second (a background tab no faster), and `delay` adds to every key. Without it a long text outlasted the limit
/// meant for a browser that stopped answering and was left half typed.
pub(crate) fn keys_ms(tool: &str, args: &Value) -> u64 {
    const PER_KEY_MS: u64 = 250;
    let flag = |key: &str| args.get(key).and_then(Value::as_bool).unwrap_or(false);
    let keys = match tool {
        "type" if flag("insert") => 0,
        "type" => args.get("text").and_then(Value::as_str).map_or(0, |t| t.chars().count() as u64),
        "press" => {
            let keys = match args.get("key") {
                Some(Value::Array(keys)) => keys.len() as u64,
                _ => 1,
            };
            keys * args.get("count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 100)
        }
        _ => return 0,
    } + u64::from(tool == "type" && flag("submit"));
    let delay = if tool == "type" { args.get("delay").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 2_000.0) as u64 } else { 0 };
    keys.saturating_mul(PER_KEY_MS + delay)
}

/// Finishes a pointer click and its modifier release, guarding both behind post-dispatch uncertainty.
pub(crate) async fn finish_click(clicked: Result<()>, input: &mut Input<'_>, held: &[crate::input::KeyDef]) -> Result<()> {
    match input.delivery(clicked, browse_core::SideEffect::Click) {
        browse_core::Delivery::Uncertain { err, .. }
            if input.pressed()
                && !input.released()
                && (crate::navigation::is_protected_ui_error(&err) || crate::input::lost_contact(&err)) =>
        {
            if crate::navigation::is_protected_ui_error(&err) || crate::page::is_reattached_interrupt(&err) {
                bail!(
                    "The mouse press may have gone out, but another extension's popup (an autofill menu or passkey prompt, maybe) took over before browse could release it, so the click didn't finish. A page that acts on the press alone may already have reacted. Press Escape (without a ref or selector) to dismiss an unwanted autofill popup, or use the handoff tool if the user needs to complete it, then check the page before clicking again: sending it again could click twice."
                );
            }
            bail!(
                "The mouse press may have gone out, but browse lost contact with the page before it could release it, so the click didn't finish. A page that acts on the press alone may already have reacted. Check the page before clicking again: sending it again could click twice."
            );
        }
        delivery => crate::input::after_dispatch(delivery)?,
    }
    let released = release_modifiers(input, held).await;
    input.finish(released, browse_core::SideEffect::Click)
}

/// Maps a failed `fill` attempt without advising a blind retry once text or an earlier field was dispatched.
pub(crate) fn finish_fill_error(error: anyhow::Error, label: &str, typed: bool, dispatched: bool, any_filled: bool) -> anyhow::Error {
    if typed && crate::page::is_reattached_interrupt(&error) {
        return anyhow!("Typing into {label} was cut off when another extension's UI took the debugger. The text may already be in the field, so browse didn't type it again; check the field before retrying.");
    }
    let delivery: browse_core::Delivery<(), anyhow::Error> = if dispatched || any_filled {
        browse_core::Delivery::Uncertain { err: error, effect: browse_core::SideEffect::Fill }
    } else {
        browse_core::Delivery::NotSent(error)
    };
    crate::input::after_dispatch(delivery).unwrap_err()
}

/// Presses Enter to submit after `fill` or `type`, keeping the whole action's delivery state.
pub(crate) async fn submit_enter(input: &mut Input<'_>, prior_dispatched: bool, prior: browse_core::SideEffect) -> Result<()> {
    let mut phase = input.phase(browse_core::SideEffect::Press);
    let res = phase.press("Enter").await;
    let delivery = match phase.finish_with_prior(res, prior) {
        browse_core::Delivery::NotSent(err) if prior_dispatched => {
            browse_core::Delivery::Uncertain { err, effect: prior }
        }
        other => other,
    };
    crate::input::after_dispatch(delivery)
}

/// Types or inserts text under `budget`, then optionally submits with Enter outside it.
pub(crate) async fn type_and_submit(
    budget: &browse_core::EvictionBudget,
    input: &mut Input<'_>,
    text: &str,
    delay: f64,
    insert: bool,
    submit: bool,
) -> Result<()> {
    let mut phase = input.phase(browse_core::SideEffect::Type);
    let res = {
        let mut scoped = phase.with_eviction(Some(budget));
        scoped.enter_text(text, delay, insert).await
    };
    let typed = phase.phase_dispatched();
    let entered = phase.finish_with_prior(res, browse_core::SideEffect::Click);
    crate::input::after_dispatch(entered)?;
    if submit {
        let prior = if typed { browse_core::SideEffect::Type } else { browse_core::SideEffect::Click };
        let prior_dispatched = input.dispatched();
        submit_enter(input, prior_dispatched, prior).await?;
    }
    Ok(())
}

/// press's keys. A lone untargeted Escape that evicts another extension's popup is spent on it (issue #649): the page
/// doesn't get it, so its own dialog (with the form in it) stays open. Other presses, and an Escape with nothing to
/// evict, reach the page as usual.
pub(crate) struct EscapePress {
    keys: Vec<String>,
    count: u64,
    lone_escape: bool,
    budget: Option<browse_core::EvictionBudget>,
}

impl EscapePress {
    pub(crate) fn new(
        keys: Vec<String>,
        count: u64,
        args: &Value,
        budget: Option<browse_core::EvictionBudget>,
    ) -> Self {
        let lone_escape = count == 1
            && matches!(keys.as_slice(), [key] if key == "Escape" || key == "Esc")
            && Spec::from_args(args).is_none();
        EscapePress { keys, count, lone_escape, budget }
    }

    pub(crate) async fn press(&self, page: &TabPage, input: &mut Input<'_>, out: &mut Map<String, Value>) -> Result<()> {
        if self.lone_escape {
            // Reach the page first so a popup still covering it is evicted here, before any key is sent.
            let _ = page.call_value(&page.main_frame(), "frameInfo", vec![], false).await;
            if self.budget.as_ref().is_some_and(browse_core::EvictionBudget::evicted) {
                out.insert("pressed".into(), json!([]));
                out.insert("dismissed".into(), json!(crate::schemas::PRESS_DISMISSED));
                return Ok(());
            }
        }
        let mut phase = input.phase(browse_core::SideEffect::Press);
        let res = async {
            for _ in 0..self.count {
                for key in &self.keys {
                    phase.press(key).await?;
                }
            }
            Ok(())
        }
        .await;
        let delivery = phase.finish_with_prior(res, browse_core::SideEffect::Click);
        crate::input::after_dispatch(delivery)?;
        out.insert("pressed".into(), json!(self.keys));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{frame_arg, hold_arg, moved};
    use serde_json::json;

    struct NoCdp(tokio::sync::broadcast::Sender<browse_cdp::CdpEvent>);

    #[async_trait::async_trait]
    impl browse_cdp::Cdp for NoCdp {
        async fn send(&self, _: &str, _: serde_json::Value, _: Option<&str>) -> Result<serde_json::Value, browse_cdp::CdpError> {
            Err(browse_cdp::CdpError::Disconnected)
        }
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_cdp::CdpEvent> {
            self.0.subscribe()
        }
    }

    #[tokio::test]
    async fn hold_is_refused_until_its_lab_is_on() {
        let ctx = |labs: bool| browse_core::ToolContext {
            browser: std::sync::Arc::new(
                browse_core::testing::SingleTabBrowser::new(browse_cdp::CdpTabDriver::new(std::sync::Arc::new(NoCdp(tokio::sync::broadcast::channel(1).0))))
                    .with_labs(labs),
            ),
            file_roots: vec![],
        };
        let (off, on) = (ctx(false), ctx(true));
        assert_eq!(hold_arg(&off, &json!({ "tab": 1, "x": 1, "y": 1 }), 1).await.unwrap(), None, "no hold, no lab needed");
        let refused = hold_arg(&off, &json!({ "tab": 1, "hold": 3000 }), 1).await.unwrap_err().to_string();
        assert!(refused.contains("\"Press and hold\" under labs"), "{refused}");
        assert_eq!(hold_arg(&on, &json!({ "tab": 1, "hold": 3000 }), 1).await.unwrap(), Some(3000));
        assert!(hold_arg(&on, &json!({ "tab": 1, "hold": 0 }), 1).await.is_err());
        assert!(hold_arg(&on, &json!({ "tab": 1, "hold": 30001 }), 1).await.is_err());
        assert!(hold_arg(&on, &json!({ "tab": 1, "hold": 3000 }), 2).await.is_err(), "one press only");
        // Playwright's delay from execute: never an error, a hold only for one click with the lab on.
        for (args, count) in [(json!({ "tab": 1, "delay": 50 }), 1), (json!({ "tab": 1, "delay": 50.5 }), 2), (json!({ "tab": 1, "delay": 99999 }), 1)] {
            assert_eq!(hold_arg(&off, &args, count).await.unwrap(), None, "lab off: {args} is ignored as before");
        }
        assert_eq!(hold_arg(&on, &json!({ "tab": 1, "delay": 50.5 }), 1).await.unwrap(), Some(51), "rounded");
        assert_eq!(hold_arg(&on, &json!({ "tab": 1, "delay": 99999 }), 1).await.unwrap(), Some(30_000), "capped");
        assert_eq!(hold_arg(&on, &json!({ "tab": 1, "delay": 3100 }), 2).await.unwrap(), None, "a double click keeps clicking");
        assert_eq!(hold_arg(&on, &json!({ "tab": 1, "delay": 0.2 }), 1).await.unwrap(), None);
    }

    #[tokio::test]
    async fn frame_scopes_selectors_once_its_lab_is_on() {
        let ctx = |labs: bool| browse_core::ToolContext {
            browser: std::sync::Arc::new(
                browse_core::testing::SingleTabBrowser::new(browse_cdp::CdpTabDriver::new(std::sync::Arc::new(NoCdp(tokio::sync::broadcast::channel(1).0))))
                    .with_labs(labs),
            ),
            file_roots: vec![],
        };
        let (off, on) = (ctx(false), ctx(true));
        let plain = json!({ "tab": 1, "selector": ".cm-content", "value": "x" });
        assert_eq!(frame_arg(&off, "fill", plain.clone()).await.unwrap(), plain, "no frame, no lab needed");
        let framed = json!({ "tab": 1, "frame": "iframe[title=\"Cells\"]", "selector": ".cm-content", "value": "x" });
        assert_eq!(frame_arg(&off, "eval", framed.clone()).await.unwrap(), framed, "eval keeps its own frame");
        let refused = frame_arg(&off, "fill", framed.clone()).await.unwrap_err().to_string();
        assert!(refused.contains("\"Iframe option for input tools\" under labs"), "{refused}");
        assert_eq!(
            frame_arg(&on, "fill", framed).await.unwrap(),
            json!({ "tab": 1, "selector": "iframe[title=\"Cells\"] >> frame >> .cm-content", "value": "x" })
        );
        let fields = json!({ "tab": 1, "frame": "iframe", "fields": [{ "selector": "#a", "value": "1" }, { "ref": "e3", "value": "2" }] });
        assert_eq!(
            frame_arg(&on, "fill", fields).await.unwrap(),
            json!({ "tab": 1, "fields": [{ "selector": "iframe >> frame >> #a", "value": "1" }, { "ref": "e3", "value": "2" }] })
        );
        assert!(frame_arg(&on, "click", json!({ "tab": 1, "frame": "iframe", "ref": "e3" })).await.is_err(), "a ref knows its iframe");
        assert!(frame_arg(&on, "click", json!({ "tab": 1, "frame": "iframe", "x": 1, "y": 1 })).await.is_err(), "frame needs a selector");
        assert!(frame_arg(&on, "press", json!({ "tab": 1, "frame": 3, "selector": "#a" })).await.is_err());
    }

    #[test]
    fn moved_needs_a_previous_box_and_a_real_change() {
        assert!(!moved(None, [10.0, 20.0, 5.0, 5.0]));
        assert!(!moved(Some([10.0, 20.0, 5.0, 5.0]), [10.0, 20.2, 5.0, 5.0]));
        assert!(moved(Some([10.0, 20.0, 5.0, 5.0]), [10.0, 26.0, 5.0, 5.0]));
        assert!(moved(Some([10.0, 20.0, 5.0, 5.0]), [10.0, 20.0, 5.0, 9.0]));
    }
}
