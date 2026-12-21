//! One tab's CDP connection: commands go through the extension's chrome.debugger (child sessions by their
//! sessionId), after the relay's guardrails and the tab's allowlist; events come from the tab's broadcast.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::{NetQuiet, NetQuietDisarm, TabId};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::link::RpcError;
use crate::relay::{Relay, Tab};

/// How long a command waits on a tab another extension's popup blocks: well under a tool's own deadline (snapshot's
/// 10 s), so the caller hears about the popup instead of a timeout.
const PROTECTED_UI_TIMEOUT: Duration = Duration::from_secs(3);
/// Matches `INTERRUPTED_COMMAND` in the extension's `wire.ts` and `browse-page`'s `snapshot.rs`.
const INTERRUPTED_COMMAND: &str = "was cut off when another extension's UI took the debugger; browse is attached again but didn't send it twice, since it may already have run. Check the page before retrying.";

pub struct TabCdp {
    pub relay: Arc<Relay>,
    pub tab: TabId,
    pub events: broadcast::WeakSender<CdpEvent>,
}

fn cdp_error(error: RpcError) -> CdpError {
    match error {
        RpcError::NotConnected(_) => CdpError::Disconnected,
        RpcError::Timeout(message) => {
            let ms = message.split("after ").nth(1).and_then(|rest| rest.split("ms").next()).and_then(|n| n.trim().parse().ok());
            match ms {
                Some(ms) => CdpError::Timeout(ms),
                None => CdpError::Protocol(message),
            }
        }
        RpcError::Remote(message) if crate::relay::missing_tab(&message) || message.contains("Debugger is not attached") => CdpError::TargetClosed,
        RpcError::Remote(message) | RpcError::ProtectedUi { message, .. } | RpcError::Unattachable(message) => CdpError::Protocol(message),
        RpcError::Closed(message) if message.contains("Target closed") || message.contains("crashed") => CdpError::TargetClosed,
        RpcError::Closed(_) => CdpError::Disconnected,
    }
}

fn evict_error(error: anyhow::Error) -> CdpError {
    match error.downcast::<RpcError>() {
        Ok(rpc) => cdp_error(rpc),
        Err(other) => CdpError::Protocol(other.to_string()),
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
    match error {
        RpcError::Remote(message) => {
            message.contains("Detached while handling command") || message.contains("Debugger is not attached")
        }
        _ => false,
    }
}

/// Begins with the same words as `protected_ui_message`, so callers treat it as another extension's popup.
fn reopening_message(tab: TabId, url: &str) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    format!(
        "Another extension's popup (a password manager or autofill menu, maybe) reopened in tab {tab}{page} each time browse dismissed it, so browse stopped dismissing it. It likely opens whenever the field gets focus. Use the handoff tool so the user can fill the field or close the popup, then retry. The tab is still yours."
    )
}

impl TabCdp {
    /// Evicts foreign extension UI and reattaches, unless this scope already did so too many times without any input
    /// reaching the page: a popup that reopens whenever the page regains focus is reported instead of looped on.
    async fn evict(&self, epoch: u64) -> Result<(), CdpError> {
        if !browse_core::take_protected_ui_eviction(self.tab) {
            let url = self.relay.st().tabs.get(&self.tab).map(|t| t.url.clone()).unwrap_or_default();
            crate::rlog!("tab.protected_ui_reopens", tabId = self.tab);
            return Err(CdpError::Protocol(reopening_message(self.tab, &url)));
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
            self.evict(epoch).await?;
            if session_id.is_some() {
                return Err(CdpError::Protocol(format!("{method} {INTERRUPTED_COMMAND}")));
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
                if (matches!(error, RpcError::ProtectedUi { .. }) || is_autofill_detach(&error))
                    && self.relay.evict_authorized(self.tab) =>
            {
                let refused_before_exec = matches!(error, RpcError::ProtectedUi { interrupted: false, .. });
                self.evict(send_epoch).await?;
                if session_id.is_none() && (refused_before_exec || is_replayable_cdp(method)) {
                    self.relay.debugger(self.tab, None, method, params, None).await.map_err(cdp_error)?
                } else {
                    return Err(CdpError::Protocol(format!("{method} {INTERRUPTED_COMMAND}")));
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