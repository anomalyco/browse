//! Messages from a paired extension: answers to the relay's commands, and its events.

use std::sync::Arc;

use browse_cdp::CdpEvent;
use serde_json::{Value, json};

use crate::link::Link;
use crate::protocol::EVENT_METHODS;
use crate::relay::Relay;
use crate::rlog;

/// Whether a root-session CDP event needs `Relay::state` observation (protected frames, crash, targets, or allowlist).
fn needs_state_observation(cdp_method: &str) -> bool {
    cdp_method == "Network.responseReceived"
        || cdp_method == "Inspector.targetCrashed"
        || cdp_method.starts_with("Target.")
        || (cdp_method.starts_with("Page.") && cdp_method != "Page.screencastFrame")
}

pub fn handle_event(relay: &Arc<Relay>, link: &Arc<Link>, mut message: Value) {
    let Some(method) = message.get("method").and_then(Value::as_str).filter(|m| EVENT_METHODS.contains(m)).map(str::to_string) else { return };
    if !link.accepts_commands() {
        return;
    }
    link.note_reply();
    let mut params = message.get_mut("params").map(Value::take).unwrap_or_else(|| Value::Object(Default::default()));

    // Fast path: >95% of CDP events (Network.*, Runtime.*, Log.*, DOM.*, Page.screencastFrame) on the root session
    // bypass `Relay::state` completely and move their JSON payload without cloning.
    if method == "debugger.event"
        && params.get("sessionId").is_none_or(Value::is_null)
        && let Some(local_tab) = params.get("tabId").and_then(Value::as_i64)
        && let Some(cdp_method) = params.get("method").and_then(Value::as_str)
        && !needs_state_observation(cdp_method)
    {
        let sender = relay
            .event_routes
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(link.key.clone(), local_tab))
            .map(|(_, tx)| tx.clone());
        if let Some(sender) = sender {
            let cdp_method = cdp_method.to_string();
            let event_params = params.get_mut("params").map(Value::take).unwrap_or_else(|| json!({}));
            let _ = sender.send(CdpEvent { method: cdp_method, params: event_params, session_id: None });
            return;
        }
    }

    let tab = {
        let mut st = relay.st();
        let tab = params.get("tabId").and_then(Value::as_i64).map(|local| st.relay_tab_id(&link.key, local));
        if let Some(tab) = tab {
            params["tabId"] = tab.into();
        }
        if let Some(opener) = params.get("openerTabId").and_then(Value::as_i64) {
            params["openerTabId"] = st.relay_tab_id(&link.key, opener).into();
        }
        tab
    };
    match method.as_str() {
        "settings" => relay.apply_extension_settings(link, &params),
        "log" => {
            if let Some(text) = params.get("message").and_then(Value::as_str) {
                rlog!("extension.log", level = params.get("level").and_then(Value::as_str).unwrap_or("log"), message = text);
            }
        }
        "ready" => {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move { relay.link_ready(link).await });
        }
        "debugger.attached" => {
            if let Some(tab) = tab {
                relay.queue_inventory(link, tab, params.get("agent") == Some(&Value::Bool(true)));
            }
        }
        "toolbar.clicked" => {
            if let Some(tab) = tab {
                link.announced.lock().unwrap().insert(tab);
                let relay = relay.clone();
                tokio::spawn(async move { relay.toolbar_clicked(tab).await });
            }
        }
        "handoff.completed" => {
            if let (Some(tab), Some(id)) = (tab, params.get("handoffId").and_then(Value::as_str)) {
                relay.complete_handoff(tab, id);
            }
        }
        "pageStatus.requested" => {
            if let Some(tab) = tab {
                {
                    let mut st = relay.st();
                    let epoch = st.next_epoch();
                    if let Some(presented) = st.presented.get_mut(&tab) {
                        presented.epoch = epoch;
                        presented.status = None;
                    }
                }
                relay.refresh_presentation(tab, false);
            }
        }
        "debugger.detached" => {
            if let Some(tab) = tab {
                let relay = relay.clone();
                tokio::spawn(async move { relay.debugger_detached(tab, &params).await });
            }
        }
        "tabs.opened" => {
            if let (Some(tab), Some(opener)) = (tab, params.get("openerTabId").and_then(Value::as_i64)) {
                relay.adopt_opened_tab(tab, opener);
            }
        }
        "tabs.removed" => {
            if let Some(tab) = tab {
                relay.remove_tab(tab, crate::tabs::Release { gone: true, ..Default::default() }, "tab-closed");
            }
        }
        "debugger.event" => {
            if let Some(tab) = tab {
                relay.debugger_event(tab, &mut params);
            }
        }
        _ => {}
    }
}
