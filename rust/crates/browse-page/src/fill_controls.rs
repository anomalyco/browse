//! Trusted pointer and keyboard `fill` for `<input type="range">` and temporal inputs (`date`, `time`,
//! `datetime-local`, `month`, `week`) when human input and a native keyboard driver are active.
//!
//! Unsupported, disabled, read-only, malformed, or mismatched inputs return `Ok(None)` so `actions::prepare_fill`
//! falls back to the standard helper and preserves its exact validation errors and values.

use anyhow::Result;
use browse_core::Arg as DriverArg;
use serde_json::{Value, json};

use crate::human::Point;
use crate::input::Input;
use crate::page::{Element, TabPage, v};

/// Maximum discrete arrow-key nudges after clicking a `<input type="range">` track.
const MAX_RANGE_NUDGES: usize = 8;
/// Approximate half-width of a default browser slider thumb in CSS pixels.
const THUMB_HALF_PX: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect { x: f64, y: f64, width: f64, height: f64 }

impl Rect {
    fn is_visible(self) -> bool {
        [self.x, self.y, self.width, self.height].iter().all(|n| n.is_finite()) && self.width > 0.0 && self.height > 0.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum RangeStep { Any, Discrete(f64) }

impl RangeStep {
    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("any") {
            return Self::Any;
        }
        match trimmed.parse::<f64>() {
            Ok(step) if step.is_finite() && step > 0.0 => Self::Discrete(step),
            _ => Self::Discrete(1.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RangeControl {
    disabled: bool,
    value: String,
    min: f64,
    max: f64,
    step: RangeStep,
    rect: Rect,
    vertical: bool,
    rtl: bool,
    bottom_to_top: bool,
}

impl RangeControl {
    fn track_point(&self, target: f64) -> Point {
        let frac = ((target - self.min) / (self.max - self.min)).clamp(0.0, 1.0);
        if self.vertical {
            let inset = (self.rect.height * 0.25).min(THUMB_HALF_PX);
            let t = if self.bottom_to_top { 1.0 - frac } else { frac };
            Point { x: self.rect.x + self.rect.width * 0.5, y: self.rect.y + inset + t * (self.rect.height - 2.0 * inset) }
        } else {
            let inset = (self.rect.width * 0.25).min(THUMB_HALF_PX);
            let t = if self.rtl { 1.0 - frac } else { frac };
            Point { x: self.rect.x + inset + t * (self.rect.width - 2.0 * inset), y: self.rect.y + self.rect.height * 0.5 }
        }
    }

    fn nudge_keys(&self) -> (&'static str, &'static str) {
        match (self.vertical, self.bottom_to_top, self.rtl) {
            (true, true, _) => ("ArrowUp", "ArrowDown"),
            (true, false, _) => ("ArrowDown", "ArrowUp"),
            (false, _, true) => ("ArrowLeft", "ArrowRight"),
            (false, _, false) => ("ArrowRight", "ArrowLeft"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemporalKind { Date, Time, DateTimeLocal, Month, Week }

impl TemporalKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "date" => Some(Self::Date),
            "time" => Some(Self::Time),
            "datetime-local" => Some(Self::DateTimeLocal),
            "month" => Some(Self::Month),
            "week" => Some(Self::Week),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateOrder { Mdy, Dmy, Ymd }

impl DateOrder {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "mdy" => Some(Self::Mdy),
            "dmy" => Some(Self::Dmy),
            "ymd" => Some(Self::Ymd),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimePrecision { Minute, Second, Millisecond }

impl TimePrecision {
    fn from_step(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() { return Some(Self::Minute); }
        if trimmed.eq_ignore_ascii_case("any") { return None; }
        let Ok(step) = trimmed.parse::<f64>() else { return Some(Self::Minute); };
        if !step.is_finite() || step <= 0.0 { return Some(Self::Minute); }
        if (step - step.round()).abs() > 1e-9 {
            Some(Self::Millisecond)
        } else if step.round() % 60.0 != 0.0 {
            Some(Self::Second)
        } else {
            Some(Self::Minute)
        }
    }

    fn segments(self, hour12: bool) -> usize {
        let base = match self { Self::Minute => 2, Self::Second => 3, Self::Millisecond => 4 };
        base + usize::from(hour12)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TemporalLocale {
    date_order: Option<DateOrder>,
    hour12: bool,
    time_precision: Option<TimePrecision>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TemporalControl {
    kind: TemporalKind,
    disabled: bool,
    read_only: bool,
    value: String,
    bad_input: bool,
    locale: TemporalLocale,
}

struct ControlValue {
    value: String,
    bad_input: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum InspectedControl { Disconnected, Range(RangeControl), Temporal(TemporalControl) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemporalValue {
    Clear(TemporalKind),
    Date { year: u16, month: u8, day: u8 },
    Time { hour: u8, minute: u8, second: Option<u8>, ms: Option<u16> },
    DateTimeLocal { year: u16, month: u8, day: u8, hour: u8, minute: u8, second: Option<u8>, ms: Option<u16> },
    Month { year: u16, month: u8 },
    Week { year: u16, week: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyAction { Text(String), Press(&'static str) }

/// Attempts to fill a `range` or temporal `<input>` using real pointer and key events.
/// Caller must gate on `input.human() && page.driver().native_keyboard()`.
pub(crate) async fn try_fill(page: &TabPage, input: &mut Input<'_>, element: &Element, point: Option<Point>, text: &str) -> Result<Option<Value>> {
    let Some(control) = inspect_control(page, element).await else { return Ok(None); };
    // Trim only ASCII whitespace: Rust's `str::trim` also strips U+0085 (NEL), which JS `String.prototype.trim` keeps.
    // Leading or trailing non-ASCII whitespace fails strict parsing below and falls back to the standard helper.
    let expected = text.trim_ascii();
    match control {
        InspectedControl::Disconnected => Ok(Some(json!("error:notconnected"))),
        InspectedControl::Range(info) => fill_range(page, input, element, point, &info, expected).await,
        InspectedControl::Temporal(info) => fill_temporal(page, input, element, &info, expected).await,
    }
}

async fn fill_range(page: &TabPage, input: &mut Input<'_>, element: &Element, point: Option<Point>, info: &RangeControl, expected: &str) -> Result<Option<Value>> {
    if info.disabled { return Ok(None); }
    let Some(target) = parse_range_target(expected) else { return Ok(None); };
    if target < info.min || target > info.max { return Ok(None); }
    if info.value == expected {
        if !focus_control(page, element).await || left_page(page, element) { return Ok(None); }
        let Some(after_focus) = read_value(page, element).await else { return Ok(None); };
        if after_focus == expected { return Ok(Some(json!("done"))); }
    }
    let RangeStep::Discrete(step) = info.step else { return Ok(None); };
    let steps_from_base = (target - info.min) / step;
    if !steps_from_base.is_finite() || (steps_from_base - steps_from_base.round()).abs() > 1e-6 {
        return Ok(None);
    }
    let Some(from) = point else { return Ok(None); };
    if info.max <= info.min || !info.rect.is_visible() { return Ok(None); }

    let local = info.track_point(target);
    let Ok((page_point, chain)) = page.offset_to_page(element, local).await else { return Ok(None); };
    if !is_point_on_target(page, element, local, &chain).await { return Ok(None); }

    input.retarget_expected_point(element, from, page_point, local);
    input.mark_aimed(page_point);
    input.click(page_point, "left", 1).await?;
    if left_page(page, element) { return Ok(Some(json!("done"))); }

    let Some(mut current_str) = read_value(page, element).await else {
        return Ok(left_page(page, element).then(|| json!("done")));
    };
    if current_str == expected { return Ok(Some(json!("done"))); }
    if !is_focused(page, element).await && !focus_control(page, element).await { return Ok(None); }

    // Endpoints can sit slightly past the assumed thumb inset on wide-range sliders; jump directly with Home/End.
    if target == info.min || target == info.max {
        if !wait_for_focused_key(page, input, element).await { return Ok(None); }
        input.press(if target == info.min { "Home" } else { "End" }).await?;
        if left_page(page, element) { return Ok(Some(json!("done"))); }
        return Ok((read_value(page, element).await.as_deref() == Some(expected)).then(|| json!("done")));
    }

    let Ok(mut current) = current_str.parse::<f64>() else { return Ok(None); };
    let initial_steps = ((target - current) / step).abs().round();
    if !initial_steps.is_finite() || initial_steps > MAX_RANGE_NUDGES as f64 { return Ok(None); }

    let (mut inc_key, mut dec_key) = info.nudge_keys();
    let mut flipped = false;
    for _ in 0..MAX_RANGE_NUDGES {
        if current == target { break; }
        if !wait_for_focused_key(page, input, element).await { return Ok(None); }
        input.press(if target > current { inc_key } else { dec_key }).await?;
        if left_page(page, element) { return Ok(Some(json!("done"))); }
        let Some(next_str) = read_value(page, element).await else {
            return Ok(left_page(page, element).then(|| json!("done")));
        };
        if next_str == expected { return Ok(Some(json!("done"))); }
        if next_str == current_str { break; }
        let Ok(next) = next_str.parse::<f64>() else { break; };
        if (target - next).abs() > (target - current).abs() {
            if flipped { break; }
            std::mem::swap(&mut inc_key, &mut dec_key);
            flipped = true;
        }
        current_str = next_str;
        current = next;
    }
    Ok(None)
}

async fn fill_temporal(page: &TabPage, input: &mut Input<'_>, element: &Element, info: &TemporalControl, expected: &str) -> Result<Option<Value>> {
    if info.disabled || info.read_only { return Ok(None); }
    let Some(parsed) = parse_temporal(info.kind, expected) else { return Ok(None); };
    let mut focused = false;
    if info.value == expected && !info.bad_input {
        if !focus_control(page, element).await || left_page(page, element) { return Ok(None); }
        let Some(after_focus) = read_control_value(page, element).await else { return Ok(None); };
        if after_focus.value == expected && !after_focus.bad_input {
            return Ok(Some(json!("done")));
        }
        focused = true;
    }
    let Some(plan) = plan_temporal_keys(parsed, info.locale) else { return Ok(None); };
    if !focused && !focus_control(page, element).await { return Ok(None); }

    if !send_temporal_plan(page, input, element, &plan).await? {
        return Ok(None);
    }
    if left_page(page, element) { return Ok(None); }
    match read_control_value(page, element).await {
        Some(state) if !left_page(page, element) && state.value == expected && !state.bad_input => Ok(Some(json!("done"))),
        _ => Ok(None),
    }
}

/// Sends every key in `plan` individually, awaiting the inter-key delay and then verifying before each key that
/// `element` still holds focus in its original document with no blocking dialog. Returns `Ok(false)` without sending
/// remaining keys if focus moved or the document changed mid-sequence.
async fn send_temporal_plan(page: &TabPage, input: &mut Input<'_>, element: &Element, plan: &[KeyAction]) -> Result<bool> {
    let mut buf = [0u8; 4];
    for action in plan {
        match action {
            KeyAction::Text(chars) => {
                for ch in chars.chars() {
                    if !wait_for_focused_key(page, input, element).await {
                        return Ok(false);
                    }
                    input.type_text(ch.encode_utf8(&mut buf), 0.0).await?;
                }
            }
            KeyAction::Press(key) => {
                if !wait_for_focused_key(page, input, element).await {
                    return Ok(false);
                }
                input.press(key).await?;
            }
        }
    }
    Ok(true)
}

/// Parses a canonical, finite decimal string (no `+`, leading zeros, trailing fractional zeros, `-0`, or exponent)
/// so non-canonical inputs fall through to the standard helper without spurious clicks.
fn parse_range_target(raw: &str) -> Option<f64> {
    let (neg, body) = raw.strip_prefix('-').map_or((false, raw), |rest| (true, rest));
    let (int_part, frac_part) = body.split_once('.').map_or((body, None), |(i, f)| (i, Some(f)));
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) { return None; }
    if int_part.len() > 1 && int_part.starts_with('0') { return None; }
    if let Some(frac) = frac_part
        && (frac.is_empty() || frac.ends_with('0') || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if neg && int_part == "0" && frac_part.is_none() { return None; }
    raw.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_finite_or(raw: &str, default: f64) -> f64 {
    raw.trim().parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(default)
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) { return None; }
    bytes.iter().try_fold(0u16, |acc, &b| acc.checked_mul(10)?.checked_add(u16::from(b - b'0')))
}

fn days_in_month(year: u16, month: u8) -> u8 {
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn iso_weeks_in_year(year: u16) -> u8 {
    let p = |y: u32| (y + y / 4 - y / 100 + y / 400) % 7;
    let y = u32::from(year);
    if p(y) == 4 || p(y - 1) == 3 { 53 } else { 52 }
}

fn parse_year(bytes: &[u8]) -> Option<u16> {
    parse_ascii_digits(bytes).filter(|y| (1000..=9999).contains(y))
}

fn parse_date_parts(raw: &str) -> Option<(u16, u8, u8)> {
    let b = raw.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' { return None; }
    let year = parse_year(&b[0..4])?;
    let month = u8::try_from(parse_ascii_digits(&b[5..7])?).ok()?;
    let day = u8::try_from(parse_ascii_digits(&b[8..10])?).ok()?;
    ((1..=12).contains(&month) && (1..=days_in_month(year, month)).contains(&day)).then_some((year, month, day))
}

fn parse_time_parts(raw: &str) -> Option<(u8, u8, Option<u8>, Option<u16>)> {
    let b = raw.as_bytes();
    if !matches!(b.len(), 5 | 8 | 12) || b[2] != b':' { return None; }
    let hour = u8::try_from(parse_ascii_digits(&b[0..2])?).ok().filter(|&h| h <= 23)?;
    let minute = u8::try_from(parse_ascii_digits(&b[3..5])?).ok().filter(|&m| m <= 59)?;
    let second = if b.len() >= 8 {
        if b[5] != b':' { return None; }
        Some(u8::try_from(parse_ascii_digits(&b[6..8])?).ok().filter(|&s| s <= 59)?)
    } else {
        None
    };
    let ms = if b.len() == 12 {
        if b[8] != b'.' { return None; }
        Some(parse_ascii_digits(&b[9..12]).filter(|&m| m <= 999)?)
    } else {
        None
    };
    Some((hour, minute, second, ms))
}

fn parse_temporal(kind: TemporalKind, raw: &str) -> Option<TemporalValue> {
    if raw.is_empty() { return Some(TemporalValue::Clear(kind)); }
    match kind {
        TemporalKind::Date => {
            let (year, month, day) = parse_date_parts(raw)?;
            Some(TemporalValue::Date { year, month, day })
        }
        TemporalKind::Time => {
            let (hour, minute, second, ms) = parse_time_parts(raw)?;
            Some(TemporalValue::Time { hour, minute, second, ms })
        }
        TemporalKind::DateTimeLocal => {
            let (date_raw, time_raw) = raw.split_once('T')?;
            let (year, month, day) = parse_date_parts(date_raw)?;
            let (hour, minute, second, ms) = parse_time_parts(time_raw)?;
            Some(TemporalValue::DateTimeLocal { year, month, day, hour, minute, second, ms })
        }
        TemporalKind::Month => {
            let b = raw.as_bytes();
            if b.len() != 7 || b[4] != b'-' { return None; }
            let year = parse_year(&b[0..4])?;
            let month = u8::try_from(parse_ascii_digits(&b[5..7])?).ok()?;
            (1..=12).contains(&month).then_some(TemporalValue::Month { year, month })
        }
        TemporalKind::Week => {
            let b = raw.as_bytes();
            if b.len() != 8 || b[4] != b'-' || b[5] != b'W' { return None; }
            let year = parse_year(&b[0..4])?;
            let week = u8::try_from(parse_ascii_digits(&b[6..8])?).ok()?;
            (1..=iso_weeks_in_year(year)).contains(&week).then_some(TemporalValue::Week { year, week })
        }
    }
}

fn push_rewind(plan: &mut Vec<KeyAction>, segments: usize) {
    plan.extend(std::iter::repeat_n(KeyAction::Press("ArrowLeft"), segments.saturating_sub(1)));
}

fn push_date_keys(plan: &mut Vec<KeyAction>, order: DateOrder, year: u16, month: u8, day: u8, has_following: bool) {
    // Blink's year field accepts up to 6 digits (275760), so a 4-digit year does not auto-advance to a later segment.
    match order {
        DateOrder::Mdy => {
            plan.push(KeyAction::Text(format!("{month:02}{day:02}{year:04}")));
            if has_following { plan.push(KeyAction::Press("ArrowRight")); }
        }
        DateOrder::Dmy => {
            plan.push(KeyAction::Text(format!("{day:02}{month:02}{year:04}")));
            if has_following { plan.push(KeyAction::Press("ArrowRight")); }
        }
        DateOrder::Ymd => {
            plan.push(KeyAction::Text(format!("{year:04}")));
            plan.push(KeyAction::Press("ArrowRight"));
            plan.push(KeyAction::Text(format!("{month:02}{day:02}")));
        }
    }
}

fn push_time_keys(plan: &mut Vec<KeyAction>, precision: TimePrecision, hour12: bool, hour: u8, minute: u8, second: Option<u8>, ms: Option<u16>) -> Option<()> {
    let matches_precision = matches!(
        (precision, second, ms),
        (TimePrecision::Minute, None, None) | (TimePrecision::Second, Some(_), None) | (TimePrecision::Millisecond, Some(_), Some(_))
    );
    if !matches_precision { return None; }
    let (display_hour, meridiem) = if hour12 {
        match hour {
            0 => (12, Some("a")),
            1..=11 => (hour, Some("a")),
            12 => (12, Some("p")),
            13..=23 => (hour - 12, Some("p")),
            _ => return None,
        }
    } else {
        (hour, None)
    };
    let mut digits = format!("{display_hour:02}{minute:02}");
    if let Some(s) = second { digits.push_str(&format!("{s:02}")); }
    if let Some(millis) = ms { digits.push_str(&format!("{millis:03}")); }
    if let Some(period) = meridiem { digits.push_str(period); }
    plan.push(KeyAction::Text(digits));
    Some(())
}

fn push_month_spin(plan: &mut Vec<KeyAction>, month: u8) {
    // Clearing and stepping from empty works for both symbolic (localized name) and numeric month spinbuttons.
    plan.push(KeyAction::Press("Backspace"));
    let (key, count) = if month <= 6 { ("ArrowUp", month) } else { ("ArrowDown", 13 - month) };
    plan.extend(std::iter::repeat_n(KeyAction::Press(key), usize::from(count)));
}

fn plan_temporal_keys(value: TemporalValue, locale: TemporalLocale) -> Option<Vec<KeyAction>> {
    let mut plan = Vec::new();
    match value {
        TemporalValue::Clear(kind) => {
            let segments = match kind {
                TemporalKind::Date => 3,
                TemporalKind::Month | TemporalKind::Week => 2,
                TemporalKind::Time => locale.time_precision?.segments(locale.hour12),
                TemporalKind::DateTimeLocal => 3 + locale.time_precision?.segments(locale.hour12),
            };
            push_rewind(&mut plan, segments);
            for i in 0..segments {
                plan.push(KeyAction::Press("Backspace"));
                if i + 1 < segments { plan.push(KeyAction::Press("ArrowRight")); }
            }
        }
        TemporalValue::Date { year, month, day } => {
            push_rewind(&mut plan, 3);
            push_date_keys(&mut plan, locale.date_order?, year, month, day, false);
        }
        TemporalValue::Time { hour, minute, second, ms } => {
            let precision = locale.time_precision?;
            push_rewind(&mut plan, precision.segments(locale.hour12));
            push_time_keys(&mut plan, precision, locale.hour12, hour, minute, second, ms)?;
        }
        TemporalValue::DateTimeLocal { year, month, day, hour, minute, second, ms } => {
            let (order, precision) = (locale.date_order?, locale.time_precision?);
            push_rewind(&mut plan, 3 + precision.segments(locale.hour12));
            push_date_keys(&mut plan, order, year, month, day, true);
            push_time_keys(&mut plan, precision, locale.hour12, hour, minute, second, ms)?;
        }
        TemporalValue::Month { year, month } => {
            let order = locale.date_order?;
            push_rewind(&mut plan, 2);
            if order == DateOrder::Ymd {
                plan.push(KeyAction::Text(format!("{year:04}")));
                plan.push(KeyAction::Press("ArrowRight"));
                push_month_spin(&mut plan, month);
            } else {
                push_month_spin(&mut plan, month);
                plan.push(KeyAction::Press("ArrowRight"));
                plan.push(KeyAction::Text(format!("{year:04}")));
            }
        }
        TemporalValue::Week { year, week } => {
            let order = locale.date_order?;
            push_rewind(&mut plan, 2);
            if order == DateOrder::Ymd {
                plan.push(KeyAction::Text(format!("{year:04}")));
                plan.push(KeyAction::Press("ArrowRight"));
                plan.push(KeyAction::Text(format!("{week:02}")));
            } else {
                plan.push(KeyAction::Text(format!("{week:02}{year:04}")));
            }
        }
    }
    Some(plan)
}

async fn inspect_control(page: &TabPage, element: &Element) -> Option<InspectedControl> {
    const DECLARATION: &str = r#"function (element) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected) return { disconnected: true };
        if (!(target instanceof HTMLInputElement)) return null;
        const type = typeof target.type === "string" ? target.type.toLowerCase() : "";
        if (!["range", "date", "time", "datetime-local", "month", "week"].includes(type)) return null;
        const disabled = target.matches(":disabled");
        const readOnly = !!target.readOnly;
        const value = target.value;
        if (type === "range") {
            const rect = target.getBoundingClientRect();
            const style = getComputedStyle(target);
            const wm = (style.writingMode || "").toLowerCase();
            const appearance = (style.appearance || style.webkitAppearance || "").toLowerCase();
            const orient = (target.getAttribute("orient") || "").toLowerCase();
            const vertical = wm.startsWith("vertical") || wm.startsWith("sideways") || appearance === "slider-vertical" || orient === "vertical";
            const rtl = (style.direction || "").toLowerCase() === "rtl";
            const bottomToTop = vertical && (appearance === "slider-vertical" || orient === "vertical" || rtl || wm === "sideways-lr");
            return { type, disabled, readOnly, value, min: target.min, max: target.max, step: target.step, rect: { x: rect.left, y: rect.top, width: rect.width, height: rect.height }, vertical, rtl, bottomToTop };
        }
        const lang = (navigator.language || "").trim() || undefined;
        let dateOrder = null;
        let hour12 = false;
        try {
            const parts = new Intl.DateTimeFormat(lang, { year: "numeric", month: "2-digit", day: "2-digit" }).formatToParts(new Date(2024, 10, 25));
            dateOrder = parts.filter((p) => p.type === "year" || p.type === "month" || p.type === "day").map((p) => p.type[0]).join("");
        } catch {}
        try {
            hour12 = !!new Intl.DateTimeFormat(lang, { hour: "numeric" }).resolvedOptions().hour12;
        } catch {}
        const badInput = target.validity?.badInput === true;
        return { type, disabled, readOnly, value, badInput, step: target.step, dateOrder, hour12 };
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    let info = page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true).await.ok()?;
    if info.get("disconnected").and_then(Value::as_bool) == Some(true) {
        return Some(InspectedControl::Disconnected);
    }
    let kind_str = info.get("type")?.as_str()?;
    let disabled = info.get("disabled")?.as_bool()?;
    let read_only = info.get("readOnly")?.as_bool()?;
    let value = info.get("value")?.as_str()?.to_string();
    let step_raw = info.get("step").and_then(Value::as_str).unwrap_or("");
    if kind_str == "range" {
        let min = parse_finite_or(info.get("min").and_then(Value::as_str).unwrap_or(""), 0.0);
        let max = parse_finite_or(info.get("max").and_then(Value::as_str).unwrap_or(""), 100.0).max(min);
        let r = info.get("rect")?;
        let rect = Rect { x: r.get("x")?.as_f64()?, y: r.get("y")?.as_f64()?, width: r.get("width")?.as_f64()?, height: r.get("height")?.as_f64()? };
        return Some(InspectedControl::Range(RangeControl {
            disabled,
            value,
            min,
            max,
            step: RangeStep::parse(step_raw),
            rect,
            vertical: info.get("vertical").and_then(Value::as_bool).unwrap_or(false),
            rtl: info.get("rtl").and_then(Value::as_bool).unwrap_or(false),
            bottom_to_top: info.get("bottomToTop").and_then(Value::as_bool).unwrap_or(false),
        }));
    }
    let kind = TemporalKind::parse(kind_str)?;
    let bad_input = info.get("badInput")?.as_bool()?;
    let locale = TemporalLocale {
        date_order: info.get("dateOrder").and_then(Value::as_str).and_then(DateOrder::parse),
        hour12: info.get("hour12").and_then(Value::as_bool).unwrap_or(false),
        time_precision: TimePrecision::from_step(step_raw),
    };
    Some(InspectedControl::Temporal(TemporalControl { kind, disabled, read_only, value, bad_input, locale }))
}

async fn read_control_value(page: &TabPage, element: &Element) -> Option<ControlValue> {
    if !same_document(page, element) {
        return None;
    }
    const DECLARATION: &str = r#"function (element) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected || !(target instanceof HTMLInputElement)) return null;
        return { value: target.value, badInput: target.validity?.badInput === true };
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    let info = page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true).await.ok()?;
    Some(ControlValue {
        value: info.get("value")?.as_str()?.to_string(),
        bad_input: info.get("badInput")?.as_bool()?,
    })
}

async fn read_value(page: &TabPage, element: &Element) -> Option<String> {
    read_control_value(page, element).await.map(|state| state.value)
}

async fn is_focused(page: &TabPage, element: &Element) -> bool {
    let require_doc_focus = element.frame != page.main_frame();
    page.call_element(element, "isFocused", vec![v(require_doc_focus)], false).await.ok().and_then(|val| val.as_bool()).unwrap_or(false)
}

async fn is_focused_on_same_document(page: &TabPage, element: &Element) -> bool {
    !left_page(page, element) && is_focused(page, element).await && !left_page(page, element)
}

async fn wait_for_focused_key(page: &TabPage, input: &mut Input<'_>, element: &Element) -> bool {
    if left_page(page, element) {
        return false;
    }
    input.wait_key_gap().await;
    is_focused_on_same_document(page, element).await
}

async fn focus_control(page: &TabPage, element: &Element) -> bool {
    const DECLARATION: &str = r#"function (element) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected) return false;
        target.focus({ preventScroll: true });
        return true;
    }"#;
    let args = [DriverArg::Ref(element.handle.clone())];
    let ok = page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true).await.ok().and_then(|val| val.as_bool()).unwrap_or(false);
    ok && is_focused(page, element).await
}

async fn is_point_on_target(page: &TabPage, element: &Element, local: Point, chain: &[(Element, Point)]) -> bool {
    const DECLARATION: &str = r#"function (element, x, y) {
        const target = this.inj.retarget(element, "follow-label");
        if (!target || !target.isConnected) return false;
        const win = target.ownerDocument.defaultView;
        if (!win || x < 0 || y < 0 || x >= win.innerWidth || y >= win.innerHeight) return false;
        let hit = target.ownerDocument.elementFromPoint(x, y);
        while (hit && hit !== target && hit.shadowRoot) {
            const inner = hit.shadowRoot.elementFromPoint(x, y);
            if (!inner || inner === hit) break;
            hit = inner;
        }
        return hit === target;
    }"#;
    let args = [DriverArg::Ref(element.handle.clone()), DriverArg::Json(json!(local.x)), DriverArg::Json(json!(local.y))];
    if !page.call_helpers_fn(&element.frame, DECLARATION, &args, false, true).await.ok().and_then(|val| val.as_bool()).unwrap_or(false) {
        return false;
    }
    let local_hit = page.call_element(element, "hitTest", vec![v(local.x), v(local.y)], true).await;
    if local_hit.ok().as_ref().and_then(Value::as_str) != Some("done") { return false; }
    for (owner, pt) in chain {
        let res = page.call_element(owner, "hitTest", vec![v(pt.x), v(pt.y)], true).await;
        if res.ok().as_ref().and_then(Value::as_str) != Some("done") { return false; }
    }
    true
}

fn same_document(page: &TabPage, element: &Element) -> bool {
    page.frame(&element.frame).is_some_and(|frame| frame.generation == element.handle.document.0)
}

fn left_page(page: &TabPage, element: &Element) -> bool {
    page.blocking_dialog().is_some() || !same_document(page, element)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::Duration;

    use browse_core::{
        BodyKind, CallOptions, CaptureDriver, ConsoleEvent, DocumentId, DragDelivery, DragOutcome, DriverError,
        DriverResult, Eval, Evaluated, Frame, FrameId, Image, KeyEvent, Modifiers, NavigationId, NetworkEvent,
        NetworkOptions, PageEvent, PointerEvent, PointerStep, Realm, Receiver, RemoteRef, RequestId, Returns,
        Screenshot, Subscription, TabDriver, Viewport, World,
    };
    use tokio::sync::broadcast;

    use super::*;

    fn locale(order: Option<DateOrder>, hour12: bool, precision: Option<TimePrecision>) -> TemporalLocale {
        TemporalLocale { date_order: order, hour12, time_precision: precision }
    }

    #[test]
    fn parses_canonical_range_targets() {
        for (raw, want) in [("0", 0.0), ("73", 73.0), ("-10", -10.0), ("0.5", 0.5), ("-0.25", -0.25)] {
            assert_eq!(parse_range_target(raw), Some(want), "{raw}");
        }
        for bad in ["", "NaN", "inf", "-inf", "+5", "-0", "-0.0", "05", "50.0", "5.", ".5", "1e2", "1 2", "abc"] {
            assert_eq!(parse_range_target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn computes_range_track_points_for_orientation_and_direction() {
        let mut r = RangeControl {
            disabled: false,
            value: "0".into(),
            min: 0.0,
            max: 100.0,
            step: RangeStep::Discrete(1.0),
            rect: Rect { x: 10.0, y: 20.0, width: 116.0, height: 20.0 },
            vertical: false,
            rtl: false,
            bottom_to_top: false,
        };
        let p = r.track_point(73.0);
        assert!((p.x - 91.0).abs() < 1e-9 && (p.y - 30.0).abs() < 1e-9, "{p:?}");

        r.rtl = true;
        let p_rtl = r.track_point(73.0);
        assert!((p_rtl.x - 45.0).abs() < 1e-9 && (p_rtl.y - 30.0).abs() < 1e-9, "{p_rtl:?}");

        r.vertical = true;
        r.rtl = false;
        r.bottom_to_top = true;
        r.rect = Rect { x: 10.0, y: 20.0, width: 20.0, height: 116.0 };
        let p_vert = r.track_point(25.0);
        assert!((p_vert.x - 20.0).abs() < 1e-9 && (p_vert.y - 103.0).abs() < 1e-9, "{p_vert:?}");
    }

    #[test]
    fn parses_temporal_values_strictly() {
        assert_eq!(parse_temporal(TemporalKind::Date, ""), Some(TemporalValue::Clear(TemporalKind::Date)));
        assert_eq!(parse_temporal(TemporalKind::Date, "2024-02-29"), Some(TemporalValue::Date { year: 2024, month: 2, day: 29 }));
        assert_eq!(parse_temporal(TemporalKind::Date, "2000-02-29"), Some(TemporalValue::Date { year: 2000, month: 2, day: 29 }));
        for bad in ["2026-02-29", "1900-02-29", "0999-01-01", "10000-01-01", "2026-13-01", "2026-00-10", "2026-04-31", "2026-5-15", "2026/05/15"] {
            assert_eq!(parse_temporal(TemporalKind::Date, bad), None, "{bad}");
        }

        assert_eq!(parse_temporal(TemporalKind::Time, "14:30"), Some(TemporalValue::Time { hour: 14, minute: 30, second: None, ms: None }));
        assert_eq!(parse_temporal(TemporalKind::Time, "09:05:07"), Some(TemporalValue::Time { hour: 9, minute: 5, second: Some(7), ms: None }));
        assert_eq!(parse_temporal(TemporalKind::Time, "23:59:59.005"), Some(TemporalValue::Time { hour: 23, minute: 59, second: Some(59), ms: Some(5) }));
        for bad in ["24:00", "12:60", "9:05", "12:30:60", "12:30:00.5", "12:30:00.1234"] {
            assert_eq!(parse_temporal(TemporalKind::Time, bad), None, "{bad}");
        }

        assert_eq!(
            parse_temporal(TemporalKind::DateTimeLocal, "2026-05-15T14:30"),
            Some(TemporalValue::DateTimeLocal { year: 2026, month: 5, day: 15, hour: 14, minute: 30, second: None, ms: None })
        );
        assert_eq!(parse_temporal(TemporalKind::DateTimeLocal, "2026-05-15 14:30"), None);
        assert_eq!(parse_temporal(TemporalKind::Month, "2026-12"), Some(TemporalValue::Month { year: 2026, month: 12 }));
        assert_eq!(parse_temporal(TemporalKind::Month, "2026-13"), None);
        assert_eq!(parse_temporal(TemporalKind::Week, "2026-W53"), Some(TemporalValue::Week { year: 2026, week: 53 }));
        for bad in ["2025-W53", "2026-W00", "2026-w01"] {
            assert_eq!(parse_temporal(TemporalKind::Week, bad), None, "{bad}");
        }
    }

    #[test]
    fn formats_temporal_key_plans_by_locale_and_precision() {
        let date = TemporalValue::Date { year: 2026, month: 5, day: 15 };
        assert_eq!(
            plan_temporal_keys(date, locale(Some(DateOrder::Mdy), true, None)),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("05152026".into())])
        );
        assert_eq!(
            plan_temporal_keys(date, locale(Some(DateOrder::Dmy), false, None)),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("15052026".into())])
        );
        assert_eq!(
            plan_temporal_keys(date, locale(Some(DateOrder::Ymd), false, None)),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("2026".into()), KeyAction::Press("ArrowRight"), KeyAction::Text("0515".into())])
        );
        assert_eq!(plan_temporal_keys(date, locale(None, true, None)), None);

        let pm = TemporalValue::Time { hour: 14, minute: 30, second: None, ms: None };
        assert_eq!(
            plan_temporal_keys(pm, locale(None, true, Some(TimePrecision::Minute))),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("0230p".into())])
        );
        assert_eq!(
            plan_temporal_keys(pm, locale(None, false, Some(TimePrecision::Minute))),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Text("1430".into())])
        );
        assert_eq!(plan_temporal_keys(pm, locale(None, true, Some(TimePrecision::Second))), None);

        let midnight = TemporalValue::Time { hour: 0, minute: 5, second: None, ms: None };
        assert_eq!(
            plan_temporal_keys(midnight, locale(None, true, Some(TimePrecision::Minute))),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("1205a".into())])
        );
        let noon = TemporalValue::Time { hour: 12, minute: 0, second: Some(9), ms: None };
        assert_eq!(
            plan_temporal_keys(noon, locale(None, true, Some(TimePrecision::Second))),
            Some(vec![KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Text("120009p".into())])
        );

        let dtl = TemporalValue::DateTimeLocal { year: 2026, month: 5, day: 15, hour: 14, minute: 30, second: None, ms: None };
        assert_eq!(
            plan_temporal_keys(dtl, locale(Some(DateOrder::Mdy), true, Some(TimePrecision::Minute))),
            Some(vec![
                KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"),
                KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"),
                KeyAction::Text("05152026".into()), KeyAction::Press("ArrowRight"), KeyAction::Text("0230p".into()),
            ])
        );
        assert_eq!(
            plan_temporal_keys(TemporalValue::Clear(TemporalKind::Date), locale(Some(DateOrder::Mdy), true, None)),
            Some(vec![
                KeyAction::Press("ArrowLeft"), KeyAction::Press("ArrowLeft"),
                KeyAction::Press("Backspace"), KeyAction::Press("ArrowRight"),
                KeyAction::Press("Backspace"), KeyAction::Press("ArrowRight"),
                KeyAction::Press("Backspace"),
            ])
        );

        assert_eq!(TimePrecision::from_step(""), Some(TimePrecision::Minute));
        assert_eq!(TimePrecision::from_step("60"), Some(TimePrecision::Minute));
        assert_eq!(TimePrecision::from_step("1"), Some(TimePrecision::Second));
        assert_eq!(TimePrecision::from_step("0.001"), Some(TimePrecision::Millisecond));
        assert_eq!(TimePrecision::from_step("any"), None);
    }

    type SyncCall = (String, (f64, f64), (f64, f64));

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum KeyHook {
        None,
        BlurAfterKey(usize),
        NavigateAfterKey(usize),
        BlurDuringGapAfterKey(usize),
        NavigateDuringGapAfterKey(usize),
    }

    struct FakeControlDriver {
        events: broadcast::Sender<PageEvent>,
        page: Mutex<Option<Weak<TabPage>>>,
        inspect: Value,
        value: Mutex<String>,
        value_on_click: Option<String>,
        value_on_focus: Option<String>,
        bad_input_on_focus: bool,
        value_after_key: Option<(usize, String)>,
        step_range_on_arrow: bool,
        post_bad_input: AtomicBool,
        focused: Arc<AtomicBool>,
        allow_focus: bool,
        focus_calls: AtomicUsize,
        pointer_downs: AtomicUsize,
        keys: Mutex<Vec<String>>,
        key_hook: KeyHook,
        last_focus_check_at: Mutex<Option<tokio::time::Instant>>,
        focus_to_key_gaps: Mutex<Vec<Duration>>,
        sync_result: Mutex<Option<DriverResult<bool>>>,
        sync_calls: Mutex<Vec<SyncCall>>,
        hit_calls: Mutex<Vec<String>>,
    }

    impl FakeControlDriver {
        fn new(inspect: Value) -> Self {
            let initial_value = inspect.get("value").and_then(Value::as_str).unwrap_or("").to_string();
            let initial_bad = inspect.get("badInput").and_then(Value::as_bool).unwrap_or(false);
            Self {
                events: broadcast::channel(16).0,
                page: Mutex::new(None),
                inspect,
                value: Mutex::new(initial_value),
                value_on_click: None,
                value_on_focus: None,
                bad_input_on_focus: false,
                value_after_key: None,
                step_range_on_arrow: false,
                post_bad_input: AtomicBool::new(initial_bad),
                focused: Arc::new(AtomicBool::new(false)),
                allow_focus: true,
                focus_calls: AtomicUsize::new(0),
                pointer_downs: AtomicUsize::new(0),
                keys: Mutex::new(Vec::new()),
                key_hook: KeyHook::None,
                last_focus_check_at: Mutex::new(None),
                focus_to_key_gaps: Mutex::new(Vec::new()),
                sync_result: Mutex::new(None),
                sync_calls: Mutex::new(Vec::new()),
                hit_calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl CaptureDriver for FakeControlDriver {
        async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
            Err(DriverError::Unsupported("console"))
        }
        async fn network(&self, _: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
            Err(DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &RequestId, _: BodyKind) -> DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl TabDriver for FakeControlDriver {
        fn events(&self) -> broadcast::Receiver<PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> DriverResult<Vec<Frame>> {
            Ok(vec![
                Frame {
                    id: FrameId::from("top"),
                    parent: None,
                    url: "https://example.test/".into(),
                    name: String::new(),
                    document: DocumentId(1),
                },
                Frame {
                    id: FrameId::from("sub"),
                    parent: Some(FrameId::from("top")),
                    url: "https://example.test/sub".into(),
                    name: String::new(),
                    document: DocumentId(2),
                },
            ])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> DriverResult<Option<NavigationId>> {
            Err(DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> DriverResult<()> {
            Err(DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &Realm, _: &str, opts: CallOptions) -> Eval {
            if opts.returns == Returns::Ref {
                let doc = if realm.frame.as_str() == "sub" { DocumentId(2) } else { DocumentId(1) };
                return Ok(Ok(Evaluated::Object(RemoteRef::new(realm.frame.clone(), World::Isolated, doc, "helpers"))));
            }
            Err(DriverError::Unsupported("evaluate"))
        }
        async fn call(&self, receiver: &Receiver, decl: &str, _: &[DriverArg], _: CallOptions) -> Eval {
            if crate::scripts::parse_install_injected_frame_seq(decl).is_some() {
                return Ok(Ok(Evaluated::Json(json!(true))));
            }
            if decl.contains("return this.frameOffset(...args)") {
                return Ok(Ok(Evaluated::Json(json!({ "x": 50.0, "y": 100.0, "scaleX": 1.0, "scaleY": 1.0 }))));
            }
            if decl.contains("return this.hitTest(...args)") {
                let frame = match receiver {
                    Receiver::Ref(r) => r.frame.as_str().to_string(),
                    Receiver::Global(r) => r.frame.as_str().to_string(),
                };
                self.hit_calls.lock().unwrap().push(frame);
                return Ok(Ok(Evaluated::Json(json!("done"))));
            }
            if decl.contains("return this.isFocused(...args)") {
                *self.last_focus_check_at.lock().unwrap() = Some(tokio::time::Instant::now());
                return Ok(Ok(Evaluated::Json(json!(self.focused.load(Ordering::SeqCst)))));
            }
            if decl.contains("Intl.DateTimeFormat") {
                return Ok(Ok(Evaluated::Json(self.inspect.clone())));
            }
            if decl.contains("return { value: target.value, badInput:") {
                let value = self.value.lock().unwrap().clone();
                let bad_input = self.post_bad_input.load(Ordering::SeqCst);
                return Ok(Ok(Evaluated::Json(json!({ "value": value, "badInput": bad_input }))));
            }
            if decl.contains("target.focus({ preventScroll: true })") {
                self.focus_calls.fetch_add(1, Ordering::SeqCst);
                if self.allow_focus && !self.focused.swap(true, Ordering::SeqCst) {
                    if let Some(next) = &self.value_on_focus {
                        *self.value.lock().unwrap() = next.clone();
                    }
                    if self.bad_input_on_focus {
                        self.post_bad_input.store(true, Ordering::SeqCst);
                    }
                }
                return Ok(Ok(Evaluated::Json(json!(true))));
            }
            if decl.contains("elementFromPoint(x, y)") {
                return Ok(Ok(Evaluated::Json(json!(true))));
            }
            Err(DriverError::Unsupported("call"))
        }
        async fn release(&self, _: Vec<RemoteRef>) {}
        async fn adopt(&self, _: &RemoteRef, _: World) -> DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
            if frame.as_str() == "sub" {
                return Ok(RemoteRef::new(FrameId::from("top"), World::Isolated, DocumentId(1), "iframe-sub"));
            }
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &RemoteRef) -> DriverResult<Option<FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &RemoteRef, _: &[std::path::PathBuf]) -> DriverResult<()> {
            Err(DriverError::Unsupported("set_files"))
        }
        async fn sync_hit_test(&self, frame: &FrameId, at: (f64, f64), local: (f64, f64), _: Modifiers, _: Duration) -> DriverResult<bool> {
            self.sync_calls.lock().unwrap().push((frame.as_str().to_string(), at, local));
            self.sync_result.lock().unwrap().take().unwrap_or(Ok(false))
        }
        async fn pointer(&self, event: PointerEvent) -> DriverResult<()> {
            if matches!(event, PointerEvent::Down { .. }) {
                self.pointer_downs.fetch_add(1, Ordering::SeqCst);
                if let Some(next) = &self.value_on_click {
                    *self.value.lock().unwrap() = next.clone();
                }
            }
            Ok(())
        }
        async fn key(&self, event: KeyEvent) -> DriverResult<()> {
            if !event.down {
                let count = self.keys.lock().unwrap().len();
                match self.key_hook {
                    KeyHook::BlurDuringGapAfterKey(n) if count == n => {
                        let focused = self.focused.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            focused.store(false, Ordering::SeqCst);
                        });
                    }
                    KeyHook::NavigateDuringGapAfterKey(n) if count == n => {
                        let events = self.events.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            let _ = events.send(PageEvent::Committed {
                                frame: FrameId::from("top"),
                                document: DocumentId(2),
                                navigation: None,
                                url: "https://example.test/next".into(),
                                name: String::new(),
                            });
                        });
                    }
                    _ => {}
                }
                return Ok(());
            }
            let checked_at = *self.last_focus_check_at.lock().unwrap();
            if let Some(checked_at) = checked_at {
                let elapsed = tokio::time::Instant::now().saturating_duration_since(checked_at);
                self.focus_to_key_gaps.lock().unwrap().push(elapsed);
            }
            if self.step_range_on_arrow {
                let delta = match event.key.as_str() {
                    "ArrowRight" | "ArrowUp" => Some(1i64),
                    "ArrowLeft" | "ArrowDown" => Some(-1i64),
                    _ => None,
                };
                if let Some(delta) = delta {
                    let mut val = self.value.lock().unwrap();
                    if let Ok(n) = val.parse::<i64>() {
                        *val = (n + delta).to_string();
                    }
                }
            }
            let count = {
                let mut keys = self.keys.lock().unwrap();
                keys.push(event.key);
                keys.len()
            };
            if let Some((n, next)) = &self.value_after_key && count == *n {
                *self.value.lock().unwrap() = next.clone();
            }
            match self.key_hook {
                KeyHook::BlurAfterKey(n) if count == n => {
                    self.focused.store(false, Ordering::SeqCst);
                }
                KeyHook::NavigateAfterKey(n) if count == n => {
                    let _ = self.events.send(PageEvent::Committed {
                        frame: FrameId::from("top"),
                        document: DocumentId(2),
                        navigation: None,
                        url: "https://example.test/next".into(),
                        name: String::new(),
                    });
                    let page = self.page.lock().unwrap().as_ref().and_then(Weak::upgrade);
                    if let Some(page) = page {
                        let waited = tokio::time::timeout(Duration::from_secs(2), async {
                            while page.frame("top").is_some_and(|f| f.generation == 1) {
                                tokio::time::sleep(Duration::from_millis(1)).await;
                            }
                        })
                        .await;
                        assert!(waited.is_ok(), "expected TabPage to apply Committed event");
                    }
                }
                _ => {}
            }
            Ok(())
        }
        async fn insert_text(&self, _: &str) -> DriverResult<()> {
            Ok(())
        }
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[PointerStep], _: Modifiers) -> DragDelivery {
            DragDelivery::Acked(DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> DriverResult<()> {
            Err(DriverError::NoDialog)
        }
        async fn viewport(&self) -> DriverResult<Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: Screenshot) -> DriverResult<Image> {
            Err(DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn CaptureDriver {
            self
        }
    }

    async fn attach_fake(driver: FakeControlDriver) -> (Arc<TabPage>, Arc<FakeControlDriver>) {
        let driver = Arc::new(driver);
        let page = TabPage::attach(1, driver.clone()).await.unwrap();
        *driver.page.lock().unwrap() = Some(Arc::downgrade(&page));
        (page, driver)
    }

    fn top_element() -> Element {
        Element { frame: "top".into(), handle: RemoteRef::new(FrameId::from("top"), World::Isolated, DocumentId(1), "el") }
    }

    fn sub_element() -> Element {
        Element { frame: "sub".into(), handle: RemoteRef::new(FrameId::from("sub"), World::Isolated, DocumentId(2), "el") }
    }

    fn range_info(value: &str) -> Value {
        json!({
            "type": "range",
            "disabled": false,
            "readOnly": false,
            "value": value,
            "min": "0",
            "max": "100",
            "step": "1",
            "rect": { "x": 10.0, "y": 20.0, "width": 116.0, "height": 20.0 },
            "vertical": false,
            "rtl": false,
            "bottomToTop": false,
        })
    }

    fn date_info(value: &str, bad_input: bool) -> Value {
        json!({
            "type": "date",
            "disabled": false,
            "readOnly": false,
            "value": value,
            "badInput": bad_input,
            "step": "",
            "dateOrder": "mdy",
            "hour12": true,
        })
    }

    #[tokio::test(start_paused = true)]
    async fn range_in_child_frame_retargets_expected_frame_to_track_point() {
        let initial_local = Point { x: 68.0, y: 30.0 };
        let initial_page = Point { x: 118.0, y: 130.0 };
        let wait = Duration::from_millis(250);

        let mut fake = FakeControlDriver::new(range_info("0"));
        fake.value_on_click = Some("75".into());
        *fake.sync_result.get_mut().unwrap() = Some(Ok(true));
        let (page, driver) = attach_fake(fake).await;
        let mut input = Input::new(&page, true).await;
        let el = sub_element();
        input.expect_frame(el.clone(), "Slider".into(), initial_page, initial_local, wait);

        let res = try_fill(&page, &mut input, &el, Some(initial_page), "75").await.unwrap();
        assert_eq!(res, Some(json!("done")));
        assert_eq!(
            *driver.sync_calls.lock().unwrap(),
            vec![("sub".to_string(), (143.0, 130.0), (93.0, 30.0))],
        );
        let hits = driver.hit_calls.lock().unwrap().clone();
        let hit_refs: Vec<&str> = hits.iter().map(String::as_str).collect();
        assert_eq!(hit_refs, vec!["sub", "top", "sub", "top"]);
        assert_eq!(driver.pointer_downs.load(Ordering::SeqCst), 1);

        let mut timeout_fake = FakeControlDriver::new(range_info("0"));
        *timeout_fake.sync_result.get_mut().unwrap() = Some(Err(DriverError::Timeout(wait)));
        let (page, driver) = attach_fake(timeout_fake).await;
        let mut input = Input::new(&page, true).await;
        let el = sub_element();
        input.expect_frame(el.clone(), "Slider".into(), initial_page, initial_local, wait);

        let err = try_fill(&page, &mut input, &el, Some(initial_page), "75").await.unwrap_err();
        assert!(err.to_string().contains("nothing was clicked"), "{err}");
        assert_eq!(driver.pointer_downs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn temporal_typing_stops_when_focus_moves_or_document_changes() {
        let cases: [(KeyHook, Option<Value>, &[&str]); 10] = [
            (KeyHook::BlurAfterKey(1), None, &["ArrowLeft"]),
            (KeyHook::NavigateAfterKey(1), None, &["ArrowLeft"]),
            (KeyHook::BlurDuringGapAfterKey(1), None, &["ArrowLeft"]),
            (KeyHook::NavigateDuringGapAfterKey(1), None, &["ArrowLeft"]),
            (KeyHook::BlurAfterKey(3), None, &["ArrowLeft", "ArrowLeft", "0"]),
            (KeyHook::NavigateAfterKey(3), None, &["ArrowLeft", "ArrowLeft", "0"]),
            (KeyHook::BlurDuringGapAfterKey(3), None, &["ArrowLeft", "ArrowLeft", "0"]),
            (KeyHook::NavigateDuringGapAfterKey(3), None, &["ArrowLeft", "ArrowLeft", "0"]),
            (
                KeyHook::NavigateDuringGapAfterKey(9),
                None,
                &["ArrowLeft", "ArrowLeft", "0", "5", "1", "5", "2", "0", "2"],
            ),
            (
                KeyHook::NavigateAfterKey(10),
                None,
                &["ArrowLeft", "ArrowLeft", "0", "5", "1", "5", "2", "0", "2", "6"],
            ),
        ];
        for (hook, want_res, want_keys) in cases {
            let mut fake = FakeControlDriver::new(date_info("", false));
            fake.key_hook = hook;
            let (page, driver) = attach_fake(fake).await;
            let mut input = Input::new(&page, true).await;
            let res = try_fill(&page, &mut input, &top_element(), None, "2026-05-15").await.unwrap();
            assert_eq!(res, want_res);
            let keys = driver.keys.lock().unwrap().clone();
            let got: Vec<&str> = keys.iter().map(String::as_str).collect();
            assert_eq!(got.as_slice(), want_keys);
            let gaps = driver.focus_to_key_gaps.lock().unwrap().clone();
            assert!(gaps.iter().all(Duration::is_zero), "unexpected sleep after focus check: {gaps:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn range_nudge_stops_when_focus_moves_or_document_changes() {
        let cases: [(KeyHook, Option<Value>, &[&str], &str); 4] = [
            (KeyHook::BlurAfterKey(1), None, &["ArrowRight"], "71"),
            (KeyHook::BlurDuringGapAfterKey(1), None, &["ArrowRight"], "71"),
            (KeyHook::NavigateDuringGapAfterKey(1), None, &["ArrowRight"], "71"),
            (KeyHook::None, Some(json!("done")), &["ArrowRight", "ArrowRight", "ArrowRight"], "73"),
        ];
        for (hook, want_res, want_keys, want_value) in cases {
            let mut fake = FakeControlDriver::new(range_info("0"));
            fake.value_on_click = Some("70".into());
            fake.step_range_on_arrow = true;
            fake.key_hook = hook;
            let (page, driver) = attach_fake(fake).await;
            let mut input = Input::new(&page, true).await;
            let res = try_fill(&page, &mut input, &top_element(), Some(Point { x: 68.0, y: 30.0 }), "73").await.unwrap();
            assert_eq!(res, want_res);
            let keys = driver.keys.lock().unwrap().clone();
            let got: Vec<&str> = keys.iter().map(String::as_str).collect();
            assert_eq!(got.as_slice(), want_keys);
            assert_eq!(driver.value.lock().unwrap().as_str(), want_value);
            let gaps = driver.focus_to_key_gaps.lock().unwrap().clone();
            assert!(gaps.iter().all(Duration::is_zero), "unexpected sleep after focus check: {gaps:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_value_mutated_by_onfocus_proceeds_to_fill() {
        let mut range = FakeControlDriver::new(range_info("40"));
        range.value_on_focus = Some("50".into());
        range.value_on_click = Some("40".into());
        let (page, driver) = attach_fake(range).await;
        let mut input = Input::new(&page, true).await;
        let res = try_fill(&page, &mut input, &top_element(), Some(Point { x: 68.0, y: 30.0 }), "40").await.unwrap();
        assert_eq!(res, Some(json!("done")));
        assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.pointer_downs.load(Ordering::SeqCst), 1);
        assert_eq!(driver.value.lock().unwrap().as_str(), "40");

        let mut date = FakeControlDriver::new(date_info("2026-05-15", false));
        date.value_on_focus = Some(String::new());
        date.value_after_key = Some((10, "2026-05-15".into()));
        let (page, driver) = attach_fake(date).await;
        let mut input = Input::new(&page, true).await;
        let res = try_fill(&page, &mut input, &top_element(), None, "2026-05-15").await.unwrap();
        assert_eq!(res, Some(json!("done")));
        assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.keys.lock().unwrap().len(), 10);
        assert_eq!(driver.value.lock().unwrap().as_str(), "2026-05-15");

        let mut bad = FakeControlDriver::new(date_info("", false));
        bad.bad_input_on_focus = true;
        let (page, driver) = attach_fake(bad).await;
        let mut input = Input::new(&page, true).await;
        let res = try_fill(&page, &mut input, &top_element(), None, "").await.unwrap();
        assert_eq!(res, None);
        assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.keys.lock().unwrap().len(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn already_equal_values_focus_without_dispatching_input() {
        for (info, value) in [(range_info("40"), "40"), (date_info("2026-05-15", false), "2026-05-15")] {
            let (page, driver) = attach_fake(FakeControlDriver::new(info)).await;
            let mut input = Input::new(&page, true).await;
            let res = try_fill(&page, &mut input, &top_element(), Some(Point { x: 68.0, y: 30.0 }), value).await.unwrap();
            assert_eq!(res, Some(json!("done")));
            assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
            assert!(driver.focused.load(Ordering::SeqCst));
            assert_eq!(driver.pointer_downs.load(Ordering::SeqCst), 0);
            assert!(driver.keys.lock().unwrap().is_empty());
        }

        let mut unfocused = FakeControlDriver::new(date_info("2026-05-15", false));
        unfocused.allow_focus = false;
        let (page, driver) = attach_fake(unfocused).await;
        let mut input = Input::new(&page, true).await;
        let res = try_fill(&page, &mut input, &top_element(), None, "2026-05-15").await.unwrap();
        assert_eq!(res, None);
        assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn temporal_clear_checks_bad_input_before_and_after() {
        let want_clear = ["ArrowLeft", "ArrowLeft", "Backspace", "ArrowRight", "Backspace", "ArrowRight", "Backspace"];
        for (post_bad, want_res) in [(false, Some(json!("done"))), (true, None)] {
            let fake = FakeControlDriver::new(date_info("", true));
            fake.post_bad_input.store(post_bad, Ordering::SeqCst);
            let (page, driver) = attach_fake(fake).await;
            let mut input = Input::new(&page, true).await;
            let res = try_fill(&page, &mut input, &top_element(), None, "").await.unwrap();
            assert_eq!(res, want_res, "post_bad={post_bad}");
            let keys = driver.keys.lock().unwrap().clone();
            let got: Vec<&str> = keys.iter().map(String::as_str).collect();
            assert_eq!(got.as_slice(), want_clear.as_slice());
        }

        let (page, driver) = attach_fake(FakeControlDriver::new(date_info("", false))).await;
        let mut input = Input::new(&page, true).await;
        let res = try_fill(&page, &mut input, &top_element(), None, "").await.unwrap();
        assert_eq!(res, Some(json!("done")));
        assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 1);
        assert!(driver.keys.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn nel_whitespace_falls_through_to_helper() {
        for (info, raw) in [
            (date_info("", false), "\u{0085}2026-05-15"),
            (date_info("2026-05-15", false), "\u{0085}"),
            (range_info("10"), "\u{0085}50"),
        ] {
            let (page, driver) = attach_fake(FakeControlDriver::new(info)).await;
            let mut input = Input::new(&page, true).await;
            let res = try_fill(&page, &mut input, &top_element(), Some(Point { x: 68.0, y: 30.0 }), raw).await.unwrap();
            assert_eq!(res, None, "{raw:?}");
            assert_eq!(driver.focus_calls.load(Ordering::SeqCst), 0, "{raw:?}");
            assert_eq!(driver.pointer_downs.load(Ordering::SeqCst), 0, "{raw:?}");
            assert!(driver.keys.lock().unwrap().is_empty(), "{raw:?}");
        }
    }
}
