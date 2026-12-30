//! One pane's browser: its share of the host connection, as the relay's direct-driver layer sees it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use browse_core::{BrowserDriver, BrowserEvent, CloseReason, DriverError, DriverInfo, DriverResult, SessionId, TabDriver, TabOptions, TargetId};
use tokio::sync::broadcast;

use super::cdp::InAppTabCdp;
use super::transport::{PaneLink, RPC_TIMEOUT, Transport};
use super::wire::{ErrorCode, Features, Rpc, RpcError, UrlSource};
use crate::config::{IN_APP, IN_APP_NAME};
use crate::relay::{PaneDriver, PaneId, Relay};

/// An embedded browser may have to download or start its engine first.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(5);
const GONE: DriverError = DriverError::Closed(CloseReason::BrowserDisconnected);

fn driver_error(error: RpcError, method: &'static str, limit: Duration) -> DriverError {
    if let Some(message) = error.cut_off() {
        return DriverError::Interrupted { message, reattached: false };
    }
    match error.code {
        ErrorCode::MissingTab => DriverError::Closed(CloseReason::Closed),
        ErrorCode::Crashed => DriverError::Closed(CloseReason::Crashed),
        ErrorCode::Detached => DriverError::Closed(CloseReason::Detached(error.message)),
        ErrorCode::Disconnected => GONE,
        ErrorCode::Unattachable => DriverError::Unattachable(error.message),
        ErrorCode::Timeout => DriverError::Timeout(error.waited(limit)),
        ErrorCode::Unsupported => DriverError::Unsupported(method),
        ErrorCode::Refused => DriverError::Refused(error.message),
        ErrorCode::Overloaded | ErrorCode::Protocol => DriverError::Protocol(error.message),
    }
}

/// Records who opens tabs in `pane` when no caller is named.
pub(super) fn set_fallback(transport: &Transport, pane: PaneId, session: Option<SessionId>) {
    transport.with_panes(|panes| panes.get_mut(&pane).map(|link| link.fallback = session));
}

pub(super) struct InAppPane {
    pane: PaneId,
    info: DriverInfo,
    transport: Arc<Transport>,
    relay: Weak<Relay>,
    features: Features,
    /// Set once and never cleared; shared with this pane's tabs.
    revoked: Arc<AtomicBool>,
}

impl InAppPane {
    pub(super) fn new(pane: PaneId, transport: Arc<Transport>, relay: Weak<Relay>, features: Features) -> Self {
        let revoked = Arc::new(AtomicBool::new(false));
        let link = PaneLink { events: broadcast::channel(256).0, revoked: revoked.clone(), fallback: None };
        transport.with_panes(|panes| panes.insert(pane, link));
        let info = DriverInfo { id: IN_APP.into(), name: IN_APP_NAME.into(), protocol: "cdp-in-app".into(), transport: "in-app".into(), browser: "chromium".into() };
        Self { pane, info, transport, relay, features, revoked }
    }

    fn check(&self) -> DriverResult<()> {
        if self.revoked.load(Ordering::SeqCst) { Err(GONE) } else { Ok(()) }
    }

    /// Closing and releasing still reach the host after revocation, sent without waiting for an answer.
    async fn dispose(&self, target: &TargetId, rpc: fn(TargetId) -> Rpc<'static>) -> DriverResult<()> {
        if self.check().is_err() {
            self.transport.discard(self.pane, Some(target), rpc);
            return Ok(());
        }
        let call = rpc(target.clone());
        let method = call.method();
        let result = self.transport.call(self.pane, target, call, RPC_TIMEOUT).await;
        // In-app hosts needn't announce a close the relay asked for.
        if result.as_ref().err().is_none_or(|error| error.code == ErrorCode::MissingTab && !error.interrupted) {
            self.transport.forget(self.pane, target);
        }
        result.map(drop).map_err(|error| driver_error(error, method, RPC_TIMEOUT))
    }
}

#[async_trait]
impl BrowserDriver for InAppPane {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn events(&self) -> broadcast::Receiver<BrowserEvent> {
        self.transport.with_panes(|panes| panes.get(&self.pane).map_or_else(|| broadcast::channel(1).1, |link| link.events.subscribe()))
    }

    /// Pane tabs open blank through `open_for`. Without a caller, this opens for the scope's root.
    async fn open(&self, _url: Option<&str>, options: &TabOptions) -> DriverResult<TargetId> {
        self.check()?;
        let session = self.transport.with_panes(|panes| panes.get(&self.pane)?.fallback.clone()).ok_or(GONE)?;
        self.open_for(&session, options).await
    }

    async fn close(&self, target: &TargetId) -> DriverResult<()> {
        self.dispose(target, Rpc::Close).await
    }

    async fn release(&self, target: &TargetId) -> DriverResult<()> {
        self.dispose(target, Rpc::Release).await
    }

    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        self.check()?;
        let events = self.transport.attach(self.pane, target).map_err(|error| driver_error(error, "attach", RPC_TIMEOUT))?;
        let (transport, relay, revoked) = (self.transport.clone(), self.relay.clone(), self.revoked.clone());
        let cdp = InAppTabCdp { transport, relay, pane: self.pane, target: target.clone(), revoked, events };
        Ok(browse_cdp::CdpTabDriver::new(Arc::new(cdp)))
    }

    /// Ends this pane's share of the connection, closing any target the relay never published.
    async fn shutdown(&self) {
        self.revoke();
        self.transport.discard(self.pane, None, Rpc::Close);
        self.transport.with_panes(|panes| panes.remove(&self.pane));
    }
}

#[async_trait]
impl PaneDriver for InAppPane {
    async fn open_for(&self, session: &SessionId, options: &TabOptions) -> DriverResult<TargetId> {
        self.check()?;
        self.transport.open(self.pane, session, options, OPEN_TIMEOUT).await.map_err(|error| driver_error(error, "tabs.open", OPEN_TIMEOUT))
    }

    fn is_target_live(&self, target: &TargetId) -> bool {
        self.check().is_ok() && self.transport.owns(self.pane, target)
    }

    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }

    fn detach(&self) {
        self.transport.detach(self.pane);
        self.revoke();
    }

    async fn focus(&self, target: &TargetId) -> DriverResult<()> {
        if !self.features.focus {
            return Err(DriverError::Unsupported("tabs.focus"));
        }
        self.check()?;
        let result = self.transport.call(self.pane, target, Rpc::Focus(target), FOCUS_TIMEOUT).await;
        result.map(drop).map_err(|error| driver_error(error, "tabs.focus", FOCUS_TIMEOUT))
    }

    fn url_from_frame_tree(&self) -> bool {
        self.features.url_source == UrlSource::FrameTree
    }
}
