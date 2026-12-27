//! Closed-ADT attachment state machine for an extension-driven tab's `chrome.debugger` session.
//!
//! Makes `protected_ui && unattachable`, `focused && detached`, and `reattaching` while healthy
//! `Attached` unrepresentable. All transitions go through the pure [`step_attach`] function, which
//! returns an optional [`AttachEffect`] for edge-triggered logging without performing I/O.

use std::collections::{BTreeSet, HashMap};

/// How a blocking extension ID was learned, preserving provenance so inferred IDs are discarded once
/// passive extension frames become ambiguous while explicit IDs reported by Chrome are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtAttribution {
    /// Explicitly named by Chrome or the extension in a refusal.
    Explicit(String),
    /// Inferred because every tracked passive extension frame belonged to this single known extension.
    Inferred(String),
    /// No explicit ID and no tracked passive frames to identify or contradict a prior attribution.
    Unknown,
    /// Multiple distinct passive frames, or at least one passive frame with an unknown ID.
    Ambiguous,
}

impl ExtAttribution {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Explicit(id) | Self::Inferred(id) => Some(id.as_str()),
            Self::Unknown | Self::Ambiguous => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockCause {
    ProtectedUi { ext_id: ExtAttribution },
    Unattachable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetachCause {
    Transient,
    Blocked(BlockCause),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachState {
    /// Top-level debugger is attached and not blocked by Chrome.
    Attached { focused: bool },
    /// Top-level debugger is still attached, but Chrome refused a command on this tab.
    Blocked { cause: BlockCause, focused: bool, reattaching: Option<u64> },
    /// Chrome detached the top-level debugger; `setup_tab` has not published a fresh attachment yet.
    Detached { cause: DetachCause, reattaching: Option<u64> },
}

impl Default for AttachState {
    fn default() -> Self {
        Self::Attached { focused: false }
    }
}

impl AttachState {
    pub fn is_attached(&self) -> bool {
        matches!(self, Self::Attached { .. })
    }

    pub fn is_detached(&self) -> bool {
        matches!(self, Self::Detached { .. })
    }

    pub fn block_cause(&self) -> Option<&BlockCause> {
        match self {
            Self::Attached { .. } | Self::Detached { cause: DetachCause::Transient, .. } => None,
            Self::Blocked { cause, .. } | Self::Detached { cause: DetachCause::Blocked(cause), .. } => Some(cause),
        }
    }

    pub fn is_protected_ui(&self) -> bool {
        matches!(self.block_cause(), Some(BlockCause::ProtectedUi { .. }))
    }

    pub fn is_unattachable(&self) -> bool {
        matches!(self.block_cause(), Some(BlockCause::Unattachable))
    }

    #[cfg(test)]
    pub fn is_blocked(&self) -> bool {
        self.block_cause().is_some()
    }

    pub fn is_focused(&self) -> bool {
        match *self {
            Self::Attached { focused, .. } | Self::Blocked { focused, .. } => focused,
            Self::Detached { .. } => false,
        }
    }

    pub fn reattaching_token(&self) -> Option<u64> {
        match *self {
            Self::Attached { .. } => None,
            Self::Blocked { reattaching, .. } | Self::Detached { reattaching, .. } => reattaching,
        }
    }

    #[cfg(test)]
    pub fn is_reattaching(&self) -> bool {
        self.reattaching_token().is_some()
    }

    pub fn blocking_ext_id(&self) -> Option<&str> {
        match self.block_cause() {
            Some(BlockCause::ProtectedUi { ext_id }) => ext_id.as_str(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachEvent {
    /// Chrome refused a command (or attach while still attached) on this tab.
    Blocked(BlockCause),
    /// Chrome detached the top-level debugger.
    Detached(DetachCause),
    /// A real top-level CDP command returned `Ok`. Clears `Blocked` -> `Attached`; leaves `Detached`
    /// unchanged because the `Page.navigate` `chrome.tabs.update` fallback does not reattach CDP.
    CommandSucceeded,
    /// The last tracked passive extension child frame detached or navigated to a non-restricted URL.
    PassiveFramesCleared,
    /// Tracked passive extension child frames became ambiguous (multiple extensions or an unknown ID);
    /// discards any previously inferred attribution while keeping explicit attribution intact.
    PassiveFramesAmbiguous,
    /// Sets focus-emulation state (`true` only applies while `Attached`; `false` also clears `Blocked`).
    SetFocused(bool),
    /// A background reattach loop claims ownership with a monotonic token.
    ReattachStarted(u64),
    /// A background reattach loop exited; clears `reattaching` only if it matches `token`.
    ReattachEnded(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachEffect {
    ProtectedUiChanged { blocked: bool, ext_id: Option<String> },
    Unattachable,
}

fn merge_attribution(prev: &ExtAttribution, next: ExtAttribution) -> ExtAttribution {
    match (prev, next) {
        (_, ExtAttribution::Explicit(id)) => ExtAttribution::Explicit(id),
        (ExtAttribution::Explicit(id), _) => ExtAttribution::Explicit(id.clone()),
        (_, ExtAttribution::Ambiguous) => ExtAttribution::Ambiguous,
        (_, ExtAttribution::Inferred(id)) => ExtAttribution::Inferred(id),
        (prev, ExtAttribution::Unknown) => prev.clone(),
    }
}

fn merge_cause(prev: Option<&BlockCause>, next: BlockCause) -> BlockCause {
    match (prev, next) {
        (Some(BlockCause::ProtectedUi { ext_id: prev }), BlockCause::ProtectedUi { ext_id: next }) => {
            BlockCause::ProtectedUi { ext_id: merge_attribution(prev, next) }
        }
        (_, next) => next,
    }
}

fn enter_effect(was_protected: bool, was_unattachable: bool, cause: &BlockCause) -> Option<AttachEffect> {
    match cause {
        BlockCause::ProtectedUi { ext_id } if !was_protected => {
            Some(AttachEffect::ProtectedUiChanged { blocked: true, ext_id: ext_id.as_str().map(str::to_string) })
        }
        BlockCause::Unattachable if !was_unattachable => Some(AttachEffect::Unattachable),
        _ => None,
    }
}

/// Pure transition function for [`AttachState`].
pub fn step_attach(state: AttachState, event: AttachEvent) -> (AttachState, Option<AttachEffect>) {
    match event {
        AttachEvent::Blocked(next) => {
            let was_protected = state.is_protected_ui();
            let was_unattachable = state.is_unattachable();
            let cause = merge_cause(state.block_cause(), next);
            let effect = enter_effect(was_protected, was_unattachable, &cause);
            let next_state = match state {
                AttachState::Attached { focused } => AttachState::Blocked { cause, focused, reattaching: None },
                AttachState::Blocked { focused, reattaching, .. } => AttachState::Blocked { cause, focused, reattaching },
                AttachState::Detached { reattaching, .. } => {
                    AttachState::Detached { cause: DetachCause::Blocked(cause), reattaching }
                }
            };
            (next_state, effect)
        }
        AttachEvent::Detached(next) => {
            let was_protected = state.is_protected_ui();
            let was_unattachable = state.is_unattachable();
            let reattaching = state.reattaching_token();
            let (cause, effect) = match next {
                // A bare detach event (e.g. after a `Target.getTargetInfo` probe already observed a block)
                // preserves the known block cause instead of wiping it out.
                DetachCause::Transient => (
                    state.block_cause().cloned().map(DetachCause::Blocked).unwrap_or(DetachCause::Transient),
                    None,
                ),
                DetachCause::Blocked(block) => {
                    let merged = merge_cause(state.block_cause(), block);
                    let effect = enter_effect(was_protected, was_unattachable, &merged);
                    (DetachCause::Blocked(merged), effect)
                }
            };
            (AttachState::Detached { cause, reattaching }, effect)
        }
        AttachEvent::CommandSucceeded => match state {
            AttachState::Blocked { cause, focused, .. } => {
                let effect = matches!(cause, BlockCause::ProtectedUi { .. })
                    .then_some(AttachEffect::ProtectedUiChanged { blocked: false, ext_id: None });
                (AttachState::Attached { focused }, effect)
            }
            other => (other, None),
        },
        AttachEvent::PassiveFramesCleared => match state {
            AttachState::Blocked { cause: BlockCause::ProtectedUi { .. }, focused, .. } => (
                AttachState::Attached { focused },
                Some(AttachEffect::ProtectedUiChanged { blocked: false, ext_id: None }),
            ),
            other => (other, None),
        },
        AttachEvent::PassiveFramesAmbiguous => {
            let next_state = match state {
                AttachState::Blocked { cause: BlockCause::ProtectedUi { ext_id: ExtAttribution::Inferred(_) }, focused, reattaching } => {
                    AttachState::Blocked { cause: BlockCause::ProtectedUi { ext_id: ExtAttribution::Ambiguous }, focused, reattaching }
                }
                AttachState::Detached { cause: DetachCause::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Inferred(_) }), reattaching } => {
                    AttachState::Detached { cause: DetachCause::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Ambiguous }), reattaching }
                }
                other => other,
            };
            (next_state, None)
        }
        AttachEvent::SetFocused(want) => {
            let next_state = match state {
                AttachState::Attached { .. } => AttachState::Attached { focused: want },
                AttachState::Blocked { cause, focused, reattaching } => {
                    AttachState::Blocked { cause, focused: focused && want, reattaching }
                }
                detached @ AttachState::Detached { .. } => detached,
            };
            (next_state, None)
        }
        AttachEvent::ReattachStarted(token) => {
            let next_state = match state {
                AttachState::Blocked { cause, focused, reattaching: None } => {
                    AttachState::Blocked { cause, focused, reattaching: Some(token) }
                }
                AttachState::Detached { cause, reattaching: None } => {
                    AttachState::Detached { cause, reattaching: Some(token) }
                }
                other => other,
            };
            (next_state, None)
        }
        AttachEvent::ReattachEnded(token) => {
            let next_state = match state {
                AttachState::Blocked { cause, focused, reattaching: Some(cur) } if cur == token => {
                    AttachState::Blocked { cause, focused, reattaching: None }
                }
                AttachState::Detached { cause, reattaching: Some(cur) } if cur == token => {
                    AttachState::Detached { cause, reattaching: None }
                }
                other => other,
            };
            (next_state, None)
        }
    }
}

/// Emits the relay log line for an edge transition returned by [`step_attach`].
pub fn log_attach_effect(
    tab: i64,
    effect: Option<AttachEffect>,
    method: Option<&str>,
    reason: Option<&str>,
    url: &str,
) {
    match effect {
        Some(AttachEffect::ProtectedUiChanged { blocked: true, ext_id }) => {
            crate::rlog!("tab.protected_ui", tabId = tab, blocked = true, method = method, reason = reason, extId = ext_id);
        }
        Some(AttachEffect::ProtectedUiChanged { blocked: false, .. }) => {
            crate::rlog!("tab.protected_ui", tabId = tab, blocked = false);
        }
        Some(AttachEffect::Unattachable) => {
            crate::rlog!("tab.unattachable", tabId = tab, method = method, url = crate::protocol::short_url(url));
        }
        None => {}
    }
}

/// Strictly sanitizes an extension ID to lowercase ASCII `[a-z0-9_-]{1,64}`.
pub fn sanitize_ext_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Extracts and strictly sanitizes the extension host from a `chrome-extension://<host>/...` URL.
pub fn ext_id_from_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("chrome-extension") {
        return None;
    }
    let host = rest.split(['/', '?', '#', '\\']).next()?;
    sanitize_ext_id(host)
}

/// Picks a sanitized explicit extension ID, or falls back to the single unique ID in `passive_frames`
/// when every tracked passive frame has a known ID (returning [`ExtAttribution::Ambiguous`] when any frame
/// has an unknown ID or multiple distinct extensions are present so we never blame the wrong one).
pub fn resolve_ext_id(explicit: Option<&str>, passive_frames: &HashMap<String, Option<String>>) -> ExtAttribution {
    if let Some(id) = explicit.and_then(sanitize_ext_id) {
        return ExtAttribution::Explicit(id);
    }
    if passive_frames.is_empty() {
        return ExtAttribution::Unknown;
    }
    if passive_frames.values().any(Option::is_none) {
        return ExtAttribution::Ambiguous;
    }
    let unique: BTreeSet<&str> = passive_frames.values().filter_map(Option::as_deref).collect();
    if unique.len() == 1 {
        ExtAttribution::Inferred(unique.into_iter().next().unwrap().to_string())
    } else {
        ExtAttribution::Ambiguous
    }
}

pub fn protected_ui_message(tab: i64, url: &str, ext_id: Option<&str>, next: browse_core::wire_error::NextStep) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    let who = match ext_id {
        Some(id) => format!("extension {id}; a password manager or passkey prompt, maybe"),
        None => "a password manager or passkey prompt, maybe".to_string(),
    };
    let step = next.clause();
    format!(
        "Another extension's popup ({who}) is covering the page in tab {tab}{page}, and Chrome blocks browse from the tab while it's open. Use the handoff tool if the user needs to complete it (such as a passkey or sign-in), or press Escape (without a ref or selector) to dismiss an unwanted autofill popup{step}: when that Escape dismisses a popup, the page doesn't receive it. The tab is still yours."
    )
}

pub fn unattachable_message(tab: i64, url: &str) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    format!(
        "Tab {tab} is stuck on a Chrome error page{page}: its last load failed (blocked by the browser or another extension), and Chrome doesn't let browse into that page. Close it with the tabs tool and open another with navigate (without tab). A tab the user lent has to be navigated by the user."
    )
}

pub fn navigate_detached_message(url: &str) -> String {
    let page = if url.is_empty() { String::new() } else { format!(", leaving it at {}", crate::protocol::short_url(url)) };
    format!(
        "Chrome detached browse from the tab while it navigated{page}: another extension or Chrome itself probably blocked the page (an extension's block page or a Chrome error page). Try another URL, or ask the user what blocks this one."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use browse_core::{EvictionBudget, PROTECTED_UI_EVICTION_LIMIT};

    fn pui(id: Option<&str>) -> BlockCause {
        BlockCause::ProtectedUi {
            ext_id: id.map_or(ExtAttribution::Unknown, |s| ExtAttribution::Explicit(s.to_string())),
        }
    }

    #[test]
    fn blocked_and_command_succeeded_transitions() {
        let s0 = AttachState::Attached { focused: true };
        assert!(s0.is_attached() && !s0.is_blocked() && !s0.is_detached() && s0.is_focused());
        assert_eq!(step_attach(s0.clone(), AttachEvent::CommandSucceeded), (s0.clone(), None));
        assert_eq!(step_attach(s0.clone(), AttachEvent::PassiveFramesCleared), (s0.clone(), None));

        let (s1, eff) = step_attach(s0, AttachEvent::Blocked(pui(Some("abc"))));
        assert_eq!(s1, AttachState::Blocked { cause: pui(Some("abc")), focused: true, reattaching: None });
        assert_eq!(eff, Some(AttachEffect::ProtectedUiChanged { blocked: true, ext_id: Some("abc".into()) }));
        assert!(s1.is_protected_ui() && !s1.is_unattachable() && s1.is_blocked() && !s1.is_attached());
        assert_eq!(s1.blocking_ext_id(), Some("abc"));

        // Repeated ProtectedUi without ext_id preserves the known ext_id and emits no duplicate log.
        let (s1b, eff) = step_attach(s1.clone(), AttachEvent::Blocked(pui(None)));
        assert_eq!(s1b.blocking_ext_id(), Some("abc"));
        assert_eq!(eff, None);

        // CommandSucceeded clears Blocked -> Attached and emits blocked=false.
        let (s2, eff) = step_attach(s1.clone(), AttachEvent::CommandSucceeded);
        assert_eq!(s2, AttachState::Attached { focused: true });
        assert_eq!(eff, Some(AttachEffect::ProtectedUiChanged { blocked: false, ext_id: None }));

        // PassiveFramesCleared clears Blocked(ProtectedUi) -> Attached, not Blocked(Unattachable).
        let (s3, eff) = step_attach(s1, AttachEvent::PassiveFramesCleared);
        assert_eq!(s3, AttachState::Attached { focused: true });
        assert_eq!(eff, Some(AttachEffect::ProtectedUiChanged { blocked: false, ext_id: None }));

        let (u, eff) = step_attach(s3, AttachEvent::Blocked(BlockCause::Unattachable));
        assert_eq!(eff, Some(AttachEffect::Unattachable));
        assert!(u.is_unattachable() && !u.is_protected_ui());
        assert_eq!(step_attach(u.clone(), AttachEvent::PassiveFramesCleared), (u.clone(), None));
        assert_eq!(step_attach(u.clone(), AttachEvent::Blocked(BlockCause::Unattachable)), (u.clone(), None));
        let (u_cleared, eff) = step_attach(u, AttachEvent::CommandSucceeded);
        assert_eq!(u_cleared, AttachState::Attached { focused: true });
        assert_eq!(eff, None);
    }

    #[test]
    fn protected_ui_and_unattachable_are_mutually_exclusive() {
        let (s, _) = step_attach(AttachState::default(), AttachEvent::Blocked(pui(Some("ext1"))));
        let (s, eff) = step_attach(s, AttachEvent::Blocked(BlockCause::Unattachable));
        assert!(s.is_unattachable() && !s.is_protected_ui());
        assert_eq!(s.blocking_ext_id(), None);
        assert_eq!(eff, Some(AttachEffect::Unattachable));

        let (s, eff) = step_attach(s, AttachEvent::Blocked(pui(Some("ext2"))));
        assert!(s.is_protected_ui() && !s.is_unattachable());
        assert_eq!(s.blocking_ext_id(), Some("ext2"));
        assert_eq!(eff, Some(AttachEffect::ProtectedUiChanged { blocked: true, ext_id: Some("ext2".into()) }));
    }

    #[test]
    fn detached_drops_focus_preserves_block_and_ignores_command_succeeded() {
        let s = AttachState::Attached { focused: true };
        let (d, eff) = step_attach(s, AttachEvent::Detached(DetachCause::Transient));
        assert_eq!(d, AttachState::Detached { cause: DetachCause::Transient, reattaching: None });
        assert_eq!(eff, None);
        assert!(!d.is_focused() && d.is_detached() && !d.is_blocked());

        // SetFocused(true) and CommandSucceeded and PassiveFramesCleared never leave Detached.
        assert_eq!(step_attach(d.clone(), AttachEvent::SetFocused(true)), (d.clone(), None));
        assert_eq!(step_attach(d.clone(), AttachEvent::CommandSucceeded), (d.clone(), None));
        assert_eq!(step_attach(d.clone(), AttachEvent::PassiveFramesCleared), (d.clone(), None));

        // Blocked while Detached stays Detached(Blocked).
        let (db, eff) = step_attach(d, AttachEvent::Blocked(pui(Some("lp"))));
        assert_eq!(db, AttachState::Detached { cause: DetachCause::Blocked(pui(Some("lp"))), reattaching: None });
        assert_eq!(eff, Some(AttachEffect::ProtectedUiChanged { blocked: true, ext_id: Some("lp".into()) }));
        assert_eq!(step_attach(db.clone(), AttachEvent::CommandSucceeded), (db.clone(), None));
        assert_eq!(step_attach(db.clone(), AttachEvent::PassiveFramesCleared), (db.clone(), None));

        // Transient detach after Blocked preserves the prior block cause and ext_id.
        let blocked = AttachState::Blocked { cause: pui(Some("lp")), focused: true, reattaching: Some(9) };
        let (dt, eff) = step_attach(blocked, AttachEvent::Detached(DetachCause::Transient));
        assert_eq!(dt, AttachState::Detached { cause: DetachCause::Blocked(pui(Some("lp"))), reattaching: Some(9) });
        assert_eq!(eff, None);

        // Detached(Blocked(ProtectedUi(None))) keeps prior ext_id and doesn't re-log.
        let (dt2, eff) = step_attach(dt, AttachEvent::Detached(DetachCause::Blocked(pui(None))));
        assert_eq!(dt2.blocking_ext_id(), Some("lp"));
        assert_eq!(eff, None);
    }

    #[test]
    fn focus_only_enables_while_attached_and_clears_while_blocked() {
        let (s, _) = step_attach(AttachState::default(), AttachEvent::SetFocused(true));
        assert!(s.is_focused());
        let (b, _) = step_attach(s, AttachEvent::Blocked(pui(None)));
        assert!(b.is_focused());
        let (b, _) = step_attach(b, AttachEvent::SetFocused(false));
        assert!(!b.is_focused());
        let (b, _) = step_attach(b, AttachEvent::SetFocused(true));
        assert!(!b.is_focused(), "must not enable focus while Blocked");
    }

    #[test]
    fn reattach_tokens_ignore_attached_duplicates_and_stale_ends() {
        let a = AttachState::default();
        assert_eq!(step_attach(a.clone(), AttachEvent::ReattachStarted(1)), (a.clone(), None));
        assert_eq!(step_attach(a.clone(), AttachEvent::ReattachEnded(1)), (a, None));

        for initial in [
            AttachState::Blocked { cause: pui(None), focused: false, reattaching: None },
            AttachState::Detached { cause: DetachCause::Transient, reattaching: None },
        ] {
            let (s1, _) = step_attach(initial, AttachEvent::ReattachStarted(10));
            assert_eq!(s1.reattaching_token(), Some(10));
            // Duplicate start is ignored.
            let (s2, _) = step_attach(s1.clone(), AttachEvent::ReattachStarted(11));
            assert_eq!(s2.reattaching_token(), Some(10));
            // Stale loop exiting does not clear token 10.
            let (s3, _) = step_attach(s2, AttachEvent::ReattachEnded(9));
            assert_eq!(s3.reattaching_token(), Some(10));
            // Fresh attach + second detach + new loop (20); old loop (10) exiting cannot clear 20.
            let fresh = AttachState::default();
            assert!(!fresh.is_reattaching());
            let (d2, _) = step_attach(fresh, AttachEvent::Detached(DetachCause::Transient));
            let (d2, _) = step_attach(d2, AttachEvent::ReattachStarted(20));
            let (d2, _) = step_attach(d2, AttachEvent::ReattachEnded(10));
            assert_eq!(d2.reattaching_token(), Some(20));
            // Matching end clears token.
            let (done, _) = step_attach(s3, AttachEvent::ReattachEnded(10));
            assert!(!done.is_reattaching());
        }
    }

    #[test]
    fn ext_id_sanitization_and_passive_frame_resolution() {
        assert_eq!(
            ext_id_from_url("chrome-extension://HDOKIEJNPIMAKEDHAJHDLCEGLBEPKGNO/icon.html?a=1#b"),
            Some("hdokiejnpimakedhajhdlceglbepkgno".into())
        );
        assert_eq!(ext_id_from_url("CHROME-EXTENSION://ext_1-a/popup.html"), Some("ext_1-a".into()));
        assert_eq!(ext_id_from_url("https://example.com/"), None);
        assert_eq!(ext_id_from_url("chrome-extension:///nohost"), None);
        assert_eq!(ext_id_from_url("chrome-extension://bad.host/x"), None);
        assert_eq!(ext_id_from_url("chrome-extension://bad\nhost/x"), None);
        assert_eq!(ext_id_from_url("chrome-extension://[bad/x"), None);
        assert_eq!(sanitize_ext_id(&"a".repeat(64)), Some("a".repeat(64)));
        assert_eq!(sanitize_ext_id(&"a".repeat(65)), None);
        assert_eq!(sanitize_ext_id("   "), None);

        let mut frames = HashMap::new();
        assert_eq!(resolve_ext_id(None, &frames), ExtAttribution::Unknown);
        // An unknown-ID passive frame makes attribution ambiguous, even alongside a single known extension.
        frames.insert("f1".into(), None);
        assert_eq!(resolve_ext_id(None, &frames), ExtAttribution::Ambiguous);
        frames.insert("f2".into(), Some("ext_a".into()));
        assert_eq!(resolve_ext_id(None, &frames), ExtAttribution::Ambiguous);
        frames.remove("f1");
        frames.insert("f3".into(), Some("ext_a".into()));
        assert_eq!(resolve_ext_id(None, &frames), ExtAttribution::Inferred("ext_a".into()));
        // Invalid explicit ID falls back to the single unique passive frame.
        assert_eq!(resolve_ext_id(Some("bad/id"), &frames), ExtAttribution::Inferred("ext_a".into()));
        // Multiple distinct extensions: never blame the wrong one unless explicit is valid.
        frames.insert("f4".into(), Some("ext_b".into()));
        assert_eq!(resolve_ext_id(None, &frames), ExtAttribution::Ambiguous);
        assert_eq!(resolve_ext_id(Some("EXT_B"), &frames), ExtAttribution::Explicit("ext_b".into()));

        // Inferred A is discarded when B joins and another anonymous refusal arrives (or frames become ambiguous).
        let (s, _) = step_attach(AttachState::default(), AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Inferred("ext_a".into()) }));
        assert_eq!(s.blocking_ext_id(), Some("ext_a"));
        let (s_amb, eff) = step_attach(s.clone(), AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: resolve_ext_id(None, &frames) }));
        assert_eq!(s_amb.blocking_ext_id(), None);
        assert_eq!(eff, None);
        let (s_ev, _) = step_attach(s, AttachEvent::PassiveFramesAmbiguous);
        assert_eq!(s_ev.blocking_ext_id(), None);

        // Explicit A survives ambiguous passive frames and anonymous follow-up refusals, and is replaced only by a new explicit ID.
        let (se, _) = step_attach(AttachState::default(), AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Explicit("ext_a".into()) }));
        let (se, _) = step_attach(se, AttachEvent::PassiveFramesAmbiguous);
        assert_eq!(se.blocking_ext_id(), Some("ext_a"));
        let (se, _) = step_attach(se, AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Ambiguous }));
        assert_eq!(se.blocking_ext_id(), Some("ext_a"));
        let (se, _) = step_attach(se, AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Explicit("ext_b".into()) }));
        assert_eq!(se.blocking_ext_id(), Some("ext_b"));
    }

    #[test]
    fn eviction_budget_caps_without_overflow_and_rejects_other_tabs() {
        let budget = EvictionBudget::new(7);
        let clone = budget.clone();
        assert!(budget.allows(7));
        assert!(!budget.allows(8));
        assert!(!budget.take(8));
        assert!(!budget.evicted());

        for _ in 0..PROTECTED_UI_EVICTION_LIMIT {
            assert!(budget.take(7));
        }
        for _ in 0..16 {
            assert!(!clone.take(7));
        }
        // Wrong tab cannot reset or mark evicted.
        budget.reset_on_input(8);
        assert!(!budget.take(7));
        budget.note_evicted(8);
        assert!(!clone.evicted());

        budget.note_evicted(7);
        assert!(clone.evicted());
        clone.reset_on_input(7);
        assert!(budget.take(7));
    }
}
