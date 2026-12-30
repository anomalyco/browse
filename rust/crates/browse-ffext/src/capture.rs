//! `CaptureDriver` for `FfExtTabDriver`.
//!
//! - Console capture: honest `Unsupported` (isolated content scripts cannot observe page `console.*` without
//!   injecting a page-visible MAIN-world monkeypatch).
//! - Network capture: dynamic per-tab observe-only `browser.webRequest` with explicit lease identities,
//!   bounded queue, strict `bodies: false` metadata-only enforcement, and byte-capped request bodies when `bodies: true`.
//! - Response bodies: honest `Unsupported`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_core::{
    BodyKind, CaptureDriver, CloseReason, ConsoleEvent, DriverError, DriverResult, FrameId, NetworkEvent,
    NetworkOptions, NetworkRequest, RequestId, ResponseHead, Subscription,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::tab::{CaptureLeaseEntry, CaptureLeaseStatus, FfExtTabDriver, SharedTab};

const CAPTURE_QUEUE_CAPACITY: usize = 1024;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
const DISABLE_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const DISABLE_MAX_ATTEMPTS: usize = 3;

/// Maps Firefox `webRequest.ResourceType` strings to DevTools-style resource types used by `network` filters.
pub(crate) fn normalize_resource_type(raw: &str) -> &'static str {
    match raw.to_ascii_lowercase().as_str() {
        "main_frame" | "sub_frame" | "document" => "Document",
        "xmlhttprequest" | "xhr" => "XHR",
        "fetch" => "Fetch",
        "stylesheet" => "Stylesheet",
        "script" => "Script",
        "image" | "imageset" => "Image",
        "font" => "Font",
        "media" => "Media",
        "websocket" => "WebSocket",
        "beacon" | "ping" => "Ping",
        "csp_report" => "CSPViolationReport",
        "web_manifest" | "manifest" => "Manifest",
        _ => "Other",
    }
}

fn parse_headers(val: Option<&Value>) -> Vec<(String, String)> {
    let Some(arr) = val.and_then(Value::as_array) else { return Vec::new() };
    arr.iter()
        .filter_map(|pair| {
            let p = pair.as_array()?;
            Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_str()?.to_string()))
        })
        .collect()
}

fn mime_from_headers(headers: &[(String, String)]) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.split(';').next().unwrap_or(v).trim().to_string())
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Idempotently disables a capture lease on the extension with bounded retries.
/// If the extension does not acknowledge within `DISABLE_MAX_ATTEMPTS` while the transport is still open,
/// terminates the WebSocket connection so the extension's `onConnectionReset` revokes all browser-side leases.
pub(crate) async fn reconcile_disable_lease(shared: Arc<SharedTab>, lease_id: String) {
    {
        let mut cap = shared.net_capture.lock().await;
        if let Some(entry) = cap.leases.get_mut(&lease_id) {
            entry.status = CaptureLeaseStatus::Disabling;
        }
    }

    let mut acknowledged = shared.transport.is_closed();
    for attempt in 0..DISABLE_MAX_ATTEMPTS {
        if acknowledged || shared.transport.is_closed() {
            acknowledged = true;
            break;
        }
        match shared
            .transport
            .send_with_timeout(
                "tabs.captureNetwork",
                json!({ "tabId": shared.tab_id, "enabled": false, "leaseId": lease_id }),
                DISABLE_RPC_TIMEOUT,
            )
            .await
        {
            Ok(_) => {
                acknowledged = true;
                break;
            }
            Err(err) if matches!(err.code.as_str(), "closed" | "disconnected") => {
                acknowledged = true;
                break;
            }
            Err(_) if attempt + 1 < DISABLE_MAX_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
            }
            Err(_) => break,
        }
    }

    if !acknowledged && !shared.transport.is_closed() {
        // Never silently abandon a live browser-side capture lease: closing the transport triggers
        // `onConnectionReset -> net.clearAll()` on the extension, revoking every active webRequest listener.
        shared.transport.close(1011, "failed to revoke network capture lease");
    }
    shared.net_capture.lock().await.leases.remove(&lease_id);
}

/// Runs `reconcile_disable_lease` on an independent Tokio task when a runtime is active so caller
/// future cancellation cannot abort lease teardown.
async fn run_reconcile_detached(shared: Arc<SharedTab>, lease_id: String) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let _ = rt.spawn(reconcile_disable_lease(shared, lease_id)).await;
    } else {
        reconcile_disable_lease(shared, lease_id).await;
    }
}

/// Drop guard armed BEFORE sending `tabs.captureNetwork { enabled: true }` so mid-flight cancellation
/// reconciles the browser-side lease instead of leaving capture emitting events with no subscriber.
struct EnableLeaseGuard {
    shared: Arc<SharedTab>,
    lease_id: String,
    armed: bool,
}

impl Drop for EnableLeaseGuard {
    fn drop(&mut self) {
        if self.armed {
            let shared = self.shared.clone();
            let lease_id = self.lease_id.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(reconcile_disable_lease(shared, lease_id));
            } else {
                shared.transport.fire_and_forget_or_close(
                    "tabs.captureNetwork",
                    json!({ "tabId": shared.tab_id, "enabled": false, "leaseId": lease_id }),
                );
            }
        }
    }
}

fn push_bounded(tx: &mpsc::Sender<NetworkEvent>, pending_lag: &mut u64, event: NetworkEvent) {
    if *pending_lag > 0 {
        match tx.try_send(NetworkEvent::Lagged(*pending_lag)) {
            Ok(()) => *pending_lag = 0,
            Err(mpsc::error::TrySendError::Full(_)) => {
                *pending_lag = pending_lag.saturating_add(1);
                return;
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
    if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(event) {
        *pending_lag = pending_lag.saturating_add(1);
    }
}

#[async_trait]
impl CaptureDriver for FfExtTabDriver {
    fn default_network_bodies(&self) -> bool {
        false
    }

    async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
        Err(DriverError::Unsupported("console capture"))
    }

    async fn network(&self, opts: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
        self.shared.ensure_open()?;
        // Firefox WebExtension is strictly metadata-only unless the caller explicitly passes `bodies: true`.
        let allow_bodies = opts.bodies.unwrap_or(false);
        // Subscribe BEFORE enabling capture so no initial events are missed between the RPC reply and pump start.
        let mut raw = self.shared.transport.capture_events();
        let lease_id = self.shared.transport.next_lease_id("netcap");

        {
            let mut cap = self.shared.net_capture.lock().await;
            if cap.leases.values().any(|l| l.status != CaptureLeaseStatus::Disabling && l.bodies != allow_bodies) {
                return Err(DriverError::Refused(
                    "conflicting network capture bodies mode already active on tab".into(),
                ));
            }
            cap.leases.insert(
                lease_id.clone(),
                CaptureLeaseEntry { bodies: allow_bodies, status: CaptureLeaseStatus::Enabling },
            );
        }

        // Armed BEFORE the RPC await so cancellation mid-flight triggers idempotent browser-side disable.
        let mut enable_guard = EnableLeaseGuard {
            shared: self.shared.clone(),
            lease_id: lease_id.clone(),
            armed: true,
        };

        if let Err(err) = self
            .shared
            .transport
            .send(
                "tabs.captureNetwork",
                json!({
                    "tabId": self.shared.tab_id,
                    "enabled": true,
                    "leaseId": lease_id,
                    "bodies": allow_bodies,
                    "maxBodyBytes": MAX_REQUEST_BODY_BYTES,
                }),
            )
            .await
        {
            // Definite remote rejections never installed a lease; any uncertain failure (timeout/transport)
            // reconciles in a detached task before disarming the guard so cancellation cannot abandon it.
            if matches!(err.code.as_str(), "unsupported" | "refused" | "protocol" | "closed" | "disconnected" | "overloaded") {
                enable_guard.armed = false;
                self.shared.net_capture.lock().await.leases.remove(&lease_id);
            } else {
                let shared = self.shared.clone();
                let handle = tokio::runtime::Handle::try_current()
                    .ok()
                    .map(|rt| rt.spawn(reconcile_disable_lease(shared.clone(), lease_id.clone())));
                enable_guard.armed = false;
                match handle {
                    Some(h) => {
                        let _ = h.await;
                    }
                    None => reconcile_disable_lease(shared, lease_id).await,
                }
            }
            return Err(err.into_driver_error());
        }

        {
            let mut cap = self.shared.net_capture.lock().await;
            if let Some(entry) = cap.leases.get_mut(&lease_id) {
                entry.status = CaptureLeaseStatus::Active;
            }
        }
        enable_guard.armed = false;

        let (tx, rx) = mpsc::channel(CAPTURE_QUEUE_CAPACITY);
        let tab_id = self.shared.tab_id;

        let pump = tokio::spawn(async move {
            let mut req_headers: HashMap<String, Vec<(String, String)>> = HashMap::new();
            let mut pending_lag: u64 = 0;
            loop {
                match raw.recv().await {
                    Ok(ev) => {
                        if ev.event == "transport.closed" {
                            let _ = tx.try_send(NetworkEvent::Closed(CloseReason::BrowserDisconnected));
                            break;
                        }
                        if ev.event == "tab.removed"
                            && ev.params.get("tabId").and_then(Value::as_i64) == Some(tab_id)
                        {
                            let _ = tx.try_send(NetworkEvent::Closed(CloseReason::Closed));
                            break;
                        }
                        if ev.params.get("tabId").and_then(Value::as_i64) != Some(tab_id) {
                            continue;
                        }
                        match ev.event.as_str() {
                            "net.request" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                if id.is_empty() {
                                    continue;
                                }
                                let frame = ev
                                    .params
                                    .get("frameId")
                                    .and_then(Value::as_i64)
                                    .map(|fid| FrameId::from(format!("{tab_id}:{fid}")));
                                let post_data = if allow_bodies {
                                    ev.params
                                        .get("postData")
                                        .and_then(Value::as_str)
                                        .map(|s| truncate_utf8_bytes(s, MAX_REQUEST_BODY_BYTES))
                                } else {
                                    None
                                };
                                let redirect_of = ev
                                    .params
                                    .get("redirectOf")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string);
                                let raw_type = ev.params.get("resourceType").and_then(Value::as_str).unwrap_or("other");
                                let req = NetworkRequest {
                                    id: RequestId::from(id),
                                    redirect_of,
                                    frame,
                                    url: ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
                                    method: ev.params.get("method").and_then(Value::as_str).unwrap_or("GET").to_string(),
                                    headers: Vec::new(),
                                    resource_type: normalize_resource_type(raw_type).to_string(),
                                    has_body: post_data.is_some(),
                                    post_data,
                                };
                                push_bounded(&tx, &mut pending_lag, NetworkEvent::Request(req));
                            }
                            "net.sendHeaders" if allow_bodies => {
                                if let Some(id) = ev.params.get("requestId").and_then(Value::as_str) {
                                    req_headers.insert(id.to_string(), parse_headers(ev.params.get("headers")));
                                }
                            }
                            "net.response" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                let headers = parse_headers(ev.params.get("headers"));
                                let mime_type = mime_from_headers(&headers);
                                let head = ResponseHead {
                                    status: ev.params.get("status").and_then(Value::as_i64).unwrap_or(0),
                                    status_text: ev.params.get("statusText").and_then(Value::as_str).unwrap_or("").to_string(),
                                    headers,
                                    mime_type,
                                };
                                push_bounded(
                                    &tx,
                                    &mut pending_lag,
                                    NetworkEvent::Response { id: RequestId::from(id), head, committed: true },
                                );
                            }
                            "net.finished" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                let response_headers = Some(parse_headers(ev.params.get("headers")));
                                let request_headers = if allow_bodies { req_headers.remove(&id) } else { None };
                                push_bounded(
                                    &tx,
                                    &mut pending_lag,
                                    NetworkEvent::Finished {
                                        id: RequestId::from(id),
                                        body_size: 0,
                                        request_headers,
                                        response_headers,
                                    },
                                );
                            }
                            "net.failed" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                let request_headers = if allow_bodies { req_headers.remove(&id) } else { None };
                                let error = ev.params.get("error").and_then(Value::as_str).unwrap_or("failed").to_string();
                                push_bounded(
                                    &tx,
                                    &mut pending_lag,
                                    NetworkEvent::Failed { id: RequestId::from(id), error, request_headers },
                                );
                            }
                            _ => {}
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        pending_lag = pending_lag.saturating_add(n);
                        if let Ok(()) = tx.try_send(NetworkEvent::Lagged(pending_lag)) {
                            pending_lag = 0;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let shared = self.shared.clone();
        let cleanup_lease = lease_id;
        let cleanup = Box::new(move || {
            Box::pin(run_reconcile_detached(shared, cleanup_lease))
                as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        });

        Ok(Subscription::bounded(rx, Some(pump.abort_handle()), Some(cleanup)))
    }

    async fn body(&self, _request: &RequestId, _kind: BodyKind) -> DriverResult<Option<Vec<u8>>> {
        Err(DriverError::Unsupported("network response bodies"))
    }
}