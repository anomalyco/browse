//! One tab's CDP connection: commands go through the extension's chrome.debugger (child sessions by their
//! sessionId), after the relay's guardrails and the tab's allowlist; events come from the tab's broadcast.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::wire_error::{NextStep, replace_retry_clauses};
use browse_core::{NetQuiet, NetQuietDisarm, TabId, WireError};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::link::{CloseCause, RpcError};
use crate::relay::{Relay, Tab};

/// How long a command waits on a tab another extension's popup blocks: well under a tool's own deadline (snapshot's
/// 10 s), so the caller hears about the popup instead of a timeout.
const PROTECTED_UI_TIMEOUT: Duration = Duration::from_secs(3);
/// Matches `INTERRUPTED_COMMAND` in `browse-page`'s `snapshot.rs` (prefix of `wire.ts`'s `INTERRUPTED_COMMAND`).
const INTERRUPTED_PREFIX: &str = "was cut off when another extension's UI took the debugger";
/// Follows a command cut off when foreign extension UI took the debugger (without advising a blind retry).
const INTERRUPTED_COMMAND: &str = "was cut off when another extension's UI took the debugger; browse is attached again but didn't send it twice, since it may already have run. Check the page before sending it again.";

pub struct TabCdp {
    pub relay: Arc<Relay>,
    pub tab: TabId,
    pub events: broadcast::WeakSender<CdpEvent>,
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
            WireError::MissingTab | WireError::NotAttached => CdpError::TargetClosed,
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

/// Begins with the same words as `protected_ui_message`, so callers treat it as another extension's popup.
fn reopening_message(tab: TabId, url: &str, next: NextStep) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    let step = next.clause();
    format!(
        "Another extension's popup (a password manager or autofill menu, maybe) reopened in tab {tab}{page} each time browse dismissed it, so browse stopped dismissing it. It likely opens whenever the field gets focus. Use the handoff tool so the user can fill the field or close the popup{step}. The tab is still yours."
    )
}

impl TabCdp {
    /// Evicts foreign extension UI and reattaches, unless this scope already did so too many times without any input
    /// reaching the page: a popup that reopens whenever the page regains focus is reported instead of looped on.
    async fn evict(&self, epoch: u64, next: NextStep) -> Result<(), CdpError> {
        if !browse_core::take_protected_ui_eviction(self.tab) {
            let url = self.relay.st().tabs.get(&self.tab).map(|t| t.url.clone()).unwrap_or_default();
            crate::rlog!("tab.protected_ui_reopens", tabId = self.tab);
            return Err(CdpError::ProtectedUi { message: reopening_message(self.tab, &url, next), interrupted: false });
        }
        self.relay.evict_and_reattach(self.tab, epoch).await.map_err(evict_error)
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
            .filter(|t| t.id == self.tab || t.opener == Some(self.tab) || me.opener == Some(t.id) || (group.is_some() && t.owner == crate::relay::Owner::Relay && t.options.group == group))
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
            if tab.crashed {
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
        let task_evict = browse_core::protected_ui_eviction_allowed(self.tab);
        let (protected, detached, evict_allowed, epoch) = {
            let st = self.relay.st();
            let handoff = st.handoffs.contains_key(&self.tab);
            match st.tabs.get(&self.tab) {
                Some(entry) => match entry.extension() {
                    Some(ext) => (
                        ext.protected_ui,
                        ext.debugger_detached,
                        task_evict && !handoff && !entry.closing && !entry.options.read_only,
                        ext.reattach_epoch,
                    ),
                    None => (false, false, false, 0),
                },
                None => return Err(CdpError::TargetClosed),
            }
        };
        if !evict_allowed {
            // Preserve foreign extension UI: try one plain non-evicting reattach if detached, failing fast if blocked.
            if detached && method != "Page.navigate" {
                self.relay.try_reattach_now(self.tab).await.map_err(cdp_error)?;
            }
        } else if detached || protected {
            // Explicit eviction authorized for this call (`press Escape` or mid-`fill`/`type` autofill): clear foreign UI up front.
            self.evict(epoch, NextStep::Retry).await?;
            if session_id.is_some() {
                return Err(CdpError::Detached(format!("{method} {INTERRUPTED_COMMAND}")));
            }
        }
        if session_id.is_none() {
            self.relay.focus_for_call(self.tab).await;
        }
        let params = if method == "Emulation.setFocusEmulationEnabled" && session_id.is_none() {
            json!({ "enabled": self.relay.st().tabs.get(&self.tab).is_some_and(|t| t.is_focused()) })
        } else {
            params
        };
        let auto_attach = method == "Target.setAutoAttach" && session_id.is_none() && params["autoAttach"] == true;
        // A tab another extension's popup blocks may never answer: fail fast so the caller hears why.
        let (protected, send_epoch) = self
            .relay
            .st()
            .tabs
            .get(&self.tab)
            .and_then(Tab::extension)
            .map(|e| (e.protected_ui, e.reattach_epoch))
            .unwrap_or((false, 0));
        let timeout = protected.then_some(PROTECTED_UI_TIMEOUT);
        let result = match self.relay.debugger(self.tab, session_id, method, params.clone(), timeout).await {
            Ok(result) => result,
            Err(error)
                if (matches!(error, RpcError::Wire { kind: WireError::ProtectedUi { .. }, .. }) || is_autofill_detach(&error))
                    && self.relay.evict_authorized(self.tab) =>
            {
                let interrupted = is_interrupted_rpc(&error);
                let refused_before_exec = matches!(error, RpcError::Wire { kind: WireError::ProtectedUi { interrupted: false, .. }, .. });
                let next = if interrupted { NextStep::CheckFirst } else { NextStep::Retry };
                if let Err(evict_err) = self.evict(send_epoch, next).await {
                    return Err(if interrupted { preserve_interrupted(evict_err) } else { evict_err });
                }
                if session_id.is_none() && (refused_before_exec || is_replayable_cdp(method)) {
                    self.relay.debugger(self.tab, None, method, params, None).await.map_err(cdp_error)?
                } else {
                    return Err(CdpError::Interrupted { message: format!("{method} {INTERRUPTED_COMMAND}"), reattached: true });
                }
            }
            Err(error) => return Err(cdp_error(error)),
        };
        if auto_attach {
            self.replay_children();
        }
        if method.starts_with("Input.") {
            browse_core::protected_ui_input_delivered(self.tab);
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
        let check_msg = crate::relay::protected_ui_message(1, url, NextStep::CheckFirst);
        let CdpError::ProtectedUi { message: interrupted, interrupted: true } = cdp_error(RpcError::protected_ui(check_msg, true)) else {
            panic!("expected interrupted ProtectedUi error for interrupted protected UI");
        };
        assert!(interrupted.contains(INTERRUPTED_PREFIX), "{interrupted}");
        assert!(interrupted.contains("Another extension's popup"), "{interrupted}");
        assert!(interrupted.contains(url), "{interrupted}");
        assert!(!interrupted.contains("browse is attached again"), "{interrupted}");
        let without_url = interrupted.replace(url, "").to_ascii_lowercase();
        assert!(!without_url.contains("retry") && !without_url.contains("try again"), "{interrupted}");

        let base = crate::relay::protected_ui_message(1, url, NextStep::Retry);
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
        let base = crate::relay::protected_ui_message(1, url, NextStep::Retry);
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
            CdpError::Protocol(_)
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
}
