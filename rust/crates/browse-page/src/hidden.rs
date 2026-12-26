//! Input a hidden Firefox tab hands to the page but doesn't act on: it delivers wheel and pointer events without
//! scrolling or moving a range slider. These finish what the browser would have done, only while the document is
//! hidden and only when the input landed and changed nothing.

use anyhow::Result;
use browse_core::DragOutcome;
use serde_json::Value;

use crate::human::Point;
use crate::input::Input;
use crate::page::{Arg, Element, TabPage, v};

/// A wheel at `at`, noting the wheel events `frame` gets so a retry can tell whether it arrived.
pub(crate) async fn wheel(page: &TabPage, input: &mut Input<'_>, frame: &str, at: Point, dx: f64, dy: f64) -> Result<()> {
    let _ = page.call_value(frame, "wheelWatch", vec![], false).await;
    input.wheel(at, dx, dy).await
}

/// After a wheel that moved nothing although there was room: when the page got it, didn't cancel it and is hidden,
/// scrolls what it would have; otherwise (the browser dropped it) sends it again.
pub(crate) async fn retry_wheel(
    page: &TabPage,
    input: &mut Input<'_>,
    frame: &str,
    element: Option<&Element>,
    at: Point,
    dx: f64,
    dy: f64,
) -> Result<()> {
    let target = element.map(|e| Arg::Element(e.clone())).unwrap_or(Arg::Value(Value::Null));
    let args = vec![target, v(at.x), v(at.y), v(dx), v(dy)];
    if matches!(page.call_value(frame, "scrollIgnoredWheel", args, false).await, Ok(Value::Bool(true))) {
        return Ok(());
    }
    input.wheel_direct(at, dx, dy).await
}

/// A pointer drag; when it started on a range slider in a hidden tab and left its value as it was, sets the value
/// the drop point stands for and fires input and change, as the slider would have.
pub(crate) async fn drag(page: &TabPage, input: &mut Input<'_>, from: Point, to: Point, steps: usize) -> Result<DragOutcome> {
    let main = page.main_frame();
    let range = page.call_value(&main, "hiddenRangeAt", vec![v(from.x), v(from.y)], false).await.unwrap_or(Value::Null);
    let outcome = input.drag(from, to, steps).await?;
    if outcome != DragOutcome::Dropped
        && let Some(before) = range["value"].as_str()
    {
        page.call_value(&main, "dragRange", vec![v(from.x), v(from.y), v(to.x), v(to.y), v(before)], false).await?;
    }
    Ok(outcome)
}
