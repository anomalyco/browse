//! Human-like pointer and keyboard timing (cli/src/execute/human-input.ts).
//!
//! A naive driver teleports the mouse: one mouseMoved straight to the exact center of the target, then a press and
//! release a few milliseconds apart. Behavioral bot detection scores exactly that. With human input on, every move
//! travels a curved, eased path from the pointer's last position (a cubic Bezier with a perpendicular bow,
//! minimum-jerk velocity, ~60-120 Hz samples, tremor that nudges whole pixels, an occasional overshoot), its
//! duration growing with distance (Fitts' law); presses land a few pixels off center, settle before pressing and
//! hold 55-145 ms; key presses are spaced 30-110 ms; wheel scrolls glide in eased ~60 Hz bursts.

use std::time::{Duration, Instant};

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
    aim: Option<Aim>,
    pre_aimed: Option<Point>,
    arrived_at: Option<Instant>,
    pressed_at: Option<Instant>,
    last_key_at: Option<Instant>,
    last_key_up_at: Option<Instant>,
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

/// Mutually exclusive overshoot range `(min_px, max_px)` for a pointer move of `distance` px and uniform `roll` in [0, 1).
/// Long moves (> 250 px) overshoot 25% of the time by 4-12 px; medium moves (100..=250 px) overshoot 15% of the time by 2-6 px.
fn overshoot_range(distance: f64, roll: f64) -> Option<(f64, f64)> {
    if distance > 250.0 {
        (roll < 0.25).then_some((4.0, 12.0))
    } else if distance > 100.0 {
        (roll < 0.15).then_some((2.0, 6.0))
    } else {
        None
    }
}

/// Minimum-jerk position profile: slow start, fast middle, slow arrival.
fn minimum_jerk(t: f64) -> f64 {
    t * t * t * (10.0 - 15.0 * t + 6.0 * t * t)
}

fn bezier(p0: Point, p1: Point, p2: Point, p3: Point, t: f64) -> Point {
    let u = 1.0 - t;
    Point {
        x: u * u * u * p0.x + 3.0 * u * u * t * p1.x + 3.0 * u * t * t * p2.x + t * t * t * p3.x,
        y: u * u * u * p0.y + 3.0 * u * u * t * p1.y + 3.0 * u * t * t * p2.y + t * t * t * p3.y,
    }
}

/// Points (with the delay before each, in ms) for one human-looking movement from `from` to `to`, excluding `to`.
///
/// Points land on whole CSS pixels: a mouse reports integer coordinates, and a fixed decimal lattice would give
/// every event a telltale `.1`-`.9` fraction that no real pointer produces.
pub fn trajectory(from: Point, to: Point) -> Vec<(Point, f64)> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let distance = dx.hypot(dy);
    if distance < 2.0 {
        return Vec::new();
    }
    let duration = ((70.0 + 90.0 * (distance / 40.0 + 1.0).log2()) * random(0.85, 1.2)).min(700.0);
    let normal = Point { x: -dy / distance, y: dx / distance };
    let bow = if unit() < 0.5 { -1.0 } else { 1.0 } * random(0.04, 0.18) * distance;
    // Vary c2's bow factor across [-0.25, 0.85] so some paths exhibit a subtle organic S-curve instead of one fixed arc.
    let c2_factor = random(-0.25, 0.85);
    let c1 = Point { x: from.x + dx * random(0.18, 0.36) + normal.x * bow, y: from.y + dy * random(0.18, 0.36) + normal.y * bow };
    let c2 = Point { x: from.x + dx * random(0.64, 0.82) + normal.x * bow * c2_factor, y: from.y + dy * random(0.64, 0.82) + normal.y * bow * c2_factor };
    let overshoot_px = overshoot_range(distance, unit()).map(|(lo, hi)| random(lo, hi));
    let end = match overshoot_px {
        Some(px) => Point { x: to.x + (dx / distance) * px, y: to.y + (dy / distance) * px },
        None => to,
    };
    // Mild time-warp shifts peak velocity slightly earlier or later than t = 0.5, avoiding a symmetric signature.
    let time_warp = random(0.86, 1.16);
    let mut points = Vec::new();
    let mut elapsed = 0.0;
    while elapsed < duration {
        let step = move_step_ms();
        elapsed = (elapsed + step).min(duration);
        let u = (elapsed / duration).powf(time_warp);
        let s = minimum_jerk(u);
        let p = bezier(from, c1, c2, end, s);
        let tremor = (1.0 - s) * 0.9;
        points.push((Point { x: p.x + noise(tremor), y: p.y + noise(tremor) }, step));
    }
    if overshoot_px.is_some() {
        let back = random(3.0, 7.0).round().max(3.0) as usize;
        for i in 1..=back {
            let s = minimum_jerk(i as f64 / back as f64);
            points.push((Point { x: end.x + (to.x - end.x) * s, y: end.y + (to.y - end.y) * s }, move_step_ms() + 1.5));
        }
    }
    // The caller's own event lands exactly on the target.
    points.pop();
    let mut out: Vec<(Point, f64)> = Vec::with_capacity(points.len());
    for (p, d) in points {
        let rounded = Point { x: p.x.round(), y: p.y.round() };
        if let Some(last) = out.last_mut()
            && last.0.x == rounded.x
            && last.0.y == rounded.y
        {
            last.1 += d;
        } else {
            out.push((rounded, d));
        }
    }
    out
}

/// Keeps a pointer position on screen: never negative, inside the viewport when it's known.
pub fn clamp_point(point: Point, bounds: Option<(f64, f64)>) -> Point {
    let clamp = |value: f64, max: Option<f64>| {
        let upper = max.map(|m| (m - 1.0).max(0.0)).unwrap_or(f64::INFINITY);
        value.max(0.0).min(upper)
    };
    Point { x: clamp(point.x, bounds.map(|b| b.0)), y: clamp(point.y, bounds.map(|b| b.1)) }
}

/// Right-skewed per-sample pointer cadence in ms (>= 8 ms, mean ~11.7 ms, organic upper tail).
pub fn move_step_ms() -> f64 {
    let u = unit();
    8.0 + u * u * 11.0
}

/// Right-skewed pre-click hover settle time in ms (45..140 ms, median ~69 ms).
pub fn hover_settle_ms() -> f64 {
    let u = unit();
    45.0 + u * u * 95.0
}

/// Right-skewed mouse button hold duration in ms (55..145 ms, median ~77.5 ms).
pub fn press_hold_ms() -> f64 {
    let u = unit();
    55.0 + u * u * 90.0
}

/// Per-frame wheel deltas for one scroll gesture: a quick start that eases out organically at ~60 Hz,
/// re-normalized so the sum matches `(dx, dy)` exactly.
pub fn glide(dx: f64, dy: f64) -> Vec<Point> {
    let distance = dx.hypot(dy);
    if distance < 18.0 {
        return vec![Point { x: dx, y: dy }];
    }
    let min_frames = if distance < 40.0 { 2.0 } else { 4.0 };
    let frames = (((90.0 + distance * 0.45).min(650.0) * random(0.85, 1.15)) / 16.7).round().max(min_frames) as usize;
    let power = random(2.3, 3.5);
    let ease = |t: f64| 1.0 - (1.0 - t).powf(power);
    let weights: Vec<f64> = (0..frames)
        .map(|i| {
            let base = ease((i + 1) as f64 / frames as f64) - ease(i as f64 / frames as f64);
            (base * random(0.88, 1.12)).max(1e-6)
        })
        .collect();
    let total: f64 = weights.iter().sum();
    weights.into_iter().map(|w| { let a = w / total; Point { x: dx * a, y: dy * a } }).collect()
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
    /// A target point with a person's small offset from the exact center, cleared after a click completes so
    /// repeated clicks on the same coordinate do not land on the identical pixel forever.
    pub fn aim(&mut self, target: Point) -> Point {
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
        Point { x: clamp_int(target.x, dx, width), y: clamp_int(target.y, dy, height) }
    }

    /// Marks `point` as already aimed (and hit-tested) by `actions::locate`, so the immediately following
    /// `move_to` does not apply a second jitter offset.
    pub fn mark_aimed(&mut self, point: Point) {
        self.pre_aimed = Some(point);
    }

    /// Consumes a pre-aimed point when `target` matches it.
    pub fn take_pre_aimed(&mut self, target: Point) -> Option<Point> {
        let marked = self.pre_aimed.take()?;
        if (marked.x - target.x).hypot(marked.y - target.y) < 0.5 {
            Some(Point { x: target.x.round(), y: target.y.round() })
        } else {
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

    /// People settle on a target for a moment before pressing (right-skewed reaction distribution).
    pub async fn before_press(&mut self) {
        sleep_ms(hover_settle_ms() - since_ms(self.arrived_at).min(1000.0)).await;
        self.pressed_at = Some(Instant::now());
    }

    /// A press is held with a right-skewed human click duration (55-145 ms).
    pub async fn before_release(&mut self) {
        if self.pressed_at.is_some() {
            sleep_ms(press_hold_ms() - since_ms(self.pressed_at)).await;
            self.pressed_at = None;
            self.aim = None;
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
    fn glide_sums_to_the_requested_delta() {
        let frames = glide(0.0, 600.0);
        let total: f64 = frames.iter().map(|p| p.y).sum();
        assert!((total - 600.0).abs() < 1e-6);
        assert_eq!(glide(0.0, 10.0).len(), 1);
    }

    #[test]
    fn glide_uses_multi_frame_organic_easing_and_preserves_exact_sum() {
        let medium = glide(0.0, 28.0);
        assert!(medium.len() >= 2, "medium 28 px scroll should glide across multiple frames, got {}", medium.len());
        let medium_total: f64 = medium.iter().map(|p| p.y).sum();
        assert!((medium_total - 28.0).abs() < 1e-6);

        let a = glide(0.0, 500.0);
        let b = glide(0.0, 500.0);
        assert!((a.iter().map(|p| p.y).sum::<f64>() - 500.0).abs() < 1e-6);
        assert!((b.iter().map(|p| p.y).sum::<f64>() - 500.0).abs() < 1e-6);
        let identical = a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| (x.y - y.y).abs() < 1e-9);
        assert!(!identical, "consecutive scroll gestures should not follow an identical deterministic curve");
    }

    #[test]
    fn overshoot_bands_are_mutually_exclusive_without_fallthrough() {
        assert_eq!(overshoot_range(80.0, 0.0), None);
        assert_eq!(overshoot_range(100.0, 0.0), None);
        assert_eq!(overshoot_range(180.0, 0.14), Some((2.0, 6.0)));
        assert_eq!(overshoot_range(180.0, 0.15), None);
        assert_eq!(overshoot_range(250.0, 0.14), Some((2.0, 6.0)));
        assert_eq!(overshoot_range(250.0, 0.20), None);
        assert_eq!(overshoot_range(400.0, 0.24), Some((4.0, 12.0)));
        // Long moves that miss the 25% roll must NOT fall through into the medium-distance band.
        assert_eq!(overshoot_range(400.0, 0.25), None);
        assert_eq!(overshoot_range(400.0, 0.30), None);
    }

    #[test]
    fn hover_and_press_hold_timings_are_right_skewed_within_human_bounds() {
        let mut settles: Vec<f64> = (0..2000).map(|_| hover_settle_ms()).collect();
        let mut holds: Vec<f64> = (0..2000).map(|_| press_hold_ms()).collect();
        let mut steps: Vec<f64> = (0..2000).map(|_| move_step_ms()).collect();
        for (name, samples, lo, hi) in [
            ("hover_settle", &mut settles, 45.0, 140.0),
            ("press_hold", &mut holds, 55.0, 145.0),
            ("move_step", &mut steps, 8.0, 19.0),
        ] {
            samples.sort_by(|a, b| a.total_cmp(b));
            let min = samples[0];
            let max = *samples.last().unwrap();
            let median = samples[samples.len() / 2];
            let mean = samples.iter().sum::<f64>() / samples.len() as f64;
            assert!(min >= lo && max <= hi, "{name}: [{min}, {max}] outside [{lo}, {hi}]");
            assert!(mean > median, "{name}: expected right-skewed mean ({mean}) > median ({median})");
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
}
