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
        RpcError::Remote(message) | RpcError::ProtectedUi(message) | RpcError::Unattachable(message) => CdpError::Protocol(message),
        RpcError::Closed(message) if message.contains("Target closed") || message.contains("crashed") => CdpError::TargetClosed,
        RpcError::Closed(_) => CdpError::Disconnected,
    }
}

impl TabCdp {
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
        let protected = self.relay.st().tabs.get(&self.tab).and_then(Tab::extension).is_some_and(|e| e.protected_ui);
        let timeout = protected.then_some(PROTECTED_UI_TIMEOUT);
        let result = self.relay.debugger(self.tab, session_id, method, params, timeout).await.map_err(cdp_error)?;
        if auto_attach {
            self.replay_children();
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
