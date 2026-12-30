//! One in-app tab's CDP connection, bound to the pane that owns it. Access was decided when the tab's driver was
//! handed out; from then on only that pane's revocation and the relay's guardrails apply.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::TargetId;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::transport::{RPC_TIMEOUT, Transport};
use super::wire::{ErrorCode, Rpc, RpcError};
use crate::guardrails::{GuardPolicy, guard_with, scope_result};
use crate::relay::{Owner, PaneId, Relay, TabOwner};

/// This sits beneath the guarded driver, which enforces read-only and still lets the relay's own loads through.
const POLICY: GuardPolicy = GuardPolicy { read_only: false, allow_file_urls: true };

pub(super) struct InAppTabCdp {
    pub transport: Arc<Transport>,
    pub relay: Weak<Relay>,
    pub pane: PaneId,
    pub target: TargetId,
    pub revoked: Arc<AtomicBool>,
    pub events: broadcast::WeakSender<CdpEvent>,
}

impl InAppTabCdp {
    fn check(&self) -> Result<(), CdpError> {
        if self.revoked.load(Ordering::SeqCst) { Err(CdpError::TargetClosed) } else { Ok(()) }
    }

    /// The pages cookies and storage may be used for, looked up only among this pane's tabs.
    fn page_urls(&self) -> Vec<String> {
        let Some(relay) = self.relay.upgrade() else { return Vec::new() };
        let st = relay.st();
        let tabs = st.table_for(TabOwner::Pane(self.pane));
        let Some(me) = tabs.values().find(|tab| tab.target_id() == self.target.as_str()) else { return Vec::new() };
        let group = &me.options.group;
        tabs.values()
            .filter(|t| t.id() == me.id() || t.opener == Some(me.id()) || me.opener == Some(t.id()) || (group.is_some() && t.owner == Owner::Relay && t.options.group == *group))
            .map(|t| t.url.clone())
            .collect()
    }
}

#[async_trait]
impl Cdp for InAppTabCdp {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError> {
        self.check()?;
        if let Some(refusal) = guard_with(method, &params, POLICY, &|| self.page_urls()) {
            return Err(CdpError::Protocol(refusal));
        }
        let rpc = Rpc::Cdp { target: &self.target, method, params, child: session_id };
        let mut result = self.transport.call(self.pane, &self.target, rpc, RPC_TIMEOUT).await.map_err(cdp_error)?;
        self.check()?;
        if method == "Page.getFrameTree" {
            strip_empty_parents(&mut result);
        }
        Ok(scope_result(method, result, &|| self.page_urls()))
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.upgrade().map_or_else(|| broadcast::channel(1).1, |events| events.subscribe())
    }
}

fn cdp_error(error: RpcError) -> CdpError {
    if let Some(message) = error.cut_off() {
        return CdpError::Interrupted { message, reattached: false };
    }
    match error.code {
        ErrorCode::MissingTab | ErrorCode::Crashed => CdpError::TargetClosed,
        ErrorCode::Unattachable => CdpError::Unattachable(error.message),
        ErrorCode::Detached => CdpError::Detached(error.message),
        ErrorCode::Timeout => CdpError::Timeout(error.waited(RPC_TIMEOUT).as_millis() as u64),
        ErrorCode::Disconnected => CdpError::Disconnected,
        // CdpError has no closer kind for these; the host's words stay as they are.
        ErrorCode::Overloaded | ErrorCode::Unsupported | ErrorCode::Refused | ErrorCode::Protocol => CdpError::Protocol(error.message),
    }
}

/// Embedded Chromium can report a top-level frame's missing parent as an empty id.
fn strip_empty_parents(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, value| !(matches!(key.as_str(), "parentId" | "parentFrameId") && value.as_str() == Some("")));
            map.values_mut().for_each(strip_empty_parents);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_empty_parents),
        _ => {}
    }
}

pub(super) fn normalize(mut event: CdpEvent) -> CdpEvent {
    if event.method.starts_with("Page.") || event.method == "Target.attachedToTarget" {
        strip_empty_parents(&mut event.params);
    }
    event
}

pub(super) fn detached(reason: &str) -> CdpEvent {
    CdpEvent { method: "Inspector.detached".into(), params: json!({ "reason": reason }), session_id: None }
}

pub(super) fn crashed() -> CdpEvent {
    CdpEvent { method: "Inspector.targetCrashed".into(), params: json!({}), session_id: None }
}
