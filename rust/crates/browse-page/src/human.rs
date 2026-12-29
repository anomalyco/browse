//! Human-like pointer and keyboard timing (cli/src/execute/human-input.ts).
//!
//! A naive driver teleports the mouse: one mouseMoved straight to the exact center of the target, then a press and
//! release a few milliseconds apart. Behavioral bot detection scores exactly that. With human input on, every move
//! travels a curved, eased path from the pointer's last position (a cubic Bezier with a perpendicular bow,
//! minimum-jerk velocity, ~60-120 Hz samples, tremor that nudges whole pixels, an occasional overshoot), its
//! duration growing with distance (Fitts' law); presses land a few pixels off center, settle before pressing and
//! hold 60-140 ms; key presses are spaced 30-110 ms; wheel scrolls step in discrete integer notches.

use std::time::{Duration, Instant};

use crate::motor::{self, MotorProfile, Rng};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy)]
struct Aim {
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
}

/// Per-tab pointer and keyboard state.
#[derive(Debug, Default)]
pub struct InputState {
    pub pointer: Option<Point>,
    /// Mouse buttons held, as CDP's `buttons` bitmask.
    pub buttons: i64,
    /// Pressed buttons left behind by a cancelled input future that bypassed `reset()`.
    pub(crate) abandoned_buttons: i64,
    /// Exact modifier keys (including physical `code`, such as `ShiftLeft` or `ShiftRight`) left down or uncertain
    /// by a cancelled, timed-out, or failed release, in press order.
    pub(crate) abandoned_modifiers: Vec<crate::keys::KeyDef>,
    /// Set while a failed or cancelled drag's left button is still abandoned: the pointer moves outside the
    /// viewport before releasing, so it neither drops on the page nor clicks where the drag started.
    pub(crate) drag_start: Option<Point>,
    aim: Option<Aim>,
    pre_aimed: Option<Point>,
    arrived_at: Option<Instant>,
    pressed_at: Option<Instant>,
    last_key_at: Option<Instant>,
    last_key_up_at: Option<Instant>,
    motor: MotorProfile,
    motor_seed: Option<[u8; 32]>,
    session_seed: u64,
    /// Last two `(aimed_point, effective_width)` pairs (oldest first) so resolving both ends of a drag keeps each
    /// endpoint's width instead of letting `to` overwrite `from`.
    target_widths: [Option<(Point, f64)>; 2],
    /// True immediately after `aim_in_box` recorded `target_widths[1]` in frame-local coordinates, so the matching
    /// `mark_aimed` can remap it to page coordinates (or a hit-test fallback center).
    pending_box_aim: bool,
}

/// OPENCODE_BROWSER_HUMAN_INPUT, when set, wins over the extension's setting (0/false/off/no: off).
pub fn override_from_env() -> Option<bool> {
    let value = std::env::var("OPENCODE_BROWSER_HUMAN_INPUT").ok()?;
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Some(!matches!(value.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

// A small xorshift generator: timing jitter needs no cryptographic randomness, and no extra dependency.
fn next_u64() -> u64 {
    use std::cell::Cell;
    thread_local! {
        static STATE: Cell<u64> = Cell::new({
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9e37_79b9);
            (nanos ^ 0x2545_f491_4f6c_dd1d) | 1
        });
    }
    STATE.with(|state| {
        let mut x = state.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state.set(x);
        x
    })
}

pub fn unit() -> f64 {
    (next_u64() >> 11) as f64 / (1u64 << 53) as f64
}

pub fn random(min: f64, max: f64) -> f64 {
    min + unit() * (max - min)
}

/// Normal-ish noise (sum of uniforms).
fn noise(scale: f64) -> f64 {
    (unit() + unit() + unit() - 1.5) * scale
}

/// Points (with the delay before each, in ms) for one human-looking movement from `from` to `to`, excluding `to`.
///
/// Points land on whole CSS pixels: a mouse reports integer coordinates, and a fixed decimal lattice would give
/// every event a telltale `.1`-`.9` fraction that no real pointer produces.
pub fn trajectory(from: Point, to: Point) -> Vec<(Point, f64)> {
    let mut rng = Rng::new(next_u64());
    motor::trajectory_with(from, to, None, None, &MotorProfile::default(), &mut rng)
}

/// Keeps a pointer position on screen: never negative, inside the viewport when it's known.
pub fn clamp_point(point: Point, bounds: Option<(f64, f64)>) -> Point {
    let clamp = |value: f64, max: Option<f64>| {
        let upper = max.map(|m| (m - 1.0).max(0.0)).unwrap_or(f64::INFINITY);
        value.max(0.0).min(upper)
    };
    Point { x: clamp(point.x, bounds.map(|b| b.0)), y: clamp(point.y, bounds.map(|b| b.1)) }
}

/// Standard Chromium CSS-pixel step for one 120-unit discrete mouse-wheel notch (`deltaMode = 0`).
pub const WHEEL_NOTCH_PX: f64 = 100.0;
/// Remainders smaller than this fold into the preceding notch so a full wheel tick never carries a tiny delta.
const WHEEL_MIN_TAIL_PX: f64 = 25.0;
/// Maximum notches emitted for a single `glide` call; larger scrolls widen each integer notch evenly.
pub const WHEEL_MAX_NOTCHES: usize = 10;

fn split_wheel_axis(delta: f64) -> Vec<f64> {
    if !delta.is_finite() || delta == 0.0 {
        return Vec::new();
    }
    let sign = if delta < 0.0 { -1.0 } else { 1.0 };
    let total = if delta.abs() < 1.0 { 1.0 } else { delta.abs().round() };
    let max = WHEEL_MAX_NOTCHES as f64;
    let steps = if total <= WHEEL_NOTCH_PX {
        vec![total]
    } else if total > WHEEL_NOTCH_PX * max {
        let base = (total / max).floor();
        let rem = total - base * max;
        (0..WHEEL_MAX_NOTCHES)
            .map(|i| if (i as f64) < rem { base + 1.0 } else { base })
            .collect()
    } else {
        let full = (total / WHEEL_NOTCH_PX).floor() as usize;
        let rem = total - (full as f64) * WHEEL_NOTCH_PX;
        let mut out = vec![WHEEL_NOTCH_PX; full];
        if rem > 0.0 {
            if rem < WHEEL_MIN_TAIL_PX {
                if let Some(last) = out.last_mut() {
                    *last += rem;
                }
            } else {
                out.push(rem);
            }
        }
        out
    };
    steps.into_iter().map(|step| step * sign).collect()
}

/// Discrete integer wheel-notch deltas for one scroll gesture.
///
/// Chromium's CDP `Input.dispatchMouseEvent(mouseWheel)` reports a full `±1.0` wheel tick (`wheelDelta = ∓120 / dpr`)
/// per non-zero axis on every dispatched event regardless of delta magnitude, so each axis is split into whole-pixel
/// `WHEEL_NOTCH_PX` notches (folding remainders under 25 px into the prior notch, capped at `WHEEL_MAX_NOTCHES` with
/// evenly widened integer steps) that preserve sign and sum to `delta.round()` (or `delta.signum()` when `0 < |delta| < 0.5`).
pub fn glide(dx: f64, dy: f64) -> Vec<Point> {
    let xs = split_wheel_axis(dx);
    let ys = split_wheel_axis(dy);
    let len = xs.len().max(ys.len());
    (0..len)
        .map(|i| Point {
            x: xs.get(i).copied().unwrap_or(0.0),
            y: ys.get(i).copied().unwrap_or(0.0),
        })
        .collect()
}

/// Pause between consecutive discrete wheel notches in ms (40-85 ms).
pub fn wheel_notch_pause_ms() -> f64 {
    random(40.0, 85.0)
}

pub async fn sleep_ms(ms: f64) {
    if ms > 0.0 {
        tokio::time::sleep(Duration::from_micros((ms * 1000.0) as u64)).await;
    }
}

fn since_ms(instant: Option<Instant>) -> f64 {
    instant.map(|i| i.elapsed().as_secs_f64() * 1000.0).unwrap_or(f64::INFINITY)
}

/// Key hold duration (keydown to keyup) in ms: triangular 35-85 ms (median ~60 ms).
pub fn key_dwell_ms() -> f64 {
    35.0 + ((unit() + unit()) * 0.5) * 50.0
}

/// Target inter-key interval (keydown to next keydown) in ms: skewed 50-180 ms.
pub fn key_interval_ms() -> f64 {
    let u = unit();
    50.0 + u * u * 130.0
}

impl InputState {
    /// Updates the tab's per-site motor profile when the site seed changes, resetting to the neutral default
    /// when cleared so one site's profile does not carry over to non-host pages.
    pub fn set_motor_seed(&mut self, seed: Option<[u8; 32]>) {
        if self.motor_seed == seed {
            return;
        }
        self.motor_seed = seed;
        self.motor = match seed {
            Some(bytes) => {
                if self.session_seed == 0 {
                    self.session_seed = next_u64() | 1;
                }
                MotorProfile::from_seed(bytes).with_session_drift(self.session_seed)
            }
            None => MotorProfile::default(),
        };
    }

    #[cfg(test)]
    pub(crate) fn motor_profile(&self) -> MotorProfile {
        self.motor
    }

    fn same_target_point(a: Point, b: Point) -> bool {
        (a.x - b.x).hypot(a.y - b.y) < 0.5 || (a.x.round() == b.x.round() && a.y.round() == b.y.round())
    }

    /// Consumes the oldest recorded target width matching `to`, leaving other aimed endpoints intact.
    pub(crate) fn take_target_width(&mut self, to: Point) -> Option<f64> {
        self.pending_box_aim = false;
        for slot in &mut self.target_widths {
            if let Some((p, width)) = *slot
                && Self::same_target_point(p, to)
            {
                *slot = None;
                return Some(width);
            }
        }
        None
    }

    /// Remaps the newest recorded target width matching `from` to `to` when retargeting a single element,
    /// discarding earlier rejected aim attempts so they cannot shadow `to`.
    pub(crate) fn retarget_target_width(&mut self, from: Point, to: Point) {
        self.pending_box_aim = false;
        let width = self
            .target_widths
            .iter()
            .rev()
            .flatten()
            .find(|(p, _)| Self::same_target_point(*p, from))
            .map(|(_, width)| *width);
        self.target_widths = [width.map(|w| (to, w)), None];
    }

    pub(crate) fn clear_target_widths(&mut self) {
        self.target_widths = [None, None];
        self.pending_box_aim = false;
    }

    /// Samples a whole-pixel trajectory using this tab's motor profile and any target width recorded by
    /// [`Self::aim_in_box`] for `to`, clamping to `bounds` before deduplicating.
    pub fn trajectory(&mut self, from: Point, to: Point, bounds: Option<(f64, f64)>) -> Vec<(Point, f64)> {
        let width = self.take_target_width(to);
        let mut rng = Rng::new(next_u64());
        motor::trajectory_with(from, to, width, bounds, &self.motor, &mut rng)
    }

    /// A target point with a person's small offset from the exact center, cleared after a click completes so
    /// repeated clicks on the same coordinate do not land on the identical pixel forever.
    pub fn aim(&mut self, target: Point) -> Point {
        self.pending_box_aim = false;
        let reuse = self.aim.map(|aim| (aim.x - target.x).hypot(aim.y - target.y) < 1.0).unwrap_or(false);
        if !reuse {
            self.aim = Some(Aim { x: target.x, y: target.y, dx: noise(2.2), dy: noise(1.6) });
        }
        let aim = self.aim.unwrap();
        Point { x: (target.x + aim.dx).round(), y: (target.y + aim.dy).round() }
    }

    /// A fresh whole-pixel aim point scattered proportionally inside an element's visible box, strictly within the
    /// inner +/-25% band so clicks never slip onto borders or neighboring controls.
    pub fn aim_in_box(&mut self, target: Point, width: f64, height: f64) -> Point {
        let dx = noise(width * 0.18).clamp(-width * 0.24, width * 0.24);
        let dy = noise(height * 0.18).clamp(-height * 0.22, height * 0.22);
        let clamp_int = |center: f64, delta: f64, extent: f64| {
            let half = extent * 0.25;
            let lo = (center - half).ceil();
            let hi = (center + half).floor();
            if lo <= hi { (center + delta).round().clamp(lo, hi) } else { center.round() }
        };
        let aimed = Point { x: clamp_int(target.x, dx, width), y: clamp_int(target.y, dy, height) };
        let effective = width.min(height);
        if effective.is_finite() && effective > 0.0 {
            self.target_widths = [self.target_widths[1], Some((aimed, effective))];
            self.pending_box_aim = true;
        } else {
            self.pending_box_aim = false;
        }
        aimed
    }

    /// Marks `point` as already aimed (and hit-tested) by `actions::locate`, so the immediately following
    /// `move_to` does not apply a second jitter offset.
    pub fn mark_aimed(&mut self, point: Point) {
        self.pre_aimed = Some(point);
        if self.pending_box_aim {
            self.pending_box_aim = false;
            if let Some((_, width)) = self.target_widths[1] {
                self.target_widths[1] = Some((point, width));
            }
        }
    }

    /// Consumes a pre-aimed point when `target` matches it.
    pub fn take_pre_aimed(&mut self, target: Point) -> Option<Point> {
        let marked = self.pre_aimed.take()?;
        if (marked.x - target.x).hypot(marked.y - target.y) < 0.5 {
            Some(Point { x: target.x.round(), y: target.y.round() })
        } else {
            self.pending_box_aim = false;
            None
        }
    }

    /// Where a first movement on the page starts: somewhere plausible near the target, not the corner.
    pub fn start_point(&self, to: Point, bounds: Option<(f64, f64)>) -> Point {
        clamp_point(self.pointer.unwrap_or(Point { x: to.x + random(-260.0, 260.0), y: to.y + random(-180.0, 180.0) }), bounds)
    }

    pub fn arrived(&mut self) {
        self.arrived_at = Some(Instant::now());
    }

    /// People settle on a target for a moment before pressing.
    pub async fn before_press(&mut self) {
        sleep_ms(random(45.0, 130.0) - since_ms(self.arrived_at).min(1000.0)).await;
        self.pressed_at = Some(Instant::now());
    }

    /// A press is held 60-140 ms, scaled by the active motor profile (clamped to 45-170 ms).
    pub async fn before_release(&mut self) {
        if self.pressed_at.is_some() {
            let hold = (random(60.0, 140.0) * self.motor.click_hold_scale).clamp(45.0, 170.0);
            sleep_ms(hold - since_ms(self.pressed_at)).await;
            self.pressed_at = None;
            self.aim = None;
            self.clear_target_widths();
        }
    }

    /// A typed key is held 35-85 ms before release.
    pub async fn before_key_up(&mut self) {
        sleep_ms(key_dwell_ms()).await;
        self.last_key_up_at = Some(Instant::now());
    }

    /// Consecutive key presses absorb the prior key's dwell into a skewed inter-key budget, while keeping a small
    /// non-zero flight gap after keyup.
    pub async fn before_key(&mut self) {
        let since = since_ms(self.last_key_at);
        if since < 1000.0 {
            let remaining = key_interval_ms() - since;
            let since_up = since_ms(self.last_key_up_at);
            let min_flight = if since_up < 1000.0 { random(8.0, 26.0) - since_up } else { 0.0 };
            sleep_ms(remaining.max(min_flight)).await;
        }
        self.last_key_at = Some(Instant::now());
    }

    /// Awaits the pending inter-key delay and clears prior key timestamps so the next [`Self::before_key`]
    /// dispatches without sleeping a second time.
    pub(crate) async fn wait_key_gap(&mut self) {
        self.before_key().await;
        self.last_key_at = None;
        self.last_key_up_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trajectory_moves_toward_the_target_and_stays_short_of_it() {
        let from = Point { x: 10.0, y: 10.0 };
        let to = Point { x: 400.0, y: 300.0 };
        let path = trajectory(from, to);
        assert!(path.len() > 5);
        let last = path.last().unwrap().0;
        assert!((last.x - to.x).abs() < 40.0 && (last.y - to.y).abs() < 40.0);
        assert!(path.iter().all(|(_, delay)| *delay >= 8.0));
        assert!(path.windows(2).all(|w| w[0].0.x != w[1].0.x || w[0].0.y != w[1].0.y));
        assert!(trajectory(from, Point { x: 11.0, y: 10.0 }).is_empty());
    }

    #[test]
    fn trajectory_points_are_whole_pixels() {
        let path = trajectory(Point { x: 3.4, y: 7.2 }, Point { x: 480.6, y: 320.9 });
        assert!(!path.is_empty());
        assert!(path.iter().all(|(p, _)| p.x.fract() == 0.0 && p.y.fract() == 0.0), "{path:?}");
    }

    #[test]
    fn trajectory_drops_trailing_rounded_duplicates_of_target() {
        let cases = [
            (Point { x: 10.0, y: 10.0 }, Point { x: 12.0, y: 10.0 }),
            (Point { x: 10.0, y: 10.0 }, Point { x: 35.0, y: 20.0 }),
            (Point { x: 10.0, y: 10.0 }, Point { x: 400.0, y: 300.0 }),
            (Point { x: 3.4, y: 7.2 }, Point { x: 480.4, y: 320.6 }),
        ];
        for (from, to) in cases {
            let target = Point { x: to.x.round(), y: to.y.round() };
            for _ in 0..50 {
                let path = trajectory(from, to);
                if let Some((last, _)) = path.last() {
                    assert_ne!(*last, target, "trailing sample duplicates rounded target for {from:?} -> {to:?}");
                }
            }
        }
    }

    #[test]
    fn glide_emits_discrete_integer_notches_with_exact_sum() {
        let cases = [
            (0.0, 100.0),
            (0.0, 103.0),
            (0.0, 124.0),
            (0.0, 125.0),
            (0.0, 240.0),
            (0.0, 300.0),
            (0.0, 600.0),
            (0.0, -600.0),
            (0.0, 1000.0),
            (0.0, 1003.0),
            (0.0, 1200.0),
            (0.0, 5000.0),
            (0.0, -5003.0),
            (300.0, -400.0),
            (103.0, -240.0),
            (100.0, 1000.0),
            (40.0, 0.0),
            (-45.0, 2.0),
            (2.0, 400.0),
        ];
        for (dx, dy) in cases {
            let frames = glide(dx, dy);
            assert!(!frames.is_empty(), "empty glide for ({dx}, {dy})");
            assert!(frames.len() <= WHEEL_MAX_NOTCHES, "too many notches for ({dx}, {dy}): {frames:?}");
            for p in &frames {
                assert_eq!(p.x.fract(), 0.0, "non-integer x in {frames:?}");
                assert_eq!(p.y.fract(), 0.0, "non-integer y in {frames:?}");
                assert!(p.x != 0.0 || p.y != 0.0, "zero frame in {frames:?}");
                if p.x == 0.0 {
                    assert!(!p.x.is_sign_negative(), "negative zero x in {frames:?}");
                } else {
                    assert_eq!(p.x.signum(), dx.signum(), "x sign flipped in {frames:?}");
                    let min_x = if dx.abs() >= WHEEL_NOTCH_PX { WHEEL_MIN_TAIL_PX } else { 1.0 };
                    assert!(p.x.abs() >= min_x, "tiny x notch in {frames:?}");
                }
                if p.y == 0.0 {
                    assert!(!p.y.is_sign_negative(), "negative zero y in {frames:?}");
                } else {
                    assert_eq!(p.y.signum(), dy.signum(), "y sign flipped in {frames:?}");
                    let min_y = if dy.abs() >= WHEEL_NOTCH_PX { WHEEL_MIN_TAIL_PX } else { 1.0 };
                    assert!(p.y.abs() >= min_y, "tiny y notch in {frames:?}");
                }
            }
            let sum_x: f64 = frames.iter().map(|p| p.x).sum();
            let sum_y: f64 = frames.iter().map(|p| p.y).sum();
            assert_eq!(sum_x, dx, "x sum mismatch for ({dx}, {dy})");
            assert_eq!(sum_y, dy, "y sum mismatch for ({dx}, {dy})");
        }

        let ys = |dy: f64| -> Vec<f64> { glide(0.0, dy).into_iter().map(|p| p.y).collect() };
        assert_eq!(ys(103.0), vec![103.0]);
        assert_eq!(ys(124.0), vec![124.0]);
        assert_eq!(ys(125.0), vec![100.0, 25.0]);
        assert_eq!(ys(240.0), vec![100.0, 100.0, 40.0]);
        assert_eq!(ys(-240.0), vec![-100.0, -100.0, -40.0]);
        assert_eq!(ys(300.0), vec![100.0, 100.0, 100.0]);
        assert_eq!(ys(5000.0), vec![500.0; 10]);
        assert_eq!(ys(1003.0), vec![101.0, 101.0, 101.0, 100.0, 100.0, 100.0, 100.0, 100.0, 100.0, 100.0]);
        assert_eq!(
            glide(300.0, -400.0),
            vec![
                Point { x: 100.0, y: -100.0 },
                Point { x: 100.0, y: -100.0 },
                Point { x: 100.0, y: -100.0 },
                Point { x: 0.0, y: -100.0 },
            ]
        );
    }

    #[test]
    fn glide_handles_zero_tiny_and_fractional_deltas() {
        assert!(glide(0.0, 0.0).is_empty());
        assert!(glide(-0.0, 0.0).is_empty());
        assert!(glide(f64::NAN, f64::INFINITY).is_empty());
        assert_eq!(glide(0.0, 1.0), vec![Point { x: 0.0, y: 1.0 }]);
        assert_eq!(glide(0.0, 2.0), vec![Point { x: 0.0, y: 2.0 }]);
        assert_eq!(glide(0.0, -3.0), vec![Point { x: 0.0, y: -3.0 }]);
        assert_eq!(glide(0.0, 10.0), vec![Point { x: 0.0, y: 10.0 }]);
        assert_eq!(glide(0.0, 0.4), vec![Point { x: 0.0, y: 1.0 }]);
        assert_eq!(glide(0.0, -0.4), vec![Point { x: 0.0, y: -1.0 }]);
        assert_eq!(glide(0.0, 0.5), vec![Point { x: 0.0, y: 1.0 }]);
        let frac: Vec<f64> = glide(0.0, 612.4).into_iter().map(|p| p.y).collect();
        assert_eq!(frac, vec![100.0, 100.0, 100.0, 100.0, 100.0, 112.0]);
    }

    #[test]
    fn wheel_notch_pause_stays_in_range() {
        for _ in 0..100 {
            let ms = wheel_notch_pause_ms();
            assert!((40.0..=85.0).contains(&ms), "pause {ms} out of [40, 85] ms");
        }
    }

    #[test]
    fn clamp_keeps_points_on_screen() {
        let p = clamp_point(Point { x: -5.0, y: 900.0 }, Some((800.0, 600.0)));
        assert_eq!(p, Point { x: 0.0, y: 599.0 });
    }

    #[test]
    fn key_dwell_and_interval_distributions_match_human_ranges() {
        let mut dwells: Vec<f64> = (0..200).map(|_| key_dwell_ms()).collect();
        let ikis: Vec<f64> = dwells
            .iter()
            .map(|&d| (d + random(8.0, 26.0)).max(key_interval_ms()))
            .collect();
        dwells.sort_by(|a, b| a.total_cmp(b));
        let median_dwell = dwells[dwells.len() / 2];
        assert!(dwells[0] >= 35.0, "min dwell {} < 35 ms", dwells[0]);
        assert!((40.0..=100.0).contains(&median_dwell), "median dwell {median_dwell} out of [40, 100]");
        let mean = ikis.iter().sum::<f64>() / ikis.len() as f64;
        let variance = ikis.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / ikis.len() as f64;
        let cv = variance.sqrt() / mean;
        assert!(cv >= 0.22, "IKI CV {cv} < 0.22 (mean={mean})");
    }

    #[test]
    fn aim_in_box_scatters_proportionally_and_stays_inside_bounds() {
        let mut state = InputState::default();
        let center = Point { x: 200.0, y: 100.0 };
        let (w, h) = (200.0, 40.0);
        let samples: Vec<Point> = (0..200).map(|_| state.aim_in_box(center, w, h)).collect();
        let mut rx: Vec<f64> = samples.iter().map(|p| (p.x - center.x).abs() / w).collect();
        rx.sort_by(|a, b| a.total_cmp(b));
        let median_rx = rx[rx.len() / 2];
        assert!(median_rx >= 0.04, "median |dx|/width {median_rx} < 0.04");
        for p in &samples {
            assert_eq!(p.x.fract(), 0.0);
            assert_eq!(p.y.fract(), 0.0);
            assert!((p.x - center.x).abs() <= 0.25 * w, "x out of bounds: {p:?}");
            assert!((p.y - center.y).abs() <= 0.25 * h, "y out of bounds: {p:?}");
        }
        let distinct: std::collections::HashSet<(i64, i64)> = samples.iter().map(|p| (p.x as i64, p.y as i64)).collect();
        assert!(distinct.len() > 10, "expected fresh scatter across clicks, got only {} distinct points", distinct.len());
    }

    #[test]
    fn aim_in_box_handles_tiny_elements_safely() {
        let mut state = InputState::default();
        for center in [Point { x: 10.0, y: 10.0 }, Point { x: 10.6, y: 10.4 }] {
            for _ in 0..100 {
                let p = state.aim_in_box(center, 4.0, 4.0);
                assert_eq!(p.x.fract(), 0.0);
                assert_eq!(p.y.fract(), 0.0);
                assert!((p.x - center.x).abs() <= 1.0, "tiny box x out of [center-1, center+1]: {p:?} vs {center:?}");
                assert!((p.y - center.y).abs() <= 1.0, "tiny box y out of [center-1, center+1]: {p:?} vs {center:?}");
            }
        }
    }

    #[test]
    fn target_widths_stay_paired_with_each_aimed_point() {
        let mut state = InputState::default();

        // Raw coordinate `from` + element `to`: approaching `from` must not consume `to`'s width.
        let coord_from = Point { x: 40.0, y: 40.0 };
        let to_pt = state.aim_in_box(Point { x: 300.0, y: 200.0 }, 120.0, 24.0);
        state.mark_aimed(to_pt);
        let _ = state.trajectory(Point { x: 10.0, y: 10.0 }, coord_from, None);
        assert_eq!(state.take_target_width(to_pt), Some(24.0));
        assert_eq!(state.take_target_width(to_pt), None);

        // Element `from` (remapped from an iframe offset via `mark_aimed`) + element `to`, with an
        // unrelated scroll `mark_aimed` in between: each endpoint keeps its own width.
        let _from_local = state.aim_in_box(Point { x: 20.0, y: 20.0 }, 16.0, 60.0);
        let from_page = Point { x: 70.0, y: 120.0 };
        state.mark_aimed(from_page);
        state.mark_aimed(Point { x: 500.0, y: 500.0 });
        let to_page = state.aim_in_box(Point { x: 400.0, y: 250.0 }, 180.0, 90.0);
        state.mark_aimed(to_page);
        assert_eq!(state.take_target_width(from_page), Some(16.0));
        assert_eq!(state.take_target_width(to_page), Some(90.0));
        assert_eq!(state.take_target_width(from_page), None);

        // Identical endpoints consume in FIFO order, and `clear_target_widths` discards leftovers.
        let same = Point { x: 150.0, y: 150.0 };
        let _ = state.aim_in_box(same, 12.0, 12.0);
        state.mark_aimed(same);
        let _ = state.aim_in_box(same, 80.0, 80.0);
        state.mark_aimed(same);
        assert_eq!(state.take_target_width(same), Some(12.0));
        assert_eq!(state.take_target_width(same), Some(80.0));

        let stale = state.aim_in_box(Point { x: 90.0, y: 90.0 }, 30.0, 30.0);
        state.clear_target_widths();
        assert_eq!(state.take_target_width(stale), None);
    }

    #[test]
    fn retarget_target_width_drops_earlier_rejected_aim_at_track_pixel() {
        let mut state = InputState::default();
        // A covered 2x2 attempt centered on the track pixel (18, 30) stays in slot 0 when a retry succeeds on the
        // full 116x20 slider. Retargeting to (18, 30) must keep 20 px, not the shadowed 2 px attempt.
        let track = Point { x: 18.0, y: 30.0 };
        let rejected = state.aim_in_box(track, 2.0, 2.0);
        assert_eq!(rejected, track);
        let accepted = state.aim_in_box(Point { x: 68.0, y: 30.0 }, 116.0, 20.0);
        state.mark_aimed(accepted);
        state.retarget_target_width(accepted, track);
        assert_eq!(state.take_target_width(track), Some(20.0));
        assert_eq!(state.take_target_width(track), None);
        assert_eq!(state.take_target_width(accepted), None);

        // Drag FIFO without retargeting remains unchanged.
        let a = state.aim_in_box(track, 10.0, 10.0);
        state.mark_aimed(track);
        let _ = a;
        let _ = state.aim_in_box(track, 30.0, 30.0);
        state.mark_aimed(track);
        assert_eq!(state.take_target_width(track), Some(10.0));
        assert_eq!(state.take_target_width(track), Some(30.0));
    }
}
