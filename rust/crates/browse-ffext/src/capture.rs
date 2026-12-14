//! `CaptureDriver` for `FfExtTabDriver`.
//!
//! - Console capture: honest `Unsupported` (isolated content scripts cannot observe page `console.*` without
//!   injecting a page-visible MAIN-world monkeypatch).
//! - Network capture: observe-only `browser.webRequest` metadata (URL, method, status, headers, request postData).
//! - Response bodies: honest `Unsupported` (Firefox WebExtensions without `debugger` or blocking `filterResponseData`
//!   cannot read raw response bodies).

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use browse_core::{
    BodyKind, CaptureDriver, CloseReason, ConsoleEvent, DriverError, DriverResult, FrameId, NetworkEvent,
    NetworkOptions, NetworkRequest, RequestId, ResponseHead, Subscription,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::tab::FfExtTabDriver;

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

#[async_trait]
impl CaptureDriver for FfExtTabDriver {
    async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
        Err(DriverError::Unsupported("console capture"))
    }

    async fn network(&self, _opts: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
        // Subscribe before enabling capture so no initial events are missed between the RPC reply and pump start.
        let mut raw = self.shared.transport.events();
        let prev = self.shared.net_capture_refs.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            let _ = self
                .shared
                .transport
                .send("tabs.captureNetwork", json!({ "tabId": self.shared.tab_id, "enabled": true }))
                .await;
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let tab_id = self.shared.tab_id;

        let pump = tokio::spawn(async move {
            let mut req_headers: HashMap<String, Vec<(String, String)>> = HashMap::new();
            loop {
                match raw.recv().await {
                    Ok(ev) => {
                        if ev.event == "transport.closed" {
                            let _ = tx.send(NetworkEvent::Closed(CloseReason::BrowserDisconnected));
                            break;
                        }
                        if ev.event == "tab.removed"
                            && ev.params.get("tabId").and_then(Value::as_i64) == Some(tab_id)
                        {
                            let _ = tx.send(NetworkEvent::Closed(CloseReason::Closed));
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
                                let post_data = ev.params.get("postData").and_then(Value::as_str).map(str::to_string);
                                let req = NetworkRequest {
                                    id: RequestId::from(id),
                                    redirect_of: None,
                                    frame,
                                    url: ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
                                    method: ev.params.get("method").and_then(Value::as_str).unwrap_or("GET").to_string(),
                                    headers: Vec::new(),
                                    resource_type: ev
                                        .params
                                        .get("resourceType")
                                        .and_then(Value::as_str)
                                        .unwrap_or("other")
                                        .to_string(),
                                    has_body: post_data.is_some(),
                                    post_data,
                                };
                                let _ = tx.send(NetworkEvent::Request(req));
                            }
                            "net.sendHeaders" => {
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
                                let _ = tx.send(NetworkEvent::Response {
                                    id: RequestId::from(id),
                                    head,
                                    committed: true,
                                });
                            }
                            "net.finished" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                let response_headers = Some(parse_headers(ev.params.get("headers")));
                                let request_headers = req_headers.remove(&id);
                                let _ = tx.send(NetworkEvent::Finished {
                                    id: RequestId::from(id),
                                    body_size: 0,
                                    request_headers,
                                    response_headers,
                                });
                            }
                            "net.failed" => {
                                let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("").to_string();
                                let request_headers = req_headers.remove(&id);
                                let error = ev.params.get("error").and_then(Value::as_str).unwrap_or("failed").to_string();
                                let _ = tx.send(NetworkEvent::Failed {
                                    id: RequestId::from(id),
                                    error,
                                    request_headers,
                                });
                            }
                            _ => {}
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        let _ = tx.send(NetworkEvent::Lagged(n));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let shared = self.shared.clone();
        let cleanup = Box::new(move || {
            Box::pin(async move {
                if shared.net_capture_refs.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = shared
                        .transport
                        .send("tabs.captureNetwork", json!({ "tabId": shared.tab_id, "enabled": false }))
                        .await;
                }
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        });

        Ok(Subscription::new(rx, Some(pump.abort_handle()), Some(cleanup)))
    }

    async fn body(&self, _request: &RequestId, _kind: BodyKind) -> DriverResult<Option<Vec<u8>>> {
        Err(DriverError::Unsupported("network response bodies"))
    }
}