//! Console capture for `FfExtTabDriver` (Firefox WebExtension, behind the extension's Labs → Console capture toggle).
//!
//! `tabs.captureConsole { enabled: true, leaseId }` asks the extension to wrap the tab's page `console.*` methods and
//! listen for uncaught errors; it forwards plain-text `console.entry` events (kind, text, url, line) on the capture
//! channel. Ending the subscription sends `enabled: false` for the lease, which unhooks the page when no lease is left.
//! While the toggle is off the extension refuses the lease with a message saying how to turn it on. A disable the
//! extension never acknowledges closes the connection, which unhooks every page on the extension's side. Turning
//! the toggle off ends running captures with a `console.closed` event.

use std::sync::Arc;
use std::time::Duration;

use browse_core::{CloseReason, ConsoleEntry, ConsoleEvent, DriverError, DriverResult, Subscription};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::tab::SharedTab;

const QUEUE_CAPACITY: usize = 1024;
const DISABLE_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DISABLE_MAX_ATTEMPTS: usize = 3;
const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Disables the lease with bounded retries. If the extension never acknowledges while the connection is open, closes
/// it: the extension's connection reset then unhooks every page console, so a stopped capture can't keep the wrappers.
async fn disable(shared: Arc<SharedTab>, lease_id: String) {
    for attempt in 0..DISABLE_MAX_ATTEMPTS {
        if shared.transport.is_closed() {
            return;
        }
        match shared
            .transport
            .send_with_timeout(
                "tabs.captureConsole",
                json!({ "tabId": shared.tab_id, "enabled": false, "leaseId": lease_id }),
                DISABLE_RPC_TIMEOUT,
            )
            .await
        {
            Ok(_) => return,
            Err(err) if matches!(err.code.as_str(), "closed" | "disconnected") => return,
            Err(_) if attempt + 1 < DISABLE_MAX_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
            }
            Err(_) => break,
        }
    }
    if !shared.transport.is_closed() {
        shared.transport.close(1011, "failed to revoke console capture lease");
    }
}

/// Runs `disable` on its own task when a runtime is active so cancelling the caller can't abort it.
async fn disable_detached(shared: Arc<SharedTab>, lease_id: String) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let _ = rt.spawn(disable(shared, lease_id)).await;
    } else {
        disable(shared, lease_id).await;
    }
}

/// Disables the lease if `subscribe` is cancelled while its enable request is in flight.
struct EnableGuard {
    shared: Arc<SharedTab>,
    lease_id: String,
    armed: bool,
}

impl Drop for EnableGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(disable(self.shared.clone(), self.lease_id.clone()));
        } else {
            self.shared.transport.fire_and_forget(
                "tabs.captureConsole",
                json!({ "tabId": self.shared.tab_id, "enabled": false, "leaseId": self.lease_id }),
            );
        }
    }
}

fn truncate(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Parses one `console.entry` event for `tab_id`; anything malformed or for another tab is skipped.
pub(crate) fn console_entry(tab_id: i64, params: &Value) -> Option<ConsoleEntry> {
    if params.get("tabId").and_then(Value::as_i64) != Some(tab_id) {
        return None;
    }
    let kind = match params.get("kind").and_then(Value::as_str)? {
        kind @ ("log" | "info" | "warning" | "error" | "debug" | "pageerror") => kind.to_string(),
        _ => return None,
    };
    let text = truncate(params.get("text").and_then(Value::as_str).unwrap_or(""), MAX_TEXT_BYTES);
    let frame = params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
    Some(ConsoleEntry {
        kind,
        text,
        source: None,
        target: (frame != 0).then(|| "iframe".to_string()),
        url: params.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string),
        line: params.get("line").and_then(Value::as_i64).filter(|n| *n > 0),
    })
}

pub(crate) async fn subscribe(shared: &Arc<SharedTab>) -> DriverResult<Subscription<ConsoleEvent>> {
    shared.ensure_open()?;
    // Subscribe BEFORE enabling so no entry sent right after the reply is missed.
    let mut raw = shared.transport.capture_events();
    let lease_id = shared.transport.next_lease_id("concap");
    let mut guard = EnableGuard { shared: shared.clone(), lease_id: lease_id.clone(), armed: true };

    let enabled = shared
        .transport
        .send("tabs.captureConsole", json!({ "tabId": shared.tab_id, "enabled": true, "leaseId": lease_id }))
        .await;
    if let Err(err) = enabled {
        // A definite rejection installed nothing. Anything uncertain (a timeout) may have installed the lease:
        // disable it before returning, on a detached task so cancelling this call can't abandon it.
        guard.armed = false;
        if !matches!(err.code.as_str(), "refused" | "forbidden" | "protocol" | "unsupported" | "closed" | "disconnected") {
            disable_detached(shared.clone(), lease_id.clone()).await;
        }
        // An extension from before console capture doesn't know the method.
        if err.code == "unsupported" && err.message.contains("unknown method") {
            return Err(DriverError::Unsupported("console capture"));
        }
        return Err(err.into_driver_error());
    }
    guard.armed = false;

    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    let tab_id = shared.tab_id;
    let pump = tokio::spawn(async move {
        loop {
            match raw.recv().await {
                Ok(ev) if ev.event == "transport.closed" => {
                    let _ = tx.try_send(ConsoleEvent::Closed(CloseReason::BrowserDisconnected));
                    break;
                }
                Ok(ev) if ev.event == "tab.removed" && ev.params.get("tabId").and_then(Value::as_i64) == Some(tab_id) => {
                    let _ = tx.try_send(ConsoleEvent::Closed(CloseReason::Closed));
                    break;
                }
                // The extension ended the capture itself (its Labs toggle was turned off).
                Ok(ev) if ev.event == "console.closed" && ev.params.get("tabId").and_then(Value::as_i64) == Some(tab_id) => {
                    let reason = ev.params.get("reason").and_then(Value::as_str).unwrap_or("the Firefox add-on ended it");
                    let _ = tx.try_send(ConsoleEvent::Closed(CloseReason::Detached(reason.to_string())));
                    break;
                }
                Ok(ev) if ev.event == "console.entry" => {
                    if let Some(entry) = console_entry(tab_id, &ev.params)
                        && let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(ConsoleEvent::Entry(entry))
                    {
                        break;
                    }
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let cleanup_shared = shared.clone();
    let cleanup = Box::new(move || {
        Box::pin(disable_detached(cleanup_shared, lease_id))
            as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    });
    Ok(Subscription::bounded(rx, Some(pump.abort_handle()), Some(cleanup)))
}
