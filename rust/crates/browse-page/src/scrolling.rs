//! Waiting for a wheel scroll to land. A visible tab scrolls within a frame or two, but a hidden tab gets few frames,
//! so Chrome delivers its wheel late (a second or more) and in bursts. The wait is longer there, and done as soon as
//! the scroller reaches where the wheel should take it, so a late wheel is neither reported early nor sent twice.

use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use serde_json::Value;
use tokio::time::Instant;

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
    const HIDDEN: Patience =
        Patience { idle: Duration::from_millis(3_000), still: Duration::from_millis(1_000), cap: Duration::from_millis(5_000) };

    /// For a wheel in the tab whose `scrollState` is `state`.
    pub(crate) fn for_tab(state: &Value) -> Patience {
        if state["hidden"].as_bool().unwrap_or(false) { Patience::HIDDEN } else { Patience::VISIBLE }
    }
}

/// Once the scroller is here it stops waiting: within 150 ms of still.
const LANDED_STILL: Duration = Duration::from_millis(150);
/// Wheel steps are rounded, so the goal counts as reached this close.
const SLOP: f64 = 2.0;

/// Where a wheel of `dx`/`dy` should take the scroller whose `scrollState` is `start`, clamped to its edges; `None`
/// for a state without a scroll range.
pub(crate) fn goal(start: &Value, dx: f64, dy: f64) -> Option<(f64, f64)> {
    let num = |key: &str| start[key].as_f64();
    let (x, y) = (num("x")?, num("y")?);
    let max_x = (num("width")? - num("clientWidth")?).max(0.0);
    let max_y = (num("height")? - num("clientHeight")?).max(0.0);
    Some(((x + dx).clamp(0.0, max_x.max(x)), (y + dy).clamp(0.0, max_y.max(y))))
}

/// Whether a wheel of `dx`/`dy` has room to move the scroller whose `scrollState` is `start`.
pub(crate) fn has_room(start: &Value, dx: f64, dy: f64) -> bool {
    let num = |key: &str| start[key].as_f64().unwrap_or(0.0);
    if dy > 0.0 {
        num("y") + num("clientHeight") < num("height") - SLOP
    } else if dy < 0.0 {
        num("y") > 0.0
    } else if dx > 0.0 {
        num("x") + num("clientWidth") < num("width") - SLOP
    } else {
        num("x") > 0.0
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
    use serde_json::json;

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
}
