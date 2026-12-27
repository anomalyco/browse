//! Low-level Chrome DevTools Protocol transport trait.
//!
//! Implemented by any CDP transport: the Chrome extension's `chrome.debugger` tunnel (`browse-relay::TabCdp`),
//! a direct DevTools WebSocket (standalone/headless Chromium), or scripted test doubles.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_core::{CloseReason, DriverError, EvictionBudget, NetQuiet, NetQuietDisarm};
use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Debug, thiserror::Error)]
pub enum CdpError {
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Detached(String),
    #[error("{message}")]
    ProtectedUi { message: String, interrupted: bool },
    #[error("{0}")]
    Unattachable(String),
    #[error("{message}")]
    Interrupted { message: String, reattached: bool },
    #[error("the tab is gone")]
    TargetClosed,
    #[error("the browser isn't connected")]
    Disconnected,
    #[error("timed out after {0} ms")]
    Timeout(u64),
}

impl CdpError {
    /// Classifies an untagged error message from a direct CDP WebSocket transport at its boundary,
    /// anchoring known Chrome detach messages rather than matching arbitrary substrings.
    pub fn from_raw(message: String) -> Self {
        let trimmed = message.trim();
        if trimmed.starts_with("Detached while handling command") {
            return Self::Interrupted { message, reattached: false };
        }
        if trimmed.starts_with("Target closed")
            || trimmed.starts_with("No target with given id")
            || trimmed.starts_with("Debugger is not attached")
        {
            return Self::Detached(message);
        }
        Self::Protocol(message)
    }
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    /// The child target session the event came from (an out-of-process iframe, a worker); None for the tab itself.
    pub session_id: Option<String>,
}

/// An event the relay puts on a tab's stream when it attaches the debugger to the same page again: the new
/// attachment has no domains enabled, so subscriptions that relied on them end with `CloseReason::Reattached`.
pub const DEBUGGER_REATTACHED: &str = "Browse.debuggerReattached";

/// One tab's raw Chrome DevTools Protocol pipe.
#[async_trait]
pub trait Cdp: Send + Sync {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError>;
    fn events(&self) -> broadcast::Receiver<CdpEvent>;
    /// The tab's network-quiet signal (`TabDriver::network_quiet`), when the transport has one outside CDP (the
    /// extension's observe-only request tracker); `Ok(None)` when it can't tell.
    async fn network_quiet(&self, _quiet: Duration, _max: Duration, _disarm: NetQuietDisarm) -> Result<Option<NetQuiet>, CdpError> {
        Ok(None)
    }
    /// Returns a view of this CDP pipe authorized to evict foreign extension UI under `budget`, or `None` when
    /// unsupported or `budget` belongs to a different tab.
    fn with_eviction(&self, _budget: EvictionBudget) -> Option<Arc<dyn Cdp>> {
        None
    }
}

/// Translates Chrome/CDP error text into typed `DriverError` variants once, at the protocol boundary.
pub(crate) fn map_cdp_error(error: CdpError) -> DriverError {
    match error {
        CdpError::TargetClosed => DriverError::Closed(CloseReason::Closed),
        CdpError::Disconnected => DriverError::Closed(CloseReason::BrowserDisconnected),
        CdpError::Detached(message) => DriverError::Closed(CloseReason::Detached(message)),
        CdpError::Timeout(ms) => DriverError::Timeout(std::time::Duration::from_millis(ms)),
        CdpError::ProtectedUi { message, interrupted } => DriverError::ProtectedUi { message, interrupted },
        CdpError::Unattachable(message) => DriverError::Unattachable(message),
        CdpError::Interrupted { message, reattached } => DriverError::Interrupted { message, reattached },
        CdpError::Protocol(message) => classify_protocol_error(message),
    }
}

pub(crate) fn classify_protocol_error(message: String) -> DriverError {
    let text = unwrap_cdp_message(&message);
    if is_stale_cdp_message(&text) {
        return DriverError::Stale;
    }
    if text.starts_with("Execution was terminated") {
        return DriverError::Terminated;
    }
    if message.trim_start().starts_with("browse blocked") {
        return DriverError::Refused(message);
    }
    DriverError::Protocol(message)
}

const MISSING_FRAME_PREFIXES: &[&str] = &[
    "No frame with given id",
    "No frame for given id",
    "Frame with the given id was not found",
];

fn unwrap_cdp_message(message: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = message.trim();
    // Chrome's `chrome.debugger.sendCommand` may wrap CDP errors as `{"code":...,"message":"..."}`.
    if trimmed.starts_with('{')
        && let Some(inner) = serde_json::from_str::<Value>(trimmed)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(|s| s.trim().to_string()))
    {
        return std::borrow::Cow::Owned(inner);
    }
    std::borrow::Cow::Borrowed(trimmed)
}

/// Whether a CDP protocol error is the generic JSON-RPC `Internal error` (`-32603`).
pub(crate) fn is_internal_cdp_error(message: &str) -> bool {
    unwrap_cdp_message(message) == "Internal error"
}

/// Whether a CDP protocol error says the target frame ID no longer exists.
pub(crate) fn is_missing_frame_cdp_message(message: &str) -> bool {
    let text = unwrap_cdp_message(message);
    MISSING_FRAME_PREFIXES.iter().any(|prefix| text.starts_with(prefix))
}

fn is_stale_cdp_message(text: &str) -> bool {
    MISSING_FRAME_PREFIXES.iter().any(|prefix| text.starts_with(prefix))
        || [
            "Cannot find context with specified id",
            "Execution context was destroyed",
            "Cannot find default execution context",
            "Inspected target navigated or closed",
            "Could not find object with given id",
            "Cannot find object with id",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_frame_messages_are_classified_as_stale() {
        for message in [
            "No frame for given id found",
            r#"{"code":-32000,"message":"No frame for given id found"}"#,
            "No frame with given id found",
            "Frame with the given id was not found.",
        ] {
            assert!(is_missing_frame_cdp_message(message), "{message}");
            assert!(matches!(classify_protocol_error(message.into()), DriverError::Stale), "{message}");
        }
        assert!(!is_missing_frame_cdp_message("No dialog is showing"));
        assert!(matches!(classify_protocol_error("No dialog is showing".into()), DriverError::Protocol(_)));
    }
}
