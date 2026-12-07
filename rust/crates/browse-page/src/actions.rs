//! Actionability and pointer targeting: wait for the element to be visible, enabled and stable, scroll it into
//! view, pick a point in it, translate that point through iframes to the page, and check that the element (not an
//! overlay) would receive the input there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::human::{self, Point};
use crate::input::Input;
use crate::page::{Arg, Element, TabPage, v};
use crate::state::PageTab;
use crate::target::{self, Resolved, ResolveOptions, Spec};

const RETRY: Duration = Duration::from_millis(100);
/// Covered-element checks retried before failing: enough for a fading toast or a layout shift, not for a modal.
const HIT_RETRIES: usize = 3;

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

/// What a helpers check answers when only Playwright's InjectedScript decides (helpers.js NEEDS_INJECTED).
const NEEDS_INJECTED: &str = "injected";

/// Calls a helpers method that checks natively, without Playwright's 325 KB InjectedScript, and answers
/// NEEDS_INJECTED (itself, or as its `state`) for the few cases only the script decides: then it loads the script
/// and asks again with the "injected" engine, as it always does with `BROWSE_ACTIONS_INJECTED=always`.
pub(crate) async fn call_checked(page: &Arc<TabPage>, element: &Element, method: &str, args: Vec<Arg>) -> Result<Value> {
    if !target::injected_always() {
        let mut native = args.clone();
        native.push(v("native"));
        let value = page.call_element(element, method, native, false).await?;
        if value.as_str() != Some(NEEDS_INJECTED) && value["state"].as_str() != Some(NEEDS_INJECTED) {
            return Ok(value);
        }
    }
    let mut injected = args;
    injected.push(v("injected"));
    page.call_element(element, method, injected, true).await
}

/// "ok", "notconnected", or the first missing state (visible, enabled, editable, stable).
pub(crate) async fn check_states(page: &Arc<TabPage>, element: &Element, states: &[&str]) -> Result<String> {
    Ok(call_checked(page, element, "checkStates", vec![v(states)]).await?.as_str().unwrap_or("ok").to_string())
}

fn position_value(position: Option<Point>) -> Value {
    position.map_or(Value::Null, |p| json!({ "x": p.x, "y": p.y }))
}

fn position_arg(position: Option<Point>) -> Arg {
    v(position_value(position))
}

/// Checks the states, scrolls the element into view and picks its point: one helpers.locate call, or, with human
/// input in the main frame (which first scrolls toward the element in wheel flicks), the separate steps. Returns the
/// state ("ok", "notconnected" or the first missing one) and, when it is "ok", clickPoint's answer.
async fn located(page: &Arc<TabPage>, input: &mut Input<'_>, element: &Element, states: &[&str], position: Option<Point>) -> Result<(String, Value)> {
    if input.human() && element.frame == page.main_frame() {
        let state = if states.is_empty() { "ok".to_string() } else { check_states(page, element, states).await? };
        if state != "ok" {
            return Ok((state, Value::Null));
        }
        scroll_into_view(page, input, element).await?;
        return Ok((state, page.call_element(element, "clickPoint", vec![position_arg(position)], false).await?));
    }
    let options = json!({ "states": states, "scroll": true, "position": position_value(position) });
    let mut answer = call_checked(page, element, "locate", vec![v(options)]).await?;
    Ok((answer["state"].as_str().unwrap_or("ok").to_string(), answer["point"].take()))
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
            Err(Prepare::Detached) => bail!("{} kept re-rendering or detaching from the page; take a new snapshot and retry", describe(&resolved, spec)),
            Err(Prepare::Failed(error)) => return Err(error),
        }
    }
}

fn describe(resolved: &Resolved, spec: &Spec) -> String {
    if resolved.label.is_empty() { spec.label() } else { format!("{} ({})", resolved.label, spec.label()) }
}

/// Waits until the field is visible, enabled and editable, then fails when input at its click point would reach
/// something else: the same "Can't reach" check and message as click, for callers that write to a field without
/// clicking it (fill on text fields). One helpers.locate call checks the states, scrolls the field into view and
/// picks the point; the hit test follows. When the field detaches or re-renders after its states held, it resolves
/// the spec again and checks the new element's point, until the deadline, and returns the element it checked, which
/// is the one to write to. force checks nothing and returns the field.
pub async fn ensure_editable(page: &Arc<TabPage>, tab_state: &PageTab, input: &mut Input<'_>, spec: &Spec, field: Resolved, deadline: Instant, force: bool) -> Result<Resolved> {
    if force {
        return Ok(field);
    }
    let timeout = deadline.saturating_duration_since(Instant::now());
    let mut resolved = field;
    loop {
        let (state, point) = located(page, input, &resolved.element, &["visible", "enabled", "editable"], None).await?;
        match state.as_str() {
            "ok" => {}
            "notconnected" => bail!("{} was removed from the page; take a new snapshot", resolved.label),
            missing => {
                if Instant::now() >= deadline {
                    let reason = match missing {
                        "visible" => "is not visible",
                        "enabled" => "is disabled",
                        "editable" => "is read-only",
                        other => other,
                    };
                    bail!("{} {reason}; waited {} ms", if resolved.label.is_empty() { "the field" } else { &resolved.label }, timeout.as_millis());
                }
                tokio::time::sleep(RETRY).await;
                continue;
            }
        }
        let mut point = Some(point);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
            let options = PointerOptions { timeout: remaining, force: false, position: None, hit_test: true, enabled: true };
            let reached = match point.take() {
                Some(point) => Ok(point),
                None => located(page, input, &resolved.element, &[], None).await.map(|(_, point)| point).map_err(Prepare::from),
            };
            match reached {
                Ok(point) => match reach(page, input, &resolved, deadline, options, false, point).await {
                    Ok(_) => return Ok(resolved),
                    Err(Prepare::Failed(error)) => return Err(error),
                    Err(Prepare::Detached) => {}
                },
                Err(Prepare::Failed(error)) => return Err(error),
                Err(Prepare::Detached) => {}
            }
            if Instant::now() >= deadline {
                bail!("{} kept re-rendering or detaching from the page; take a new snapshot and retry", describe(&resolved, spec));
            }
            tokio::time::sleep(RETRY).await;
            let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100));
            resolved = target::resolve(page, tab_state, spec, ResolveOptions { timeout: remaining, act: true }).await?;
        }
    }
}

async fn prepare(page: &Arc<TabPage>, input: &mut Input<'_>, resolved: &Resolved, deadline: Instant, options: PointerOptions) -> std::result::Result<Point, Prepare> {
    let element = &resolved.element;
    let name = if resolved.label.is_empty() { "the element".to_string() } else { resolved.label.clone() };
    let states: &[&str] = if options.force { &[] } else if options.enabled { &["visible", "enabled", "stable"] } else { &["visible", "stable"] };
    let point = loop {
        let (state, point) = located(page, input, element, states, options.position).await?;
        match state.as_str() {
            "ok" => break point,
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
                    return Err(Prepare::Failed(anyhow!("{name} {reason}; waited {} ms", options.timeout.as_millis())));
                }
                tokio::time::sleep(RETRY).await;
            }
        }
    };
    match reach(page, input, resolved, deadline, options, true, point).await? {
        Some(point) => Ok(point),
        None => Err(Prepare::Failed(anyhow!("{name} has no visible box to click"))),
    }
}

/// Takes the element's point (clickPoint's answer, the element already scrolled into view), translates it to the
/// page and checks that nothing covers it, retrying a fade or a shift until the deadline. Returns None when it has no
/// box to hit-test; wait_for_point says whether to retry that until the deadline or answer at once. No state waits:
/// the states are prepare's job. The hit test is its own call, after the scroll, as layout can move in between.
async fn reach(page: &Arc<TabPage>, input: &mut Input<'_>, resolved: &Resolved, deadline: Instant, options: PointerOptions, wait_for_point: bool, mut point: Value) -> std::result::Result<Option<Point>, Prepare> {
    let element = &resolved.element;
    let name = if resolved.label.is_empty() { "the element".to_string() } else { resolved.label.clone() };
    let mut hit_attempts = 0;
    loop {
        if point.is_null() {
            if !wait_for_point || Instant::now() >= deadline || options.force {
                return Ok(None);
            }
            tokio::time::sleep(RETRY).await;
            scroll_into_view(page, input, element).await?;
            point = page.call_element(element, "clickPoint", vec![position_arg(options.position)], false).await?;
            continue;
        }
        let local = Point { x: point["x"].as_f64().unwrap_or(0.0), y: point["y"].as_f64().unwrap_or(0.0) };
        if !point["inViewport"].as_bool().unwrap_or(true) {
            let _ = page.scroll_element_into_view(element).await;
        }
        let (page_point, chain) = page.offset_to_page(element, local).await?;
        if !options.hit_test || options.force {
            return Ok(Some(page_point));
        }
        match hit_test(page, element, local, &chain).await? {
            None => return Ok(Some(page_point)),
            Some(cover) => {
                hit_attempts += 1;
                if hit_attempts >= HIT_RETRIES || Instant::now() >= deadline {
                    return Err(Prepare::Failed(anyhow!(
                        "Can't reach {name}: {cover} is on top of it at ({:.0}, {:.0}). Close or dismiss what covers it (for example press Escape, or click its close button), scroll, or pass force: true to send the input anyway.",
                        page_point.x,
                        page_point.y
                    )));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        point = page.call_element(element, "clickPoint", vec![position_arg(options.position)], false).await?;
    }
}

async fn hit_test(page: &Arc<TabPage>, element: &Element, local: Point, chain: &[(Element, Point)]) -> Result<Option<String>> {
    let result = call_checked(page, element, "hitTest", vec![v(local.x), v(local.y)]).await?;
    match result.as_str() {
        Some("done") => {}
        Some("notconnected") => bail!("The element's document changed while checking it"),
        Some(cover) => return Ok(Some(cover.to_string())),
        None => {}
    }
    // An overlay in a parent document can cover the whole iframe.
    for (owner, point) in chain {
        let result = call_checked(page, owner, "hitTest", vec![v(point.x), v(point.y)]).await?;
        if let Some(cover) = result.as_str().filter(|r| *r != "done" && *r != "notconnected") {
            return Ok(Some(cover.to_string()));
        }
    }
    Ok(None)
}

/// Scrolls an element into view; with human input, the page first scrolls toward it in wheel flicks.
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
    let measure = || async {
        let rect = page.call_element(element, "rect", vec![], false).await.ok()?;
        let top = rect["y"].as_f64()?;
        let bottom = top + rect["height"].as_f64()?;
        Some(((top + bottom) / 2.0 - goal, top >= 0.0 && bottom <= height))
    };
    let Some(mut at) = measure().await else { return Ok(()) };
    if at.1 {
        return Ok(());
    }
    let pointer = match input.pointer() {
        Some(pointer) => pointer,
        None => {
            let rest = Point { x: width * human::random(0.35, 0.65), y: height * human::random(0.35, 0.65) };
            input.move_to(rest, 1).await?
        }
    };
    for _ in 0..12 {
        if at.0.abs() <= 2.0 {
            break;
        }
        let amount = at.0.signum() * at.0.abs().min(human::random(450.0, 900.0));
        input.wheel(pointer, 0.0, amount).await?;
        let Some(next) = measure().await else { break };
        if (next.0 - at.0).abs() < 1.0 {
            break;
        }
        at = next;
        if at.1 || at.0.abs() <= 2.0 {
            break;
        }
        human::sleep_ms(human::random(90.0, 240.0)).await;
    }
    Ok(())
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

pub fn point_arg(args: &Value) -> Option<Point> {
    Some(Point { x: args.get("x")?.as_f64()?, y: args.get("y")?.as_f64()? })
}
