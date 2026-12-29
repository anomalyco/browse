//! Closed-form Sigma-Lognormal pointer trajectories and correlated per-site motor profiles.
//!
//! Pure functions over explicit data with no I/O: each movement is a sum of 1 to 3 overlapping
//! circular-arc strokes driven by lognormal velocity profiles, with the final stroke closing the
//! residual displacement analytically.

use std::f64::consts::{PI, SQRT_2, TAU};

use crate::human::Point;

const MAX_DELTA_THETA: f64 = 1.2;
const MAX_DURATION_MS: f64 = 720.0;
const MAX_DISTANCE_PX: f64 = 1e6;
/// `Phi(2.6) = 0.99534 >= 0.995`, so every stroke finishes its displacement by `end_time()`.
const END_Z: f64 = 2.6;
/// `Phi(-3.0) = 0.00135`, skipping the nearly motionless initial lognormal tail.
const START_Z: f64 = 3.0;

fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Deterministic SplitMix64 generator used for profile derivation and reproducible trajectories.
#[derive(Debug, Clone, Copy)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Mixes all four little-endian `u64` lanes of a 32-byte seed into the generator state.
    pub fn from_seed_bytes(seed: [u8; 32]) -> Self {
        let mut acc = 0x9e37_79b9_7f4a_7c15_u64;
        for &chunk in seed.as_chunks::<8>().0 {
            acc = splitmix64(acc ^ u64::from_le_bytes(chunk));
        }
        Self { state: acc }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        splitmix64(self.state)
    }

    /// Uniform sample in `[0.0, 1.0)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform sample in `[min, max)`.
    pub fn range(&mut self, min: f64, max: f64) -> f64 {
        min + self.unit() * (max - min)
    }

    /// Standard normal sample (Box-Muller) clamped to `[-2.5, 2.5]` to prevent outliers.
    fn normal_clamped(&mut self) -> f64 {
        let u1 = 1.0 - self.unit();
        let u2 = self.unit();
        let z = (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos();
        z.clamp(-2.5, 2.5)
    }

    /// Zero-mean triangular sample in `(-1.0, 1.0)`.
    fn triangular(&mut self) -> f64 {
        self.unit() - self.unit()
    }
}

/// Correlated pointer-pacing parameters derived from a per-site seed.
///
/// Every constructor clamps all fields to finite, safe ranges so instances are valid by construction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotorProfile {
    pub fitts_a_ms: f64,
    pub fitts_b_ms: f64,
    pub sigma_scale: f64,
    pub curvature_scale: f64,
    pub curve_bias: f64,
    pub submove_bias: f64,
    pub noise_scale: f64,
    pub sample_ms: f64,
    pub click_hold_scale: f64,
}

impl Default for MotorProfile {
    fn default() -> Self {
        Self {
            fitts_a_ms: 75.0,
            fitts_b_ms: 88.0,
            sigma_scale: 1.0,
            curvature_scale: 1.0,
            curve_bias: 0.0,
            submove_bias: 0.0,
            noise_scale: 1.0,
            sample_ms: 12.0,
            click_hold_scale: 1.0,
        }
    }
}

fn clamp_finite(value: f64, fallback: f64, min: f64, max: f64) -> f64 {
    if value.is_finite() { value.clamp(min, max) } else { fallback }
}

impl MotorProfile {
    fn clamped(self) -> Self {
        let d = Self::default();
        Self {
            fitts_a_ms: clamp_finite(self.fitts_a_ms, d.fitts_a_ms, 55.0, 105.0),
            fitts_b_ms: clamp_finite(self.fitts_b_ms, d.fitts_b_ms, 65.0, 120.0),
            sigma_scale: clamp_finite(self.sigma_scale, d.sigma_scale, 0.82, 1.22),
            curvature_scale: clamp_finite(self.curvature_scale, d.curvature_scale, 0.70, 1.35),
            curve_bias: clamp_finite(self.curve_bias, d.curve_bias, -0.35, 0.35),
            submove_bias: clamp_finite(self.submove_bias, d.submove_bias, -0.12, 0.12),
            noise_scale: clamp_finite(self.noise_scale, d.noise_scale, 0.65, 1.35),
            sample_ms: clamp_finite(self.sample_ms, d.sample_ms, 9.0, 15.0),
            click_hold_scale: clamp_finite(self.click_hold_scale, d.click_hold_scale, 0.80, 1.25),
        }
    }

    /// Deterministically derives a correlated profile from a 32-byte seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let mut rng = Rng::from_seed_bytes(seed);
        let tempo = rng.normal_clamped();
        let care = rng.normal_clamped();
        let curve_bias = rng.normal_clamped() * 0.16;
        Self {
            fitts_a_ms: 75.0 - 7.5 * tempo + 5.0 * care + 3.0 * rng.normal_clamped(),
            fitts_b_ms: 88.0 - 9.0 * tempo + 6.5 * care + 3.5 * rng.normal_clamped(),
            sigma_scale: 1.0 - 0.04 * tempo + 0.04 * care + 0.06 * rng.normal_clamped(),
            curvature_scale: 1.0 + 0.05 * tempo - 0.05 * care + 0.10 * rng.normal_clamped(),
            curve_bias,
            submove_bias: 0.03 * tempo - 0.03 * care + 0.025 * rng.normal_clamped(),
            noise_scale: 1.0 + 0.06 * tempo - 0.07 * care + 0.10 * rng.normal_clamped(),
            sample_ms: 12.0 - 0.6 * tempo + 1.0 * rng.normal_clamped(),
            click_hold_scale: 1.0 - 0.06 * tempo + 0.04 * care + 0.05 * rng.normal_clamped(),
        }
        .clamped()
    }

    /// Applies a small (up to +/-6%) deterministic per-tab perturbation within the same safe bounds.
    pub fn with_session_drift(self, session_seed: u64) -> Self {
        let mut rng = Rng::new(session_seed ^ 0xa076_1d64_78bd_642f);
        Self {
            fitts_a_ms: self.fitts_a_ms * rng.range(0.94, 1.06),
            fitts_b_ms: self.fitts_b_ms * rng.range(0.94, 1.06),
            sigma_scale: self.sigma_scale * rng.range(0.94, 1.06),
            curvature_scale: self.curvature_scale * rng.range(0.94, 1.06),
            curve_bias: self.curve_bias + rng.range(-0.02, 0.02),
            submove_bias: self.submove_bias + rng.range(-0.007, 0.007),
            noise_scale: self.noise_scale * rng.range(0.94, 1.06),
            sample_ms: self.sample_ms * rng.range(0.94, 1.06),
            click_hold_scale: self.click_hold_scale * rng.range(0.94, 1.06),
        }
        .clamped()
    }
}

/// Error function via Abramowitz & Stegun 7.1.26 (max absolute error `1.5e-7`).
pub(crate) fn erf(x: f64) -> f64 {
    if x == 0.0 {
        return 0.0;
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * ax);
    let poly = (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736) * t + 0.254_829_592) * t;
    let y = 1.0 - poly * (-ax * ax).exp();
    (sign * y).clamp(-1.0, 1.0)
}

/// Unnormalized `sin(x) / x`, evaluated with its Taylor series near zero to avoid cancellation.
fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-3 {
        let x2 = x * x;
        1.0 - x2 / 6.0 + x2 * x2 / 120.0
    } else {
        x.sin() / x
    }
}

/// One closed-form Sigma-Lognormal circular-arc stroke.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stroke {
    pub d: f64,
    pub t0: f64,
    pub mu: f64,
    pub sigma: f64,
    pub theta_s: f64,
    pub delta_theta: f64,
}

impl Stroke {
    /// Constructs a stroke whose exact displacement at `u = 1` equals `(rx, ry)`.
    pub fn to_delta(rx: f64, ry: f64, t0: f64, mu: f64, sigma: f64, delta_theta: f64) -> Self {
        let delta_theta = clamp_finite(delta_theta, 0.0, -MAX_DELTA_THETA, MAX_DELTA_THETA);
        let len = rx.hypot(ry);
        let theta_bar = ry.atan2(rx);
        let theta_s = theta_bar - 0.5 * delta_theta;
        let d = (len / sinc(0.5 * delta_theta)).max(0.0);
        Self { d, t0: t0.max(0.0), mu, sigma: sigma.max(1e-3), theta_s, delta_theta }
    }

    /// Lognormal CDF progress `u(t)` in `[0.0, 1.0]`.
    pub fn progress(&self, t: f64) -> f64 {
        let dt = t - self.t0;
        if dt <= 0.0 {
            return 0.0;
        }
        let z = (dt.ln() - self.mu) / (self.sigma * SQRT_2);
        (0.5 * (1.0 + erf(z))).clamp(0.0, 1.0)
    }

    /// Instantaneous tangential speed `d * lognormal_pdf(t - t0)` in px/ms.
    pub fn speed(&self, t: f64) -> f64 {
        let dt = t - self.t0;
        if dt <= 0.0 || self.d == 0.0 {
            return 0.0;
        }
        let z = (dt.ln() - self.mu) / self.sigma;
        if z.abs() > 38.0 {
            return 0.0;
        }
        let denom = dt * self.sigma * (2.0 * PI).sqrt();
        if denom <= f64::MIN_POSITIVE {
            return 0.0;
        }
        let value = self.d * (-0.5 * z * z).exp() / denom;
        if value.is_finite() { value } else { 0.0 }
    }

    /// Cancellation-free closed-form displacement `(dx, dy)` at normalized progress `u`.
    pub fn displacement_at_u(&self, u: f64) -> (f64, f64) {
        let half = 0.5 * self.delta_theta * u;
        let mid = self.theta_s + half;
        let chord = self.d * u * sinc(half);
        (chord * mid.cos(), chord * mid.sin())
    }

    /// Time of peak tangential velocity (lognormal mode).
    pub fn peak_time(&self) -> f64 {
        self.t0 + (self.mu - self.sigma * self.sigma).exp()
    }

    /// Time where `progress(t)` reaches `~0.00135`.
    fn start_time(&self) -> f64 {
        self.t0 + (self.mu - START_Z * self.sigma).exp()
    }

    /// Time where `progress(t)` reaches `>= 0.995`.
    pub fn end_time(&self) -> f64 {
        self.t0 + (self.mu + END_Z * self.sigma).exp()
    }
}

fn pick_delta_theta(rng: &mut Rng, profile: &MotorProfile, distance: f64, lo: f64, hi: f64) -> f64 {
    let short_scale = (distance / 60.0).clamp(0.45, 1.0);
    let mag = rng.range(lo, hi) * profile.curvature_scale * short_scale;
    let p_pos = (0.5 + profile.curve_bias).clamp(0.15, 0.85);
    let sign = if rng.unit() < p_pos { 1.0 } else { -1.0 };
    (sign * mag).clamp(-MAX_DELTA_THETA, MAX_DELTA_THETA)
}

/// Plans 1 to 3 overlapping strokes and their shared `t_end <= 720.0` ms for a non-trivial move.
pub(crate) fn plan_strokes(dx: f64, dy: f64, distance: f64, target_width: f64, id: f64, profile: &MotorProfile, rng: &mut Rng) -> (Vec<Stroke>, f64) {
    let jitter = rng.range(0.86, 1.16);
    let t_total = if distance < 12.0 {
        ((35.0 + 6.0 * distance) * jitter).clamp(30.0, 120.0)
    } else {
        ((profile.fitts_a_ms + profile.fitts_b_ms * id) * jitter).clamp(45.0, MAX_DURATION_MS)
    };

    let mut count = 1usize;
    if distance >= 24.0 && id >= 1.2 {
        let base_p2 = (0.15 + 0.1375 * (id - 1.2)).clamp(0.15, 0.70);
        let p2 = (base_p2 + profile.submove_bias).clamp(0.05, 0.85);
        if rng.unit() < p2 {
            count = 2;
            if distance > 180.0 && id > 3.0 && rng.unit() < 0.20 {
                count = 3;
            }
        }
    }

    let (ux, uy) = (dx / distance, dy / distance);
    let (nx, ny) = (-uy, ux);

    // Primary stroke: `sigma >= 0.25` keeps the lognormal mode strictly before 0.5 of `[t0, end_time]`.
    // `delta_theta` in `[0.55, 1.05]` gives a gentle ~7-13.5% arc bow (`D / L = sinc(delta_theta / 2)`).
    let sigma1 = (rng.range(0.28, 0.40) * profile.sigma_scale).clamp(0.25, 0.48);
    let span1: f64 = match count { 1 => 1.0, 2 => 0.76, _ => 0.66 };
    let mu1 = span1.ln() - END_Z * sigma1;
    let dtheta1 = pick_delta_theta(rng, profile, distance, 0.55, 1.05);

    let mut strokes = Vec::with_capacity(count);
    let (mut rem_x, mut rem_y) = (dx, dy);

    if count == 1 {
        strokes.push(Stroke::to_delta(rem_x, rem_y, 0.0, mu1, sigma1, dtheta1));
    } else {
        let overshoot = rng.unit() < 0.35;
        let along_frac = if overshoot { 1.0 + rng.range(0.02, 0.09) } else { 1.0 - rng.range(0.06, 0.18) };
        let along = (distance * along_frac).clamp(distance * 0.78, distance + (distance * 0.10).min(28.0));
        let lat_max = (distance * 0.08).min((target_width * 0.45).max(6.0)).min(28.0);
        let lat = rng.triangular() * lat_max;
        let s1 = Stroke::to_delta(ux * along + nx * lat, uy * along + ny * lat, 0.0, mu1, sigma1, dtheta1);
        let (d1x, d1y) = s1.displacement_at_u(1.0);
        rem_x -= d1x;
        rem_y -= d1y;
        strokes.push(s1);

        let t0_2 = span1 * rng.range(0.52, 0.72);
        let span2 = span1 * rng.range(0.38, 0.52);
        let sigma2 = (rng.range(0.26, 0.38) * profile.sigma_scale).clamp(0.22, 0.48);
        let mu2 = span2.ln() - END_Z * sigma2;
        let dtheta2 = pick_delta_theta(rng, profile, rem_x.hypot(rem_y), 0.15, 0.55);

        if count == 2 {
            strokes.push(Stroke::to_delta(rem_x, rem_y, t0_2, mu2, sigma2, dtheta2));
        } else {
            let frac2 = rng.range(0.65, 0.88);
            let lat2 = rng.triangular() * (rem_x.hypot(rem_y) * 0.22).min(8.0);
            let s2 = Stroke::to_delta(rem_x * frac2 + nx * lat2, rem_y * frac2 + ny * lat2, t0_2, mu2, sigma2, dtheta2);
            let (d2x, d2y) = s2.displacement_at_u(1.0);
            rem_x -= d2x;
            rem_y -= d2y;
            strokes.push(s2);

            let t0_3 = t0_2 + span2 * rng.range(0.52, 0.72);
            let span3 = span2 * rng.range(0.45, 0.65);
            let sigma3 = (rng.range(0.24, 0.36) * profile.sigma_scale).clamp(0.20, 0.48);
            let mu3 = span3.ln() - END_Z * sigma3;
            let dtheta3 = pick_delta_theta(rng, profile, rem_x.hypot(rem_y), 0.10, 0.40);
            strokes.push(Stroke::to_delta(rem_x, rem_y, t0_3, mu3, sigma3, dtheta3));
        }
    }

    // Rescale time uniformly so every stroke completes (`u >= 0.995`) at or before `t_total <= 720 ms`.
    let raw_end = strokes.iter().map(Stroke::end_time).fold(0.0_f64, f64::max);
    let scale = t_total / raw_end;
    let ln_scale = scale.ln();
    for stroke in &mut strokes {
        stroke.t0 *= scale;
        stroke.mu += ln_scale;
    }
    let t_end = strokes.iter().map(Stroke::end_time).fold(0.0_f64, f64::max).min(MAX_DURATION_MS);
    (strokes, t_end)
}

fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn clamp_and_round(point: Point, bounds: Option<(f64, f64)>) -> Point {
    let clamp_axis = |value: f64, max: Option<f64>| {
        let upper = match max {
            Some(m) if m.is_finite() => (m - 1.0).floor().max(0.0),
            _ => f64::INFINITY,
        };
        normalize_zero(value.round().clamp(0.0, upper))
    };
    Point { x: clamp_axis(point.x, bounds.map(|b| b.0)), y: clamp_axis(point.y, bounds.map(|b| b.1)) }
}

/// Samples whole-pixel intermediate pointer positions and pre-event delays (in ms) from `from` to `to`,
/// excluding `from` and `to` (both before and after viewport clamping).
pub fn trajectory_with(from: Point, to: Point, target_width: Option<f64>, bounds: Option<(f64, f64)>, profile: &MotorProfile, rng: &mut Rng) -> Vec<(Point, f64)> {
    if !from.x.is_finite() || !from.y.is_finite() || !to.x.is_finite() || !to.y.is_finite() {
        return Vec::new();
    }
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let distance = dx.hypot(dy);
    if !dx.is_finite() || !dy.is_finite() || !distance.is_finite() || !(2.0..=MAX_DISTANCE_PX).contains(&distance) {
        return Vec::new();
    }

    let profile = profile.clamped();
    let width = target_width.filter(|w| w.is_finite() && *w > 0.0).unwrap_or(40.0).clamp(4.0, 400.0);
    let id = (1.0 + distance / width).log2();
    let (strokes, t_end) = plan_strokes(dx, dy, distance, width, id, &profile, rng);
    if !t_end.is_finite() || !strokes.iter().all(|s| s.d.is_finite() && s.t0.is_finite() && s.mu.is_finite() && s.theta_s.is_finite()) {
        return Vec::new();
    }
    let peak_speed = strokes.iter().map(|s| s.speed(s.peak_time())).fold(1e-9_f64, f64::max);
    let t_start = strokes[0].start_time().min(t_end * 0.25);
    if !t_start.is_finite() || !peak_speed.is_finite() {
        return Vec::new();
    }

    let from_px = clamp_and_round(from, bounds);
    let target_px = clamp_and_round(to, bounds);
    let raw_target_px = Point { x: normalize_zero(to.x.round()), y: normalize_zero(to.y.round()) };

    let (mut prev, mut pending_delay, mut t) = (from_px, 0.0, t_start);
    let mut out = Vec::with_capacity(((t_end - t_start) / profile.sample_ms).ceil() as usize + 2);
    let base_noise = (0.4 + 0.002 * distance).min(1.6) * profile.noise_scale;

    loop {
        let dt = (profile.sample_ms * rng.range(0.70, 1.35)).clamp(6.0, 22.0);
        t += dt;
        if t >= t_end {
            break;
        }
        let (mut x, mut y, mut speed) = (from.x, from.y, 0.0);
        for stroke in &strokes {
            let (sx, sy) = stroke.displacement_at_u(stroke.progress(t));
            x += sx;
            y += sy;
            speed += stroke.speed(t);
        }
        // Harris-Wolpert signal-dependent noise: scales with speed and fades to zero on arrival.
        let v_norm = (speed / peak_speed).clamp(0.0, 1.0);
        let fade = 1.0 - (t / t_end).powi(4);
        let amp = v_norm * base_noise * fade;
        x += rng.triangular() * amp;
        y += rng.triangular() * amp;

        if !x.is_finite() || !y.is_finite() {
            return Vec::new();
        }
        let pt = clamp_and_round(Point { x, y }, bounds);
        pending_delay += dt;
        if !pt.x.is_finite() || !pt.y.is_finite() || !pending_delay.is_finite() {
            return Vec::new();
        }
        if pt == prev {
            continue;
        }
        out.push((pt, pending_delay));
        prev = pt;
        pending_delay = 0.0;
    }

    while out.last().is_some_and(|(p, _)| *p == target_px || *p == raw_target_px) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::human::InputState;

    #[test]
    fn erf_matches_reference_values() {
        let cases = [
            (0.0, 0.0),
            (0.5, 0.520_499_877_8),
            (1.0, 0.842_700_792_9),
            (2.0, 0.995_322_265_0),
            (-1.0, -0.842_700_792_9),
            (5.0, 1.0),
            (-5.0, -1.0),
        ];
        assert_eq!(erf(0.0), 0.0);
        for (x, expected) in cases {
            let got = erf(x);
            assert!((got - expected).abs() < 1e-6, "erf({x}) = {got}, expected {expected}");
            assert_eq!(erf(-x), -got, "odd symmetry failed for {x}");
        }
    }

    #[test]
    fn stroke_to_delta_closes_endpoint_analytically() {
        let dthetas = [0.0, 1e-12, 1e-6, 1e-4, 1e-2, 0.3, -0.8, 1.2];
        let deltas = [(120.0, 45.0), (-210.0, 80.0), (-300.0, -400.0), (250.0, -15.0), (0.0, 0.0), (0.5, -0.25)];
        for dtheta in dthetas {
            for (rx, ry) in deltas {
                let stroke = Stroke::to_delta(rx, ry, 0.0, 4.0, 0.3, dtheta);
                let (dx, dy) = stroke.displacement_at_u(1.0);
                let err = (dx - rx).hypot(dy - ry);
                assert!(err < 1e-9, "dtheta={dtheta} delta=({rx},{ry}) err={err}");
                assert!(stroke.progress(stroke.end_time()) >= 0.995);
            }
        }
    }

    #[test]
    fn trajectory_invariants_and_path_efficiency() {
        let distances = [0.0, 1.0, 2.0, 5.0, 15.0, 50.0, 200.0, 600.0, 1500.0, 3000.0];
        let widths = [None, Some(4.0), Some(12.0), Some(40.0), Some(200.0), Some(400.0)];
        let bounds_list = [
            None,
            Some((1280.0, 720.0)),
            Some((100.0, 100.0)),
            Some((10.0, 10.0)),
            Some((1.0, 1.0)),
            Some((800.5, 600.5)),
        ];
        let mut rng = Rng::new(0x51a7_c0de_2026);
        let mut efficiencies = Vec::new();
        let mut checked = 0usize;

        for (i, &dist) in distances.iter().enumerate() {
            for (j, &width) in widths.iter().enumerate() {
                for (b_idx, &bounds) in bounds_list.iter().enumerate() {
                    for trial in 0..4 {
                        let angle = rng.range(0.0, TAU);
                        let from = match (bounds, trial) {
                            (None, _) => Point { x: 4000.0, y: 4000.0 },
                            (Some(_), 0) => Point { x: 0.0, y: 0.0 },
                            (Some((bw, bh)), 1) => Point { x: bw - 1.0, y: bh - 1.0 },
                            (Some((_bw, bh)), 2) => Point { x: 0.0, y: bh * 0.5 },
                            (Some((bw, bh)), _) => Point { x: bw * 0.5, y: bh * 0.5 },
                        };
                        let to = Point { x: from.x + dist * angle.cos(), y: from.y + dist * angle.sin() };
                        let mut seed = [0u8; 32];
                        seed[0..8].copy_from_slice(&((i * 1000 + j * 100 + b_idx * 10 + trial) as u64).to_le_bytes());
                        let profile = if matches!(trial, 0 | 2) { MotorProfile::default() } else { MotorProfile::from_seed(seed) };

                        let path = trajectory_with(from, to, width, bounds, &profile, &mut rng);
                        checked += 1;

                        if dist < 2.0 {
                            assert!(path.is_empty());
                            continue;
                        }

                        let from_px = clamp_and_round(from, bounds);
                        let target_px = clamp_and_round(to, bounds);
                        let raw_target_px = Point { x: normalize_zero(to.x.round()), y: normalize_zero(to.y.round()) };
                        let mut total_delay = 0.0;
                        for &(p, delay) in &path {
                            assert!(p.x.is_finite() && p.y.is_finite() && delay.is_finite());
                            assert!(delay > 0.0, "non-positive delay {delay}");
                            assert_eq!(p.x.fract(), 0.0, "non-integer x {p:?}");
                            assert_eq!(p.y.fract(), 0.0, "non-integer y {p:?}");
                            assert!(p.x >= 0.0 && p.y >= 0.0, "negative point {p:?}");
                            if let Some((bw, bh)) = bounds {
                                assert!(p.x <= (bw - 1.0).floor().max(0.0), "{p:?} exceeds {bounds:?}");
                                assert!(p.y <= (bh - 1.0).floor().max(0.0), "{p:?} exceeds {bounds:?}");
                            }
                            total_delay += delay;
                        }
                        assert!(total_delay <= 750.0, "total_delay={total_delay} > 750");
                        assert!(path.windows(2).all(|w| w[0].0 != w[1].0), "duplicate consecutive points: {path:?}");
                        if let Some(&(first, _)) = path.first() {
                            assert_ne!(first, from_px, "leading duplicate of from_px");
                        }
                        if let Some(&(last, _)) = path.last() {
                            assert_ne!(last, target_px, "trailing duplicate of target_px");
                            assert_ne!(last, raw_target_px, "trailing duplicate of raw_target_px");
                        }

                        if bounds.is_none() && dist >= 40.0 {
                            let mut length = 0.0;
                            let mut prev = from;
                            for &(p, _) in &path {
                                length += (p.x - prev.x).hypot(p.y - prev.y);
                                prev = p;
                            }
                            length += (to.x - prev.x).hypot(to.y - prev.y);
                            assert!(length / dist <= 1.5, "L/D = {} for dist={dist}", length / dist);
                            efficiencies.push(dist / length);
                        }
                    }
                }
            }
        }
        assert!(checked >= 1000);
        efficiencies.sort_by(f64::total_cmp);
        let median = efficiencies[efficiencies.len() / 2];
        assert!((0.80..=0.985).contains(&median), "median path efficiency {median} outside [0.80, 0.985]");

        // Non-finite inputs return empty safely.
        let profile = MotorProfile::default();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(trajectory_with(Point { x: bad, y: 0.0 }, Point { x: 10.0, y: 10.0 }, None, None, &profile, &mut rng).is_empty());
            assert!(trajectory_with(Point { x: 0.0, y: 0.0 }, Point { x: 10.0, y: bad }, None, None, &profile, &mut rng).is_empty());
        }
    }

    #[test]
    fn fitts_scaling_makes_harder_moves_slower() {
        let profile = MotorProfile::default();
        let mut hard_sum = 0.0;
        let mut easy_sum = 0.0;
        for seed in 1..=100u64 {
            let mut rng = Rng::new(seed);
            let hard = trajectory_with(Point { x: 100.0, y: 100.0 }, Point { x: 900.0, y: 100.0 }, Some(12.0), None, &profile, &mut rng);
            let easy = trajectory_with(Point { x: 100.0, y: 100.0 }, Point { x: 180.0, y: 100.0 }, Some(100.0), None, &profile, &mut rng);
            hard_sum += hard.iter().map(|(_, d)| d).sum::<f64>();
            easy_sum += easy.iter().map(|(_, d)| d).sum::<f64>();
        }
        assert!(hard_sum > easy_sum * 2.0, "expected hard ({hard_sum}) >> easy ({easy_sum})");
    }

    #[test]
    fn primary_stroke_is_right_skewed_and_high_id_adds_submovements() {
        let profile = MotorProfile::default();
        let mut rng = Rng::new(99);
        let mut multi = 0usize;
        let id_high = (1.0 + 600.0_f64 / 12.0).log2();
        for _ in 0..200 {
            let (strokes, t_end) = plan_strokes(600.0, 0.0, 600.0, 12.0, id_high, &profile, &mut rng);
            assert!(t_end <= MAX_DURATION_MS);
            let s0 = &strokes[0];
            let peak_frac = (s0.peak_time() - s0.t0) / (s0.end_time() - s0.t0);
            assert!(peak_frac < 0.5, "primary stroke peak_frac={peak_frac} >= 0.5");
            if strokes.len() >= 2 {
                multi += 1;
            }
            for s in &strokes {
                assert!(s.progress(t_end) >= 0.995);
            }
        }
        assert!((80..=180).contains(&multi), "expected frequent submovements on high ID, got {multi}/200");

        let id_short = (1.0 + 8.0_f64 / 40.0).log2();
        for _ in 0..100 {
            let (strokes, _) = plan_strokes(8.0, 0.0, 8.0, 40.0, id_short, &profile, &mut rng);
            assert_eq!(strokes.len(), 1);
        }
    }

    fn assert_profile_in_bounds(p: &MotorProfile) {
        assert!((55.0..=105.0).contains(&p.fitts_a_ms));
        assert!((65.0..=120.0).contains(&p.fitts_b_ms));
        assert!((0.82..=1.22).contains(&p.sigma_scale));
        assert!((0.70..=1.35).contains(&p.curvature_scale));
        assert!((-0.35..=0.35).contains(&p.curve_bias));
        assert!((-0.12..=0.12).contains(&p.submove_bias));
        assert!((0.65..=1.35).contains(&p.noise_scale));
        assert!((9.0..=15.0).contains(&p.sample_ms));
        assert!((0.80..=1.25).contains(&p.click_hold_scale));
    }

    #[test]
    fn motor_profile_is_deterministic_bounded_and_correlated() {
        let mut s1 = [0u8; 32];
        let mut s2 = [0u8; 32];
        s1[31] = 1;
        s2[31] = 2;
        assert_eq!(MotorProfile::from_seed(s1), MotorProfile::from_seed(s1));
        assert_ne!(MotorProfile::from_seed(s1), MotorProfile::from_seed(s2));

        let mut a_vals = Vec::with_capacity(500);
        let mut b_vals = Vec::with_capacity(500);
        for i in 0..500u64 {
            let mut seed = [0u8; 32];
            seed[0..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes());
            seed[24..32].copy_from_slice(&i.to_le_bytes());
            let p = MotorProfile::from_seed(seed);
            assert_profile_in_bounds(&p);
            assert_profile_in_bounds(&p.with_session_drift(i + 1));
            a_vals.push(p.fitts_a_ms);
            b_vals.push(p.fitts_b_ms);
        }
        let mean_a = a_vals.iter().sum::<f64>() / a_vals.len() as f64;
        let mean_b = b_vals.iter().sum::<f64>() / b_vals.len() as f64;
        let cov: f64 = a_vals.iter().zip(&b_vals).map(|(a, b)| (a - mean_a) * (b - mean_b)).sum();
        let var_a: f64 = a_vals.iter().map(|a| (a - mean_a).powi(2)).sum();
        let var_b: f64 = b_vals.iter().map(|b| (b - mean_b).powi(2)).sum();
        let corr = cov / (var_a * var_b).sqrt();
        assert!(corr > 0.5, "expected positive correlation between fitts_a and fitts_b, got {corr}");
    }

    #[test]
    fn input_state_motor_seed_switches_stays_stable_and_resets() {
        let mut state = InputState::default();
        assert_eq!(state.motor_profile(), MotorProfile::default());

        let seed_a = [0x11; 32];
        let seed_b = [0x22; 32];
        state.set_motor_seed(Some(seed_a));
        let profile_a = state.motor_profile();
        assert_ne!(profile_a, MotorProfile::default());

        state.set_motor_seed(Some(seed_a));
        assert_eq!(state.motor_profile(), profile_a);

        state.set_motor_seed(Some(seed_b));
        assert_ne!(state.motor_profile(), profile_a);

        state.set_motor_seed(None);
        assert_eq!(state.motor_profile(), MotorProfile::default());
    }

    #[test]
    fn trajectory_rejects_overflow_and_handles_non_finite_bounds() {
        let profile = MotorProfile::default();
        let mut rng = Rng::new(0x0f10_0001_2026);
        let overflow_cases = [
            (Point { x: 0.0, y: 0.0 }, Point { x: f64::MAX, y: 0.0 }),
            (Point { x: -f64::MAX, y: 0.0 }, Point { x: f64::MAX, y: 0.0 }),
            (Point { x: 0.0, y: 0.0 }, Point { x: 1e100, y: 1e100 }),
            (Point { x: 0.0, y: 0.0 }, Point { x: MAX_DISTANCE_PX + 1.0, y: 0.0 }),
        ];
        for (from, to) in overflow_cases {
            assert!(trajectory_with(from, to, None, None, &profile, &mut rng).is_empty(), "{from:?} -> {to:?}");
        }

        let from = Point { x: 10.0, y: 10.0 };
        let to = Point { x: 200.0, y: 200.0 };
        for bounds in [Some((f64::NAN, 100.0)), Some((f64::INFINITY, 100.0)), Some((100.0, f64::NEG_INFINITY))] {
            let path = trajectory_with(from, to, None, bounds, &profile, &mut rng);
            assert!(!path.is_empty(), "expected finite path for {bounds:?}");
            let (bw, bh) = bounds.unwrap();
            for (p, delay) in path {
                assert!(p.x.is_finite() && p.y.is_finite() && delay.is_finite() && delay > 0.0);
                assert!(p.x >= 0.0 && p.y >= 0.0 && p.x.fract() == 0.0 && p.y.fract() == 0.0);
                if bw.is_finite() {
                    assert!(p.x <= (bw - 1.0).floor().max(0.0));
                }
                if bh.is_finite() {
                    assert!(p.y <= (bh - 1.0).floor().max(0.0));
                }
            }
        }
    }

    #[test]
    fn trajectory_release_timing() {
        let profile = MotorProfile::default();
        let mut rng = Rng::new(0xbe4c_4000_2026);
        let moves = 10_000usize;
        let mut total_points = 0usize;
        let started = std::time::Instant::now();
        for i in 0..moves {
            let dist = 20.0 + ((i * 97) % 1181) as f64;
            let angle = (i as f64) * 0.7;
            let from = Point { x: 1500.0, y: 1500.0 };
            let to = Point { x: from.x + dist * angle.cos(), y: from.y + dist * angle.sin() };
            let path = trajectory_with(from, to, Some(32.0), Some((3000.0, 3000.0)), &profile, &mut rng);
            total_points += path.len();
        }
        let us_per_move = started.elapsed().as_secs_f64() * 1e6 / moves as f64;
        assert!(total_points > moves);
        eprintln!("BENCH_MOTOR: {us_per_move:.2} us/move");
    }
}
