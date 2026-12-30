//! One tab's CDP connection: commands go through the extension's chrome.debugger (child sessions by their
//! sessionId), after the relay's guardrails and the tab's allowlist; events come from the tab's broadcast.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::wire_error::{NextStep, replace_retry_clauses};
use browse_core::{EvictionBudget, NetQuiet, NetQuietDisarm, TabId, WireError};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::link::{CloseCause, Link, RpcError};
use crate::relay::{AttachEvent, BlockCause, Relay, State, log_attach_effect, protected_ui_message, resolve_ext_id, unattachable_message};

/// How long a command waits on a tab another extension's popup blocks: well under a tool's own deadline (snapshot's
/// 10 s), so the caller hears about the popup instead of a timeout.
const PROTECTED_UI_TIMEOUT: Duration = Duration::from_secs(3);
/// How long an unanswered command waits before checking debugger liveness when a passive extension child frame is
/// tracked on the tab. Healthy slow commands keep running when the probe answers.
const PASSIVE_LIVENESS_INTERVAL: Duration = Duration::from_secs(2);
/// How long the independent `Target.getTargetInfo` liveness probe waits before treating the tab as silently blocked.
const PASSIVE_LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// Matches `INTERRUPTED_COMMAND` in `browse-page`'s `snapshot.rs` (prefix of `wire.ts`'s `INTERRUPTED_COMMAND`).
const INTERRUPTED_PREFIX: &str = "was cut off when another extension's UI took the debugger";
/// Follows a command cut off when foreign extension UI took the debugger (without advising a blind retry).
const INTERRUPTED_COMMAND: &str = "was cut off when another extension's UI took the debugger; browse is attached again but didn't send it twice, since it may already have run. Check the page before sending it again.";

pub struct TabCdp {
    pub relay: Arc<Relay>,
    pub tab: TabId,
    pub events: broadcast::WeakSender<CdpEvent>,
    /// Explicit eviction capability for scoped views; always `None` on the cached `ExtensionTab` handle.
    pub eviction: Option<EvictionBudget>,
}

fn check_first(message: &str) -> String {
    replace_retry_clauses(message, NextStep::CheckFirst.clause())
}

fn cdp_error(error: RpcError) -> CdpError {
    match error {
        RpcError::NotConnected(_) => CdpError::Disconnected,
        RpcError::Timeout { message, ms } => ms.map_or(CdpError::Protocol(message), CdpError::Timeout),
        RpcError::Wire { message, kind, .. } => match kind {
            WireError::Timeout { ms } if ms > 0 => CdpError::Timeout(ms),
            WireError::MissingTab => CdpError::TargetClosed,
            WireError::NotAttached => CdpError::Detached(message),
            WireError::Disconnected => CdpError::Disconnected,
            WireError::Detached { interrupted: false, .. } => CdpError::Detached(message),
            WireError::Detached { interrupted: true, reattached } => CdpError::Interrupted {
                message: format!(
                    "Command was cut off when the debugger detached ({}) and may already have run. Check the page before sending it again.",
                    check_first(&message),
                ),
                reattached,
            },
            WireError::Unattachable { interrupted: true } => CdpError::Interrupted {
                message: format!(
                    "Command was cut off when the debugger detached ({}) and may already have run. Check the page before sending it again.",
                    check_first(&message),
                ),
                reattached: false,
            },
            WireError::Unattachable { interrupted: false } => CdpError::Unattachable(message),
            WireError::ProtectedUi { interrupted: true, .. } => CdpError::ProtectedUi {
                message: format!("Command {INTERRUPTED_PREFIX} and may already have run. {}", check_first(&message)),
                interrupted: true,
            },
            WireError::ProtectedUi { interrupted: false, .. } => CdpError::ProtectedUi { message, interrupted: false },
            _ => CdpError::Protocol(message),
        },
        RpcError::Closed { message, interrupted: true, .. } => CdpError::Interrupted {
            message: format!(
                "Command was cut off when the connection closed ({}) and may already have run. Check the page before sending it again.",
                check_first(&message),
            ),
            reattached: false,
        },
        RpcError::Closed { cause: CloseCause::TargetClosed | CloseCause::TargetCrashed, interrupted: false, .. } => {
            CdpError::TargetClosed
        }
        RpcError::Closed { cause: CloseCause::Disconnected, interrupted: false, .. } => CdpError::Disconnected,
    }
}

fn evict_error(error: anyhow::Error) -> CdpError {
    match error.downcast::<RpcError>() {
        Ok(rpc) => cdp_error(rpc),
        Err(other) => CdpError::Protocol(other.to_string()),
    }
}

fn is_interrupted_rpc(error: &RpcError) -> bool {
    matches!(
        error,
        RpcError::Closed { interrupted: true, .. }
            | RpcError::Wire {
                kind: WireError::Detached { interrupted: true, .. }
                    | WireError::ProtectedUi { interrupted: true, .. }
                    | WireError::Unattachable { interrupted: true },
                ..
            }
    )
}

fn preserve_interrupted(evict_err: CdpError) -> CdpError {
    match evict_err {
        CdpError::Interrupted { message, .. } => CdpError::Interrupted { message, reattached: false },
        CdpError::ProtectedUi { message, interrupted: true } => CdpError::ProtectedUi { message, interrupted: true },
        CdpError::ProtectedUi { message, interrupted: false } => CdpError::ProtectedUi {
            message: format!(
                "Command was cut off mid-flight and may already have run; recovery also failed. {}",
                check_first(&message),
            ),
            interrupted: true,
        },
        other => CdpError::Interrupted {
            message: format!(
                "Command was cut off mid-flight and may already have run; recovery also failed. {}",
                check_first(&other.to_string()),
            ),
            reattached: false,
        },
    }
}

/// Read-only / idempotent CDP methods that are safe to replay once after a mid-flight detach.
fn is_replayable_cdp(method: &str) -> bool {
    let Some((_, name)) = method.split_once('.') else { return false };
    matches!(
        name,
        "enable" | "disable" | "describeNode" | "captureScreenshot" | "createIsolatedWorld" | "setLifecycleEventsEnabled" | "setAutoAttach"
    ) || name.strip_prefix("get").is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
}

/// Whether `error` looks like Chrome detaching the debugger mid-command (e.g. an autofill popup taking focus).
fn is_autofill_detach(error: &RpcError) -> bool {
    matches!(error, RpcError::Wire { kind: WireError::Detached { .. } | WireError::NotAttached, .. })
}

/// Whether a root CDP command interacts with the page and needs focus emulation so Chromium does not throttle it.
/// Inspection-only commands (`Runtime.*`, `DOM.get*`, `Accessibility.*`, `Page.captureScreenshot`, `Page.printToPDF`,
/// etc.) leave focus and `visibilityState` unchanged, including inside read-only `execute` scripts.
fn needs_focus_emulation(method: &str) -> bool {
    method.starts_with("Input.")
        || matches!(
            method,
            "Page.navigate" | "Page.navigateToHistoryEntry" | "Page.reload" | "DOM.setFileInputFiles"
        )
}

/// Whether a tool drives the page interactively and should acquire focus emulation on its first root CDP command
/// (before selector resolution and actionability checks) rather than waiting for `Input.*`.
/// Inspection-only tools and `execute` itself return `false`; inside `execute`, `browse_page::in_script` exposes the
/// active sub-tool name (and input tools also mark their tab via `Browser::check_input`).
pub(crate) fn is_interactive_tool(name: &str) -> bool {
    matches!(
        name,
        "navigate" | "click" | "fill" | "type" | "press" | "select" | "hover" | "drag" | "scroll" | "upload"
    )
}

/// Whether a completed CDP command delivered substantive user input (not a hover move or key/button release),
/// so an autofill popup evicted earlier is no longer treated as reopening in a loop.
fn is_substantive_input(method: &str, params: &Value) -> bool {
    let kind = params.get("type").and_then(Value::as_str);
    match method {
        "Input.insertText" | "Input.imeSetComposition" => true,
        "Input.dispatchKeyEvent" => matches!(kind, Some("keyDown" | "rawKeyDown" | "char")),
        "Input.dispatchMouseEvent" => matches!(kind, Some("mousePressed" | "mouseWheel")),
        "Input.dispatchTouchEvent" => matches!(kind, Some("touchStart")),
        _ => false,
    }
}

/// Begins with the same words as `protected_ui_message`, so callers treat it as another extension's popup.
pub(crate) fn reopening_message(tab: TabId, url: &str, next: NextStep) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    let step = next.clause();
    format!(
        "Another extension's popup (a password manager or autofill menu, maybe) reopened in tab {tab}{page} each time browse dismissed it, so browse stopped dismissing it. It likely opens whenever the field gets focus. Use the handoff tool so the user can fill the field or close the popup{step}. The tab is still yours."
    )
}

/// Connection and attachment identity captured when a passive-frame liveness probe starts, so a probe that finishes
/// after a reconnect or reattachment cannot mark the recovered attachment blocked or interrupt healthy commands.
pub(crate) struct ProbeFence {
    link: Arc<Link>,
    local: i64,
    attachment_epoch: u64,
}

enum LivenessSnapshot {
    Gone,
    Protected(String),
    Idle,
    Probe(ProbeFence),
}

impl TabCdp {
    /// Evicts foreign extension UI and reattaches under `budget` (the slot is consumed inside `reattach_lock` after
    /// checking `epoch`, so concurrent callers share one eviction).
    async fn evict(&self, epoch: u64, budget: &EvictionBudget, next: NextStep) -> Result<(), CdpError> {
        self.relay.evict_and_reattach(self.tab, epoch, budget, next).await.map_err(evict_error)
    }

    fn liveness_snapshot(&self) -> LivenessSnapshot {
        let st = self.relay.st();
        let Some(entry) = st.tabs.get(&self.tab) else {
            return LivenessSnapshot::Gone;
        };
        let Some(ext) = entry.extension() else {
            return LivenessSnapshot::Gone;
        };
        if ext.attach.is_protected_ui() {
            return LivenessSnapshot::Protected(protected_ui_message(self.tab, &entry.url, ext.attach.blocking_ext_id(), NextStep::CheckFirst));
        }
        if ext.passive_frames.is_empty() {
            return LivenessSnapshot::Idle;
        }
        let Some((link, local)) = st.browser_tab(self.tab) else {
            return LivenessSnapshot::Gone;
        };
        LivenessSnapshot::Probe(ProbeFence { link, local, attachment_epoch: entry.attachment_epoch })
    }

    #[cfg(test)]
    pub(crate) fn probe_fence_for_test(&self) -> Option<ProbeFence> {
        match self.liveness_snapshot() {
            LivenessSnapshot::Probe(fence) => Some(fence),
            _ => None,
        }
    }

    fn probe_fence_matches(&self, st: &State, fence: &ProbeFence) -> bool {
        if !st.is_current_link(&fence.link) {
            return false;
        }
        let Some((link, local)) = st.browser_tab(self.tab) else {
            return false;
        };
        if !Arc::ptr_eq(&link, &fence.link) || local != fence.local {
            return false;
        }
        st.tabs
            .get(&self.tab)
            .is_some_and(|entry| entry.extension().is_some() && entry.attachment_epoch == fence.attachment_epoch)
    }

    /// Applies the outcome of a side-effect-free `Target.getTargetInfo` liveness probe, verifying `fence` under the
    /// same `relay.st()` lock as any state mutation so a stale probe cannot block, unblock, or remove a recovered tab.
    pub(crate) fn apply_probe_result(
        &self,
        method: &str,
        fence: &ProbeFence,
        res: Result<Result<Value, RpcError>, tokio::time::error::Elapsed>,
    ) -> Option<RpcError> {
        match res {
            Ok(Ok(_)) => None,
            Err(_) | Ok(Err(RpcError::Timeout { .. })) => {
                let mut st = self.relay.st();
                if !self.probe_fence_matches(&st, fence) {
                    return None;
                }
                let entry = st.tabs.get_mut(&self.tab)?;
                let url = entry.url.clone();
                let ext = entry.extension_mut()?;
                if !ext.attach.is_protected_ui() {
                    if ext.passive_frames.is_empty() {
                        return None;
                    }
                    let ext_id = resolve_ext_id(None, &ext.passive_frames);
                    let effect = ext.apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id }));
                    log_attach_effect(self.tab, effect, Some(method), Some("liveness-timeout"), "");
                }
                Some(RpcError::protected_ui(protected_ui_message(self.tab, &url, ext.attach.blocking_ext_id(), NextStep::CheckFirst), true))
            }
            Ok(Err(RpcError::Wire { kind: WireError::ProtectedUi { ext_id, .. }, .. })) => {
                let mut st = self.relay.st();
                if !self.probe_fence_matches(&st, fence) {
                    return None;
                }
                let entry = st.tabs.get_mut(&self.tab)?;
                let url = entry.url.clone();
                let ext = entry.extension_mut()?;
                let ext_id = resolve_ext_id(ext_id.as_deref(), &ext.passive_frames);
                let effect = ext.apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id }));
                log_attach_effect(self.tab, effect, Some("Target.getTargetInfo"), None, "");
                Some(RpcError::protected_ui(protected_ui_message(self.tab, &url, ext.attach.blocking_ext_id(), NextStep::CheckFirst), true))
            }
            Ok(Err(RpcError::Wire { kind: WireError::Unattachable { .. }, .. })) => {
                let mut st = self.relay.st();
                if !self.probe_fence_matches(&st, fence) {
                    return None;
                }
                let entry = st.tabs.get_mut(&self.tab)?;
                let url = entry.url.clone();
                let ext = entry.extension_mut()?;
                let effect = ext.apply_attach(AttachEvent::Blocked(BlockCause::Unattachable));
                log_attach_effect(self.tab, effect, Some("Target.getTargetInfo"), None, &url);
                Some(RpcError::unattachable(unattachable_message(self.tab, &url), true))
            }
            Ok(Err(RpcError::Wire { message, kind: WireError::NotAttached | WireError::Detached { .. }, origin })) => {
                let st = self.relay.st();
                if !self.probe_fence_matches(&st, fence) {
                    return None;
                }
                let entry = st.tabs.get(&self.tab)?;
                let ext = entry.extension()?;
                if ext.attach.is_protected_ui() {
                    Some(RpcError::protected_ui(protected_ui_message(self.tab, &entry.url, ext.attach.blocking_ext_id(), NextStep::CheckFirst), true))
                } else if ext.attach.is_unattachable() {
                    Some(RpcError::unattachable(unattachable_message(self.tab, &entry.url), true))
                } else {
                    Some(RpcError::Wire { message, kind: WireError::Detached { interrupted: true, reattached: false }, origin })
                }
            }
            Ok(Err(err @ RpcError::Wire { kind: WireError::MissingTab, .. })) => self
                .relay
                .forget_missing_tab_fenced(&fence.link, self.tab, fence.local, fence.attachment_epoch, "Target.getTargetInfo")
                .then_some(err),
            Ok(Err(_)) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_silent_protected_ui(&self, method: &str, fence: &ProbeFence) -> bool {
        self.apply_probe_result(method, fence, Ok(Err(RpcError::Timeout { message: String::new(), ms: None }))).is_some()
    }

    /// Sends a CDP command, failing fast when the tab is already blocked and otherwise probing
    /// `Target.getTargetInfo` every `PASSIVE_LIVENESS_INTERVAL` while a passive extension frame is present.
    /// A healthy slow command (whose probe answers `Ok`) is never cancelled or penalized.
    async fn send_with_liveness(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        protected: bool,
        focus_guard: Option<crate::presentation::FocusOrderGuard<'_>>,
        block_in_handoff: bool,
    ) -> Result<Value, RpcError> {
        if protected {
            return self.relay.debugger_ordered(self.tab, session_id, method, params, Some(PROTECTED_UI_TIMEOUT), focus_guard, block_in_handoff).await;
        }
        let call = self.relay.debugger_ordered(self.tab, session_id, method, params, None, focus_guard, block_in_handoff);
        tokio::pin!(call);
        loop {
            tokio::select! {
                biased;
                res = &mut call => return res,
                _ = tokio::time::sleep(PASSIVE_LIVENESS_INTERVAL) => {}
            }
            let fence = match self.liveness_snapshot() {
                LivenessSnapshot::Gone => return call.await,
                LivenessSnapshot::Protected(message) => {
                    return Err(RpcError::protected_ui(message, true));
                }
                LivenessSnapshot::Idle => continue,
                LivenessSnapshot::Probe(fence) => fence,
            };
            let probe_wire = json!({ "tabId": fence.local, "method": "Target.getTargetInfo", "params": {} });
            let probe = tokio::time::timeout(
                PASSIVE_LIVENESS_PROBE_TIMEOUT,
                fence.link.call("debugger.sendCommand", probe_wire, None),
            );
            tokio::select! {
                biased;
                res = &mut call => return res,
                probe_res = probe => {
                    if let Some(err) = self.apply_probe_result(method, &fence, probe_res) {
                        return Err(err);
                    }
                }
            }
        }
    }

    /// Chrome doesn't announce targets the relay's own auto-attach already attached: replay them.
    fn replay_children(&self) {
        let st = self.relay.st();
        let Some(ext) = st.tabs.get(&self.tab).and_then(|t| t.extension()) else { return };
        for (session, child) in &ext.children {
            let params = json!({
                "sessionId": session,
                "targetInfo": { "targetId": child.target_id, "type": child.kind, "url": child.url, "title": "", "attached": true, "canAccessOpener": false },
                "waitingForDebugger": false,
            });
            let _ = ext.events.send(CdpEvent { method: "Target.attachedToTarget".into(), params, session_id: None });
        }
    }

    /// The pages cookies and storage may be used for: this tab's, its opener's and popups', and its group's.
    fn page_urls(&self) -> Vec<String> {
        let st = self.relay.st();
        let Some(me) = st.tabs.get(&self.tab) else { return Vec::new() };
        let group = me.options.group.clone();
        st.tabs
            .values()
            .filter(|t| t.id() == self.tab || t.opener == Some(self.tab) || me.opener == Some(t.id()) || (group.is_some() && t.owner == crate::relay::Owner::Relay && t.options.group == group))
            .map(|t| t.url.clone())
            .collect()
    }
}

#[async_trait]
impl Cdp for TabCdp {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError> {
        let params = if params.is_null() { json!({}) } else { params };
        let options = {
            let st = self.relay.st();
            let Some(tab) = st.tabs.get(&self.tab) else { return Err(CdpError::TargetClosed) };
            if st.tabs.is_crashed(self.tab) {
                return Err(CdpError::Protocol(format!("Target crashed: tab {}", self.tab)));
            }
            tab.options.clone()
        };
        if let Some(refusal) = crate::guardrails::guard(method, &params, options.read_only, &|| self.page_urls()) {
            return Err(CdpError::Protocol(refusal));
        }
        if method == "Page.navigate" && session_id.is_none() {
            let url = params.get("url").and_then(Value::as_str).unwrap_or("about:blank");
            if let Some(refusal) = self.relay.navigation_refusal(&options, Some(self.tab), method, url).await {
                return Err(CdpError::Protocol(refusal));
            }
        }
        if let Some(tab) = self.relay.st().tabs.get_mut(&self.tab) {
            tab.touch();
        }
        let top_level_navigate = method == "Page.navigate" && session_id.is_none() && params.get("frameId").is_none();
        let budget = self.eviction.as_ref().filter(|b| b.allows(self.tab));
        let (protected, detached, evict_allowed, epoch) = {
            let st = self.relay.st();
            let handoff = st.tabs.has_handoff(self.tab);
            let closing = st.tabs.is_closing(self.tab);
            match st.tabs.get(&self.tab) {
                Some(entry) => match entry.extension() {
                    Some(ext) => (
                        ext.attach.is_protected_ui(),
                        ext.attach.is_detached(),
                        budget.is_some() && !handoff && !closing && !entry.options.read_only,
                        entry.attachment_epoch,
                    ),
                    None => (false, false, false, 0),
                },
                None => return Err(CdpError::TargetClosed),
            }
        };
        if !evict_allowed {
            // Preserve foreign extension UI: try one plain non-evicting reattach if detached, failing fast if blocked.
            // Top-level `Page.navigate` bypasses this so the extension's `chrome.tabs.update` fallback can rescue it.
            if detached && !top_level_navigate {
                self.relay.try_reattach_now(self.tab).await.map_err(cdp_error)?;
            }
        } else if (detached || protected)
            && let Some(budget) = budget
        {
            // Explicit eviction authorized for this call (`press Escape` or mid-`fill`/`type` autofill): clear foreign UI up front.
            self.evict(epoch, budget, NextStep::Retry).await?;
            if session_id.is_some() {
                return Err(CdpError::Detached(format!("{method} {INTERRUPTED_COMMAND}")));
            }
        }
        let focus_guard = if session_id.is_none()
            && !options.read_only
            && method != "Emulation.setFocusEmulationEnabled"
            && (needs_focus_emulation(method) || self.relay.call_is_interactive(self.tab))
        {
            self.relay.focus_for_call(self.tab).await
        } else {
            None
        };
        let params = if method == "Emulation.setFocusEmulationEnabled" && session_id.is_none() {
            json!({ "enabled": self.relay.st().tabs.get(&self.tab).is_some_and(|t| t.is_focused()) })
        } else {
            params
        };
        let block_in_handoff = !crate::guardrails::allowed_during_handoff(method, &params);
        let auto_attach = method == "Target.setAutoAttach" && session_id.is_none() && params["autoAttach"] == true;
        let substantive_input = is_substantive_input(method, &params);
        // A tab another extension's popup blocks may never answer: fail fast so the caller hears why.
        let (protected, send_epoch) = self
            .relay
            .st()
            .tabs
            .get(&self.tab)
            .and_then(|entry| entry.extension().map(|e| (e.attach.is_protected_ui(), entry.attachment_epoch)))
            .unwrap_or((false, 0));
        let result = match self.send_with_liveness(session_id, method, params.clone(), protected, focus_guard, block_in_handoff).await {
            Ok(result) => result,
            Err(error)
                if (matches!(error, RpcError::Wire { kind: WireError::ProtectedUi { .. }, .. }) || is_autofill_detach(&error))
                    && budget.is_some_and(|b| self.relay.evict_authorized(self.tab, b)) =>
            {
                let budget = budget.unwrap();
                let interrupted = is_interrupted_rpc(&error);
                let refused_before_exec = matches!(error, RpcError::Wire { kind: WireError::ProtectedUi { interrupted: false, .. }, .. });
                let next = if interrupted { NextStep::CheckFirst } else { NextStep::Retry };
                if let Err(evict_err) = self.evict(send_epoch, budget, next).await {
                    return Err(if interrupted { preserve_interrupted(evict_err) } else { evict_err });
                }
                if session_id.is_none() && (refused_before_exec || is_replayable_cdp(method)) {
                    self.relay.debugger_ordered(self.tab, None, method, params, None, None, block_in_handoff).await.map_err(cdp_error)?
                } else {
                    return Err(CdpError::Interrupted { message: format!("{method} {INTERRUPTED_COMMAND}"), reattached: true });
                }
            }
            Err(error) => return Err(cdp_error(error)),
        };
        if auto_attach {
            self.replay_children();
        }
        if substantive_input && let Some(budget) = budget {
            budget.reset_on_input(self.tab);
        }
        Ok(crate::guardrails::scope_result(method, result, &|| self.page_urls()))
    }

    /// The extension's per-tab request tracker (`net.quiet`), when it announced `net-quiet` and is watching the tab.
    async fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> Result<Option<NetQuiet>, CdpError> {
        let found = self.relay.st().browser_tab(self.tab);
        let Some((link, local)) = found else { return Err(CdpError::Disconnected) };
        link.net_quiet(local, quiet, max, disarm).await.map_err(cdp_error)
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        match self.events.upgrade() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }

    fn with_eviction(&self, budget: EvictionBudget) -> Option<Arc<dyn Cdp>> {
        if !budget.allows(self.tab) {
            return None;
        }
        let view: Arc<dyn Cdp> = Arc::new(Self {
            relay: self.relay.clone(),
            tab: self.tab,
            events: self.events.clone(),
            eviction: Some(budget),
        });
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::ErrorOrigin;

    #[test]
    fn timeout_errors_map_to_cdp_timeout_without_re_parsing() {
        assert!(matches!(cdp_error(RpcError::Timeout { message: "Page.navigate did not answer within 3000 ms on tab 1".into(), ms: Some(3000) }), CdpError::Timeout(3000)));
        assert!(matches!(cdp_error(RpcError::Wire { message: "timed out".into(), kind: WireError::Timeout { ms: 3000 }, origin: ErrorOrigin::Extension }), CdpError::Timeout(3000)));
        assert!(matches!(cdp_error(RpcError::from_wire("Page.navigate did not answer within 3000 ms on tab 1", None)), CdpError::Timeout(3000)));
        assert!(matches!(
            cdp_error(RpcError::Timeout { message: crate::protocol::BROWSER_UNRESPONSIVE.into(), ms: None }),
            CdpError::Protocol(m) if m == crate::protocol::BROWSER_UNRESPONSIVE
        ));
    }

    #[test]
    fn interrupted_protected_ui_without_eviction_omits_retry_and_marks_interrupted() {
        let url = "https://example.com/retry-payment";
        let check_msg = crate::relay::protected_ui_message(1, url, None, NextStep::CheckFirst);
        let CdpError::ProtectedUi { message: interrupted, interrupted: true } = cdp_error(RpcError::protected_ui(check_msg, true)) else {
            panic!("expected interrupted ProtectedUi error for interrupted protected UI");
        };
        assert!(interrupted.contains(INTERRUPTED_PREFIX), "{interrupted}");
        assert!(interrupted.contains("Another extension's popup"), "{interrupted}");
        assert!(interrupted.contains(url), "{interrupted}");
        assert!(!interrupted.contains("browse is attached again"), "{interrupted}");
        let without_url = interrupted.replace(url, "").to_ascii_lowercase();
        assert!(!without_url.contains("retry") && !without_url.contains("try again"), "{interrupted}");

        let base = crate::relay::protected_ui_message(1, url, None, NextStep::Retry);
        let CdpError::ProtectedUi { message: blocked, interrupted: false } = cdp_error(RpcError::protected_ui(base.clone(), false)) else {
            panic!("expected non-interrupted ProtectedUi error for pre-dispatch protected UI");
        };
        assert_eq!(blocked, base);
        assert!(!blocked.contains(INTERRUPTED_PREFIX), "{blocked}");
    }

    #[test]
    fn unrelated_not_attached_and_timed_non_timeout_errors_stay_protocol() {
        let node = RpcError::from_wire("Node is not attached to a document", None);
        assert!(!is_autofill_detach(&node));
        assert!(matches!(cdp_error(node), CdpError::Protocol(m) if m == "Node is not attached to a document"));

        let crashed = RpcError::from_wire("Target crashed after 120 ms", None);
        assert!(matches!(cdp_error(crashed), CdpError::Protocol(m) if m == "Target crashed after 120 ms"));

        let msgs = RpcError::from_wire("failed after 3 msgs", None);
        assert!(matches!(cdp_error(msgs), CdpError::Protocol(m) if m == "failed after 3 msgs"));
    }

    #[test]
    fn interrupted_detach_and_failed_eviction_preserve_typed_uncertainty() {
        let CdpError::Interrupted { message: detached, reattached: false } = cdp_error(RpcError::Wire {
            message: "Detached while handling command.".into(),
            kind: WireError::Detached { interrupted: true, reattached: false },
            origin: ErrorOrigin::Extension,
        }) else {
            panic!("expected Interrupted error for bare detach");
        };
        assert!(detached.contains("may already have run"), "{detached}");
        assert!(!detached.to_ascii_lowercase().contains("retry"), "{detached}");
        assert!(matches!(
            cdp_error(RpcError::Wire {
                message: "Target closed".into(),
                kind: WireError::Detached { interrupted: false, reattached: false },
                origin: ErrorOrigin::Extension,
            }),
            CdpError::Detached(_)
        ));

        let url = "https://example.com/retry-payment";
        let base = crate::relay::protected_ui_message(1, url, None, NextStep::Retry);
        for err in [CdpError::TargetClosed, CdpError::Timeout(1000), CdpError::Protocol(base.clone())] {
            let CdpError::Interrupted { message: preserved, reattached: false } = preserve_interrupted(err) else {
                panic!("expected Interrupted error after failed eviction");
            };
            let lower = preserved.replace(url, "").to_ascii_lowercase();
            assert!(preserved.contains("may already have run"), "{preserved}");
            assert!(!lower.contains("retry") && !lower.contains("try again"), "{preserved}");
        }
        let CdpError::ProtectedUi { message: preserved_ui, interrupted: true } =
            preserve_interrupted(CdpError::ProtectedUi { message: base, interrupted: false })
        else {
            panic!("expected interrupted ProtectedUi after failed eviction");
        };
        assert!(preserved_ui.contains(url), "{preserved_ui}");
        assert!(preserved_ui.contains("may already have run") && !preserved_ui.replace(url, "").to_ascii_lowercase().contains("retry"), "{preserved_ui}");

        // Typed Protocol errors are never promoted by interruption substrings.
        let spoof = format!("Prefix: {INTERRUPTED_PREFIX}");
        assert!(matches!(
            cdp_error(RpcError::Wire { message: spoof.clone(), kind: WireError::Protocol { message: spoof }, origin: ErrorOrigin::Extension }),
            CdpError::Protocol(_)
        ));
        // Legacy untagged extension interruption still decodes once into reattached Interrupted.
        assert!(matches!(
            cdp_error(RpcError::from_wire(&format!("Runtime.callFunctionOn {INTERRUPTED_COMMAND}"), None)),
            CdpError::Interrupted { reattached: true, .. }
        ));
        // Unattachable, Overloaded, and Closed preserve their typed semantics.
        assert!(matches!(
            cdp_error(RpcError::unattachable("Cannot attach".into(), true)),
            CdpError::Interrupted { reattached: false, .. }
        ));
        assert!(matches!(
            cdp_error(RpcError::unattachable("Cannot attach".into(), false)),
            CdpError::Unattachable(_)
        ));
        assert!(matches!(
            cdp_error(RpcError::Wire { message: "Cannot attach".into(), kind: WireError::Unattachable { interrupted: false }, origin: ErrorOrigin::Extension }),
            CdpError::Unattachable(_)
        ));
        assert!(matches!(
            cdp_error(RpcError::Wire { message: "Debugger is not attached to the tab with id: 7.".into(), kind: WireError::NotAttached, origin: ErrorOrigin::Extension }),
            CdpError::Detached(_)
        ));
        assert!(matches!(
            cdp_error(RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay }),
            CdpError::Protocol(m) if m == "browse extension send queue is full"
        ));
        assert!(matches!(
            cdp_error(RpcError::Closed { message: "Extension disconnected".into(), cause: CloseCause::Disconnected, interrupted: true }),
            CdpError::Interrupted { reattached: false, .. }
        ));
        assert!(matches!(
            cdp_error(RpcError::Closed { message: "Extension disconnected".into(), cause: CloseCause::Disconnected, interrupted: false }),
            CdpError::Disconnected
        ));
        assert!(matches!(
            cdp_error(RpcError::Closed { message: "gone".into(), cause: CloseCause::TargetClosed, interrupted: false }),
            CdpError::TargetClosed
        ));
        assert!(matches!(
            cdp_error(RpcError::Closed { message: "boom".into(), cause: CloseCause::TargetCrashed, interrupted: false }),
            CdpError::TargetClosed
        ));
    }

    #[test]
    fn only_interactive_cdp_methods_request_focus_emulation() {
        for method in [
            "Input.dispatchMouseEvent",
            "Input.dispatchKeyEvent",
            "Input.dispatchTouchEvent",
            "Input.dispatchDragEvent",
            "Input.insertText",
            "Input.imeSetComposition",
            "Page.navigate",
            "Page.navigateToHistoryEntry",
            "Page.reload",
            "DOM.setFileInputFiles",
        ] {
            assert!(needs_focus_emulation(method), "{method} should request focus emulation");
        }
        for method in [
            "Runtime.evaluate",
            "Runtime.callFunctionOn",
            "Page.createIsolatedWorld",
            "Page.captureScreenshot",
            "Page.printToPDF",
            "Page.getFrameTree",
            "Page.getLayoutMetrics",
            "Accessibility.getFullAXTree",
            "DOM.getDocument",
            "DOM.getBoxModel",
            "Network.getCookies",
            "Target.setAutoAttach",
            "Emulation.setFocusEmulationEnabled",
        ] {
            assert!(!needs_focus_emulation(method), "{method} should not request focus emulation");
        }
    }

    #[test]
    fn only_interactive_tools_request_eager_focus_emulation() {
        for name in ["navigate", "click", "fill", "type", "press", "select", "hover", "drag", "scroll", "upload"] {
            assert!(is_interactive_tool(name), "{name} should be interactive");
        }
        for name in [
            "snapshot",
            "eval",
            "screenshot",
            "screenshot_diff",
            "pdf",
            "console",
            "network",
            "recording",
            "wait_for",
            "tabs",
            "status",
            "settings",
            "emulate",
            "webmcp",
            "dialog",
            "handoff",
            "demonstrate",
            "execute",
            "page",
        ] {
            assert!(!is_interactive_tool(name), "{name} should not be interactive");
        }
    }
}
