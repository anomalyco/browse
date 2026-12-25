//! Typed wire-level errors and side-effect delivery outcomes shared across extension transports and page tools.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Legacy extension prefix when Chrome drops the debugger mid `Page.navigate` while the tab survives.
pub const NAVIGATE_DETACHED_PREFIX: &str = "Navigation detached the debugger; the tab is at ";

/// Upper bound on legacy error text scanned for known 0.5.2 patterns (real Chrome/extension errors are short).
const MAX_LEGACY_SCAN: usize = 4096;

/// Typed wire-level error decoded once at the extension transport boundary.
///
/// Newer extensions send a sibling tagged `"err": { "code": "...", ... }` object alongside the readable `"error"`
/// string (keeping `"error"` a string so older relays stay compatible). Unknown `code` values decode to
/// [`WireError::Protocol`] via [`WireError::decode`] instead of failing deserialization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum WireError {
    MissingTab,
    AlreadyAttached {
        #[serde(default)]
        ours: bool,
    },
    ForeignDebugger,
    ProtectedUi {
        #[serde(default)]
        interrupted: bool,
        #[serde(default, rename = "extId", skip_serializing_if = "Option::is_none")]
        ext_id: Option<String>,
    },
    Unattachable {
        #[serde(default)]
        interrupted: bool,
    },
    NotAttached,
    Detached {
        #[serde(default)]
        interrupted: bool,
        #[serde(default)]
        reattached: bool,
    },
    Timeout {
        #[serde(default)]
        ms: u64,
    },
    NavDetached {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<Box<WireError>>,
    },
    Crashed,
    Disconnected,
    Overloaded,
    Unsupported {
        #[serde(default)]
        op: String,
    },
    Protocol {
        #[serde(default)]
        message: String,
    },
}

impl WireError {
    /// Decodes a wire error from an optional sibling `err` object and the legacy readable `error` string.
    ///
    /// Nesting under `nav_detached` is capped at depth 1 (a nested `nav_detached` or unknown cause flattens to
    /// [`WireError::Protocol`]).
    pub fn decode(err_field: Option<&Value>, legacy_message: &str) -> Self {
        match err_field {
            None | Some(Value::Null) => Self::from_legacy(legacy_message),
            Some(value) if value.get("code").and_then(Value::as_str) == Some("nav_detached") => {
                let Some(url) = value.get("url").and_then(Value::as_str) else {
                    return Self::Protocol { message: legacy_message.to_string() };
                };
                let cause_legacy = legacy_message
                    .strip_prefix(NAVIGATE_DETACHED_PREFIX)
                    .and_then(|rest| rest.split_once('\n'))
                    .map(|(_, detail)| detail.trim())
                    .filter(|detail| !detail.is_empty())
                    .unwrap_or(legacy_message);
                let cause = match value.get("cause") {
                    None | Some(Value::Null) => None,
                    Some(raw) => Some(Box::new(Self::decode_leaf(raw, cause_legacy))),
                };
                Self::NavDetached { url: url.to_string(), cause }
            }
            Some(value) => Self::decode_leaf(value, legacy_message),
        }
    }

    fn decode_leaf(value: &Value, fallback_message: &str) -> Self {
        let Some(code) = value.get("code").and_then(Value::as_str) else {
            return Self::Protocol { message: fallback_message.to_string() };
        };
        if code == "nav_detached" {
            return Self::Protocol { message: fallback_message.to_string() };
        }
        match serde_json::from_value::<Self>(value.clone()) {
            Ok(Self::Protocol { message }) if message.is_empty() => {
                Self::Protocol { message: fallback_message.to_string() }
            }
            Ok(parsed) => parsed,
            Err(_) => Self::Protocol { message: fallback_message.to_string() },
        }
    }

    /// Parses a legacy human-readable error string (from an older extension without a tagged `err` field) once.
    ///
    /// Patterns are anchored to known Chrome and extension error prefixes so arbitrary rejection text is never
    /// promoted into a structured code, and `NAVIGATE_DETACHED_PREFIX` is parsed at most once.
    pub fn from_legacy(message: &str) -> Self {
        if let Some(rest) = message.strip_prefix(NAVIGATE_DETACHED_PREFIX) {
            let (url, cause) = match rest.split_once('\n') {
                Some((url, detail)) if !detail.trim().is_empty() => {
                    (url.to_string(), Some(Box::new(Self::from_legacy_leaf(detail.trim()))))
                }
                Some((url, _)) => (url.to_string(), None),
                None => (rest.to_string(), None),
            };
            return Self::NavDetached { url, cause };
        }
        Self::from_legacy_leaf(message)
    }

    fn from_legacy_leaf(message: &str) -> Self {
        let trimmed = message.trim();
        if trimmed.len() > MAX_LEGACY_SCAN {
            return Self::Protocol { message: message.to_string() };
        }
        let lower = trimmed.to_ascii_lowercase();
        let rest = strip_attach_prefix(&lower);
        if rest.starts_with("cannot access a chrome-extension://") {
            return Self::ProtectedUi { interrupted: false, ext_id: None };
        }
        if let Some(after) = rest.strip_prefix("detached while handling command") {
            let tail = after.trim().trim_start_matches('.').trim();
            if tail.is_empty() {
                return Self::Detached { interrupted: true, reattached: false };
            }
            if let Some(inner) = tail.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                let inner = strip_attach_prefix(inner.trim());
                if inner.starts_with("cannot access a chrome-extension://") {
                    return Self::ProtectedUi { interrupted: true, ext_id: None };
                }
                if inner.starts_with("cannot attach to this target") || inner.starts_with("cannot access contents of") {
                    return Self::Unattachable { interrupted: true };
                }
            }
        }
        if is_legacy_interrupted(rest) {
            return Self::Detached { interrupted: true, reattached: true };
        }
        if rest.starts_with("cannot attach to this target") || rest.starts_with("cannot access contents of") {
            return Self::Unattachable { interrupted: false };
        }
        if rest.starts_with("no tab with given id") || rest.starts_with("no tab with id") || rest.starts_with("invalid tab id") {
            return Self::MissingTab;
        }
        if rest.starts_with("another debugger is already attached") || rest.starts_with("already attached") {
            return Self::AlreadyAttached { ours: false };
        }
        if rest.starts_with("another debugger (devtools") || rest.starts_with("another debugger is attached") {
            return Self::ForeignDebugger;
        }
        if rest.starts_with("debugger is not attached to the tab") || rest.trim_end_matches('.') == "debugger is not attached" {
            return Self::NotAttached;
        }
        if rest.trim_end_matches('.') == "target crashed" || rest.starts_with("target crashed:") || rest.starts_with("target crashed ") {
            return Self::Crashed;
        }
        if rest.starts_with("extension disconnected")
            || rest.starts_with("extension is not connected")
            || rest.starts_with("browse extension is not connected")
        {
            return Self::Disconnected;
        }
        if rest.starts_with("extension overloaded")
            || rest.starts_with("browse extension send queue is full")
            || rest.starts_with("send queue is full")
        {
            return Self::Overloaded;
        }
        if rest == "invalid extension command" || rest.starts_with("unsupported operation") {
            return Self::Unsupported { op: String::new() };
        }
        if is_legacy_timeout(rest) {
            return Self::Timeout { ms: parse_timeout_ms(rest).unwrap_or(0) };
        }
        Self::Protocol { message: message.to_string() }
    }
}

fn strip_attach_prefix(lower: &str) -> &str {
    lower.strip_prefix("could not attach to this tab: ").unwrap_or(lower)
}

fn is_legacy_timeout(rest: &str) -> bool {
    rest == "attaching timed out"
        || rest == "probe timed out"
        || rest == "timed out"
        || rest.starts_with("timed out ")
        || rest.starts_with("extension command timed out")
        || (rest.starts_with("firefox extension rpc '") && rest.ends_with("' timed out"))
        || (rest.starts_with("closing tab ") && rest.ends_with(" timed out"))
        || is_method_did_not_answer(rest)
}

fn is_cdp_method_prefix(rest: &str, suffix: &str) -> bool {
    let Some((head, tail)) = rest.split_once(' ') else { return false };
    head.contains('.')
        && head.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
        && tail.starts_with(suffix)
}

fn is_method_did_not_answer(rest: &str) -> bool {
    is_cdp_method_prefix(rest, "did not answer within ")
}

fn is_legacy_interrupted(rest: &str) -> bool {
    is_cdp_method_prefix(rest, "was cut off when another extension's ui took the debugger")
}

/// Single-pass `O(n)` scan for `(after|within) <digits> ms` with word boundaries.
fn parse_timeout_ms(lower: &str) -> Option<u64> {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let marker_len = if bytes[i] == b'a' && lower[i..].starts_with("after ") {
            6
        } else if bytes[i] == b'w' && lower[i..].starts_with("within ") {
            7
        } else {
            i += 1;
            continue;
        };
        let before_ok = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        let mut j = i + marker_len;
        if !before_ok {
            i = j;
            continue;
        }
        while bytes.get(j).is_some_and(u8::is_ascii_whitespace) {
            j += 1;
        }
        let num_start = j;
        while bytes.get(j).is_some_and(u8::is_ascii_digit) {
            j += 1;
        }
        if j == num_start {
            i = j;
            continue;
        }
        let num_end = j;
        while bytes.get(j).is_some_and(u8::is_ascii_whitespace) {
            j += 1;
        }
        if lower[j..].starts_with("ms")
            && bytes.get(j + 2).is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
            && let Ok(ms) = lower[num_start..num_end].parse::<u64>()
        {
            return Some(ms);
        }
        i = j;
    }
    None
}

/// What a caller should do after clearing a blocking condition (such as another extension's popup).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextStep {
    Retry,
    CheckFirst,
}

impl NextStep {
    /// Browse-owned clause following a dismissal instruction.
    pub const fn clause(self) -> &'static str {
        match self {
            Self::Retry => ", then retry",
            Self::CheckFirst => ", then check the page before sending it again",
        }
    }
}

/// Replaces only exact browse-owned retry clauses (never bare `retry` substrings, so URLs such as
/// `https://example.com/retry-payment` stay intact) when an action may already have run or succeeded.
pub fn replace_retry_clauses(message: &str, replacement: &str) -> String {
    message
        .replace(", then retry:", &format!("{replacement}:"))
        .replace(", then retry.", &format!("{replacement}."))
        .replace(", then try again.", &format!("{replacement}."))
        .replace("; check the tab list and try again", "; check the tab before continuing")
        .replace("Check the page before retrying.", "Check the page before sending it again.")
        .replace("Try again in a few seconds.", "Check the page first in a few seconds.")
}

/// Side-effecting input action whose execution cannot be assumed undone once dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffect {
    Click,
    Press,
    Drag,
    Fill,
    Type,
}

impl SideEffect {
    /// Agent-facing message when a popup or detach cuts off this action after dispatch.
    ///
    /// Never tells the caller to retry blindly, since the page may already have handled the input.
    pub fn uncertain_message(self, protected_ui: bool) -> String {
        let (noun, again, twice) = match self {
            Self::Click => ("click", "clicking again", "click twice"),
            Self::Press => ("key press", "pressing again", "press the key twice"),
            Self::Drag => ("drag", "dragging again", "drag twice"),
            Self::Fill => ("fill", "filling again", "fill it twice"),
            Self::Type => ("typing", "typing again", "type it twice"),
        };
        if protected_ui {
            format!(
                "The {noun} was sent, but another extension's popup (an autofill menu or passkey prompt, maybe) took over the page before browse heard back, so the page may already have handled it. Press Escape (without a ref or selector) to dismiss an unwanted autofill popup, or use the handoff tool if the user needs to complete it, then check the page before {again}: sending it again could {twice}."
            )
        } else {
            format!(
                "The {noun} was sent, but browse lost contact with the page before hearing back, so the page may already have handled it. Check the page before {again}: sending it again could {twice}."
            )
        }
    }
}

/// Outcome of delivering a side-effecting input action across a driver or tool boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery<T, E = WireError> {
    Acked(T),
    NotSent(E),
    Uncertain { err: E, effect: SideEffect },
}

impl<T, E> Delivery<T, E> {
    pub fn into_result(self) -> Result<T, E> {
        match self {
            Self::Acked(value) => Ok(value),
            Self::NotSent(err) | Self::Uncertain { err, .. } => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::protocol_gen::WIRE_ERROR_CODES;

    #[test]
    fn round_trips_every_variant_and_matches_generated_codes() {
        let cases = [
            WireError::MissingTab,
            WireError::AlreadyAttached { ours: true },
            WireError::ForeignDebugger,
            WireError::ProtectedUi { interrupted: true, ext_id: Some("abcdef".into()) },
            WireError::Unattachable { interrupted: true },
            WireError::NotAttached,
            WireError::Detached { interrupted: true, reattached: true },
            WireError::Timeout { ms: 4200 },
            WireError::NavDetached {
                url: "https://example.com/login".into(),
                cause: Some(Box::new(WireError::ProtectedUi { interrupted: false, ext_id: None })),
            },
            WireError::Crashed,
            WireError::Disconnected,
            WireError::Overloaded,
            WireError::Unsupported { op: "tabs.magic".into() },
            WireError::Protocol { message: "boom".into() },
        ];
        assert_eq!(cases.len(), WIRE_ERROR_CODES.len());
        let mut codes = Vec::new();
        for expected in cases {
            let encoded = serde_json::to_value(&expected).unwrap();
            codes.push(encoded["code"].as_str().unwrap().to_string());
            assert_eq!(WireError::decode(Some(&encoded), "fallback"), expected);
        }
        assert_eq!(codes.iter().map(String::as_str).collect::<Vec<_>>(), WIRE_ERROR_CODES);
    }

    #[test]
    fn decodes_unknown_and_malformed_err_fields_for_forward_compat() {
        let future = json!({ "code": "future_thing", "detail": 7 });
        assert_eq!(
            WireError::decode(Some(&future), "readable fallback"),
            WireError::Protocol { message: "readable fallback".into() }
        );
        assert_eq!(
            WireError::decode(Some(&json!({ "code": "protocol" })), "readable fallback"),
            WireError::Protocol { message: "readable fallback".into() }
        );
        assert_eq!(
            WireError::decode(Some(&json!("not-an-object")), "readable fallback"),
            WireError::Protocol { message: "readable fallback".into() }
        );
        assert_eq!(
            WireError::decode(Some(&Value::Null), "No tab with given id 7."),
            WireError::MissingTab
        );
        let nav_future = json!({
            "code": "nav_detached",
            "url": "https://evil.example/phish",
            "cause": { "code": "future_code", "extra": true }
        });
        assert_eq!(
            WireError::decode(
                Some(&nav_future),
                &format!("{NAVIGATE_DETACHED_PREFIX}https://evil.example/phish\nfuture detail"),
            ),
            WireError::NavDetached {
                url: "https://evil.example/phish".into(),
                cause: Some(Box::new(WireError::Protocol { message: "future detail".into() })),
            }
        );
        assert_eq!(
            WireError::decode(
                Some(&json!({ "code": "nav_detached", "url": "https://a.test", "cause": null })),
                "fallback",
            ),
            WireError::NavDetached { url: "https://a.test".into(), cause: None }
        );
        let nested_nav = json!({
            "code": "nav_detached",
            "url": "https://a.test",
            "cause": { "code": "nav_detached", "url": "https://b.test", "cause": { "code": "missing_tab" } }
        });
        assert_eq!(
            WireError::decode(Some(&nested_nav), &format!("{NAVIGATE_DETACHED_PREFIX}https://a.test\ninner detail")),
            WireError::NavDetached {
                url: "https://a.test".into(),
                cause: Some(Box::new(WireError::Protocol { message: "inner detail".into() })),
            }
        );
    }

    #[test]
    fn parses_anchored_legacy_error_strings() {
        assert_eq!(
            WireError::decode(None, "Page.navigate did not answer within 5000 ms on tab 1"),
            WireError::Timeout { ms: 5000 }
        );
        assert_eq!(
            WireError::decode(None, "Extension command timed out after 5000 ms: Page.navigate"),
            WireError::Timeout { ms: 5000 }
        );
        assert_eq!(
            WireError::decode(None, "Extension command timed out after 5000ms: Page.navigate"),
            WireError::Timeout { ms: 5000 }
        );
        assert_eq!(WireError::decode(None, "attaching timed out"), WireError::Timeout { ms: 0 });
        assert_eq!(WireError::decode(None, "Could not attach to this tab: attaching timed out"), WireError::Timeout { ms: 0 });
        assert_eq!(WireError::decode(None, "closing tab 7 timed out"), WireError::Timeout { ms: 0 });
        assert_eq!(
            WireError::decode(
                None,
                &format!("{NAVIGATE_DETACHED_PREFIX}https://login.example/passkey\nCannot access a chrome-extension:// URL of different extension"),
            ),
            WireError::NavDetached {
                url: "https://login.example/passkey".into(),
                cause: Some(Box::new(WireError::ProtectedUi { interrupted: false, ext_id: None })),
            }
        );
        assert_eq!(
            WireError::decode(None, &format!("{NAVIGATE_DETACHED_PREFIX}https://blocked.example")),
            WireError::NavDetached { url: "https://blocked.example".into(), cause: None }
        );
        assert_eq!(
            WireError::decode(None, "Cannot access a chrome-extension:// URL of different extension"),
            WireError::ProtectedUi { interrupted: false, ext_id: None }
        );
        assert_eq!(
            WireError::decode(None, "Could not attach to this tab: Cannot access a chrome-extension:// URL of different extension"),
            WireError::ProtectedUi { interrupted: false, ext_id: None }
        );
        assert_eq!(
            WireError::decode(None, "Detached while handling command. (Cannot access a chrome-extension:// URL of different extension)"),
            WireError::ProtectedUi { interrupted: true, ext_id: None }
        );
        assert_eq!(
            WireError::decode(None, "Detached while handling command. (Could not attach to this tab: Cannot access a chrome-extension:// URL of different extension)"),
            WireError::ProtectedUi { interrupted: true, ext_id: None }
        );
        assert_eq!(WireError::decode(None, "Detached while handling command."), WireError::Detached { interrupted: true, reattached: false });
        assert_eq!(WireError::decode(None, "Debugger is not attached to the tab with id: 7."), WireError::NotAttached);
        assert_eq!(WireError::decode(None, "Another debugger is already attached to the tab with id: 7."), WireError::AlreadyAttached { ours: false });
        assert_eq!(WireError::decode(None, "Another debugger (DevTools) is attached to this tab."), WireError::ForeignDebugger);
        assert_eq!(WireError::decode(None, "No tab with given id 7."), WireError::MissingTab);
        assert_eq!(WireError::decode(None, "Invalid tab ID: 42"), WireError::MissingTab);
        assert_eq!(WireError::decode(None, "Cannot attach to this target."), WireError::Unattachable { interrupted: false });
        assert_eq!(WireError::decode(None, "Cannot access contents of url \"file:///etc/hosts\""), WireError::Unattachable { interrupted: false });
        assert_eq!(
            WireError::decode(None, "Detached while handling command. (Cannot attach to this target.)"),
            WireError::Unattachable { interrupted: true }
        );
        assert_eq!(
            WireError::decode(Some(&json!({ "code": "unattachable" })), "fallback"),
            WireError::Unattachable { interrupted: false }
        );
        assert_eq!(
            WireError::decode(None, "Runtime.callFunctionOn was cut off when another extension's UI took the debugger; browse is attached again."),
            WireError::Detached { interrupted: true, reattached: true }
        );
        assert_eq!(WireError::decode(None, "Target crashed"), WireError::Crashed);
        assert_eq!(WireError::decode(None, "Target crashed after 120 ms"), WireError::Crashed);
        assert_eq!(WireError::decode(None, "Extension disconnected"), WireError::Disconnected);
        assert_eq!(WireError::decode(None, "Extension disconnected after 200 ms"), WireError::Disconnected);
        assert_eq!(WireError::decode(None, "browse extension send queue is full"), WireError::Overloaded);
        assert_eq!(WireError::decode(None, "Invalid extension command"), WireError::Unsupported { op: String::new() });
        assert_eq!(WireError::decode(None, "timed out after 3 msgs"), WireError::Timeout { ms: 0 });
        assert_eq!(WireError::decode(None, "timed out hereafter 50 ms"), WireError::Timeout { ms: 0 });

        // Unanchored arbitrary text stays Protocol instead of being promoted.
        for raw in [
            "unexpected failure",
            "failed after 3 msgs",
            "hereafter 50 ms timed out",
            "Node is not attached to a document",
            "CSS feature is not supported",
            "Prefix: No tab with given id 7.",
            "Prefix: Cannot access a chrome-extension:// URL",
            "Prefix: Detached while handling command.",
            "Prefix: Debugger is not attached to the tab with id: 7.",
            "Prefix: Another debugger is already attached",
        ] {
            assert_eq!(WireError::decode(None, raw), WireError::Protocol { message: raw.into() }, "{raw}");
        }
    }

    #[test]
    fn bounds_legacy_navigation_nesting_and_timeout_scanning() {
        let deep = format!("{NAVIGATE_DETACHED_PREFIX}https://a.test\n").repeat(200) + "No tab with given id 7.";
        let WireError::NavDetached { url, cause } = WireError::decode(None, &deep) else {
            panic!("expected NavDetached");
        };
        assert_eq!(url, "https://a.test");
        assert!(matches!(cause.as_deref(), Some(WireError::Protocol { .. })), "{cause:?}");

        let repeated = format!("timed out {}", "after ".repeat(20_000));
        assert_eq!(parse_timeout_ms(&repeated), None);
        assert_eq!(WireError::decode(None, &repeated), WireError::Protocol { message: repeated });

        let short_repeated = format!("timed out {}after 250 ms", "after ".repeat(100));
        assert_eq!(WireError::decode(None, &short_repeated), WireError::Timeout { ms: 250 });
        assert_eq!(parse_timeout_ms("after 3 after within 40ms"), Some(40));
    }

    #[test]
    fn uncertain_delivery_never_suggests_retry() {
        for effect in [SideEffect::Click, SideEffect::Press, SideEffect::Drag, SideEffect::Fill, SideEffect::Type] {
            for protected_ui in [true, false] {
                let msg = effect.uncertain_message(protected_ui);
                assert!(msg.contains("may already have handled it"), "{effect:?} ({protected_ui}): {msg}");
                assert!(!msg.to_ascii_lowercase().contains("retry"), "{effect:?} ({protected_ui}): {msg}");
                assert!(!msg.to_ascii_lowercase().contains("try again"), "{effect:?} ({protected_ui}): {msg}");
            }
        }
        assert_eq!(Delivery::<u32>::Acked(1).into_result(), Ok(1));
        assert_eq!(Delivery::<u32>::NotSent(WireError::MissingTab).into_result(), Err(WireError::MissingTab));
        assert_eq!(
            Delivery::<u32>::Uncertain { err: WireError::Detached { interrupted: true, reattached: false }, effect: SideEffect::Press }.into_result(),
            Err(WireError::Detached { interrupted: true, reattached: false })
        );
    }

    #[test]
    fn replace_retry_clauses_preserves_urls_containing_retry() {
        let url = "https://example.com/retry-payment";
        let raw = format!(
            "Popup on ({url}). Press Escape, then retry: page won't see it. Or close it, then retry. Check the page before retrying. Wait, then try again. Try again in a few seconds. Lost; check the tab list and try again"
        );
        let out = replace_retry_clauses(&raw, NextStep::CheckFirst.clause());
        assert!(out.contains(url), "{out}");
        let without_url = out.replace(url, "").to_ascii_lowercase();
        assert!(!without_url.contains("retry") && !without_url.contains("try again"), "{out}");
    }
}
