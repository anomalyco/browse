//! Authenticated WebSocket JSON-RPC transport for a connected Firefox WebExtension background page.
//!
//! Authentication and origin checks live in `browse-relay`'s pairing handshake; this module pumps RPC
//! requests, responses, and separates control/lifecycle events from high-volume network capture events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::ws::{SendError, WRITE_TIMEOUT, WsActor, WsEvent, WsHandle};
use browse_core::{CloseReason, DriverError, JsError, WireError};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::WebSocketStream;

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_CHANNEL_CAP: usize = 512;
const CAPTURE_CHANNEL_CAP: usize = 1024;

#[derive(Debug, Clone)]
pub struct ExtEvent {
    pub seq: u64,
    pub event: String,
    pub params: Value,
}

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: String,
    pub message: String,
    pub name: Option<String>,
    pub stack: Option<String>,
    pub is_syntax: bool,
    pub interrupted: bool,
    pub wire: Option<Box<WireError>>,
}

impl RpcError {
    fn from_reply(value: &Value, err: &Value) -> Self {
        let message = err.as_str().or_else(|| err.get("message").and_then(Value::as_str)).unwrap_or("extension error");
        let wire_field = value.get("err").filter(|v| !v.is_null()).or_else(|| err.is_object().then_some(err));
        let code = value
            .get("err")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .or_else(|| err.get("code").and_then(Value::as_str))
            .unwrap_or("protocol");
        let decoded = WireError::decode(wire_field, message);
        let interrupted = matches!(
            decoded,
            WireError::Detached { interrupted: true, .. }
                | WireError::ProtectedUi { interrupted: true, .. }
                | WireError::Unattachable { interrupted: true }
        );
        Self {
            code: code.to_string(),
            message: message.to_string(),
            name: err.get("name").and_then(Value::as_str).map(str::to_string),
            stack: err.get("stack").and_then(Value::as_str).map(str::to_string),
            is_syntax: err.get("isSyntax").and_then(Value::as_bool).unwrap_or(false),
            interrupted,
            wire: Some(Box::new(decoded)),
        }
    }

    pub fn wire_error(&self) -> WireError {
        if let Some(wire) = &self.wire {
            return (**wire).clone();
        }
        let payload = json!({ "code": self.code, "message": self.message });
        WireError::decode(Some(&payload), &self.message)
    }

    pub fn into_driver_error(self) -> DriverError {
        match self.code.as_str() {
            "stale" => DriverError::Stale,
            "closed" => DriverError::Closed(CloseReason::Closed),
            "refused" | "forbidden" => DriverError::Refused(self.message),
            _ => match self.wire_error() {
                WireError::Disconnected if self.interrupted => DriverError::Interrupted {
                    message: format!("{} while the command was in flight; it may already have run", self.message),
                    reattached: false,
                },
                WireError::Disconnected => DriverError::Closed(CloseReason::BrowserDisconnected),
                WireError::Overloaded => DriverError::Protocol(self.message),
                WireError::Detached { interrupted: true, reattached } => DriverError::Interrupted {
                    message: self.message,
                    reattached,
                },
                WireError::Timeout { ms } => DriverError::Timeout(if ms > 0 { Duration::from_millis(ms) } else { RPC_TIMEOUT }),
                WireError::MissingTab => DriverError::Closed(CloseReason::Closed),
                WireError::Unsupported { .. } => {
                    let msg = self.message.to_lowercase();
                    if msg.contains("background tab screenshot") {
                        DriverError::Unsupported("background tab screenshot")
                    } else if msg.contains("network capture") {
                        DriverError::Unsupported("network capture")
                    } else if msg.contains("main world") {
                        DriverError::Unsupported("MAIN world execution")
                    } else if msg.contains("isolated eval") {
                        DriverError::Unsupported(crate::eval::ISOLATED_EVAL_UNSUPPORTED)
                    } else if msg.contains("dialog") {
                        DriverError::Unsupported("dialog handling")
                    } else if msg.contains("tab focus traversal") {
                        DriverError::Unsupported("Tab focus traversal without native browser input")
                    } else if msg.contains("not editable") {
                        DriverError::Unsupported("text input into an element that is not editable")
                    } else if msg.contains("contenteditable") {
                        DriverError::Unsupported("text editing in this contentEditable element")
                    } else if msg.contains("helper") {
                        DriverError::Unsupported(crate::HELPER_BUNDLE_UNSUPPORTED)
                    } else {
                        DriverError::Unsupported("operation")
                    }
                }
                _ => {
                    let lower = self.message.to_lowercase();
                    if lower.contains("invalid tab id") || lower.contains("no tab with id") {
                        DriverError::Closed(CloseReason::Closed)
                    } else if lower.contains("invalid window id") || lower.contains("no window with id") {
                        DriverError::Stale
                    } else {
                        DriverError::Protocol(self.message)
                    }
                }
            },
        }
    }

    pub fn into_js_error(self) -> Box<JsError> {
        Box::new(JsError {
            name: self.name,
            message: self.message,
            stack: self.stack,
            thrown: None,
            url: None,
            line: None,
            column: None,
            is_compile_syntax_error: self.is_syntax,
        })
    }
}

#[derive(Debug, Clone)]
pub struct HelloInfo {
    pub browser: String,
    pub version: String,
}

struct PendingState {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
}

struct PendingGuard<'a> {
    transport: &'a FfExtTransport,
    id: u64,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.transport.pending.lock().unwrap_or_else(|p| p.into_inner()).map.remove(&self.id);
        }
    }
}

fn is_capture_event(event: &str) -> bool {
    matches!(event, "net.request" | "net.sendHeaders" | "net.response" | "net.finished" | "net.failed")
}

pub(crate) type ControlObserver = Arc<dyn Fn(&ExtEvent) + Send + Sync>;

pub struct FfExtTransport {
    ws: WsHandle,
    pending: Mutex<PendingState>,
    control_observers: Mutex<HashMap<u64, ControlObserver>>,
    control_events: broadcast::Sender<ExtEvent>,
    capture_events: broadcast::Sender<ExtEvent>,
    next_id: AtomicU64,
    next_lease: AtomicU64,
    next_observer: AtomicU64,
    control_seq: AtomicU64,
    capture_seq: AtomicU64,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
}

impl FfExtTransport {
    fn new_inner(ws: WsHandle) -> Arc<Self> {
        let (control_tx, _) = broadcast::channel(CONTROL_CHANNEL_CAP);
        let (capture_tx, _) = broadcast::channel(CAPTURE_CHANNEL_CAP);
        Arc::new(Self {
            ws,
            pending: Mutex::new(PendingState { closed: false, map: HashMap::new() }),
            control_observers: Mutex::new(HashMap::new()),
            control_events: control_tx,
            capture_events: capture_tx,
            next_id: AtomicU64::new(1),
            next_lease: AtomicU64::new(1),
            next_observer: AtomicU64::new(1),
            control_seq: AtomicU64::new(0),
            capture_seq: AtomicU64::new(0),
            reader: Mutex::new(None),
        })
    }

    /// Starts the RPC pump over an already-upgraded, already-authenticated unsplit WebSocket.
    pub fn from_ws<S>(ws: WebSocketStream<S>) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (handle, mut events) = WsActor::spawn(ws, WRITE_TIMEOUT);
        let transport = Self::new_inner(handle);

        let read_transport = transport.clone();
        let reader = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let text = match event {
                    WsEvent::Text(text) => text,
                    WsEvent::Closed(_) => break,
                    WsEvent::Pong => continue,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let waiter = read_transport.pending.lock().unwrap_or_else(|p| p.into_inner()).map.remove(&id);
                    if let Some(tx) = waiter {
                        if let Some(err) = value.get("error") {
                            let _ = tx.send(Err(RpcError::from_reply(&value, err)));
                        } else {
                            let _ = tx.send(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else if value.get("type").and_then(Value::as_str) == Some("event")
                    && let Some(event) = value.get("event").and_then(Value::as_str)
                {
                    let params = value.get("params").cloned().unwrap_or(Value::Null);
                    read_transport.dispatch_event(event, params);
                }
            }
            read_transport.mark_closed();
        });

        *transport.reader.lock().unwrap_or_else(|p| p.into_inner()) = Some(reader.abort_handle());
        transport
    }

    /// Registers a synchronous lifecycle/control observer invoked in wire order BEFORE any subsequent
    /// RPC reply on the WebSocket is resolved.
    pub(crate) fn add_control_observer(&self, observer: ControlObserver) -> u64 {
        let id = self.next_observer.fetch_add(1, Ordering::Relaxed);
        self.control_observers.lock().unwrap_or_else(|p| p.into_inner()).insert(id, observer);
        id
    }

    pub(crate) fn remove_control_observer(&self, id: u64) {
        self.control_observers.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
    }

    fn notify_control_observers(&self, ev: &ExtEvent) {
        let observers: Vec<ControlObserver> = self
            .control_observers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for observer in observers {
            observer(ev);
        }
    }

    fn dispatch_event(&self, event: &str, params: Value) {
        if is_capture_event(event) {
            let seq = self.capture_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self.capture_events.send(ExtEvent { seq, event: event.to_string(), params });
            return;
        }
        // Apply control/lifecycle transitions synchronously before the reader can resolve any later RPC reply.
        let seq = self.control_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ext_event = ExtEvent { seq, event: event.to_string(), params: params.clone() };
        self.notify_control_observers(&ext_event);
        let _ = self.control_events.send(ext_event);
        if event == "tab.removed" {
            let cap_seq = self.capture_seq.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self.capture_events.send(ExtEvent { seq: cap_seq, event: event.to_string(), params });
        }
    }

    /// Control/lifecycle event stream (tab open/close, navigation, net-quiet, transport close).
    pub fn control_events(&self) -> broadcast::Receiver<ExtEvent> {
        self.control_events.subscribe()
    }

    /// High-volume network capture event stream (isolated from control/lifecycle events).
    pub fn capture_events(&self) -> broadcast::Receiver<ExtEvent> {
        self.capture_events.subscribe()
    }

    /// Generates a unique lease identifier for attach or capture operations on this transport.
    pub fn next_lease_id(&self, kind: &str) -> String {
        let n = self.next_lease.fetch_add(1, Ordering::Relaxed);
        format!("{kind}-{n}")
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed() || self.pending.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    /// Sends a JSON message directly over the authenticated socket without expecting an RPC response.
    pub fn send_raw(&self, value: &Value) {
        if self.is_closed() {
            return;
        }
        let _ = self.ws.try_send_text(value.to_string());
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.send_with_timeout(method, params, RPC_TIMEOUT).await
    }

    pub async fn send_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed || self.ws.is_closed() {
                return Err(disconnected_error(false));
            }
            st.map.insert(id, tx);
        }
        let mut guard = PendingGuard { transport: self, id, armed: true };
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        if let Err(err) = self.ws.try_send_text(payload) {
            return Err(match err {
                SendError::Closed => disconnected_error(false),
                SendError::Full => overloaded_error(),
            });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => {
                guard.armed = false;
                result
            }
            Ok(Err(_)) => {
                guard.armed = false;
                Err(disconnected_error(true))
            }
            Err(_) => Err(RpcError {
                code: "timeout".into(),
                message: format!("Firefox extension RPC '{method}' timed out"),
                name: None,
                stack: None,
                is_syntax: false,
                interrupted: false,
                wire: Some(Box::new(WireError::Timeout {
                    ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })),
            }),
        }
    }

    fn try_fire_and_forget(&self, method: &str, params: &Value) -> Result<(), SendError> {
        if self.is_closed() {
            return Err(SendError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        self.ws.try_send_text(payload)
    }

    pub fn fire_and_forget(&self, method: &str, params: Value) {
        let _ = self.try_fire_and_forget(method, &params);
    }

    /// Enqueues a critical cleanup RPC from synchronous `Drop`; retries boundedly on saturation and closes the
    /// transport with 1011 if it still cannot be queued (or immediately when no Tokio runtime is active).
    pub(crate) fn fire_and_forget_or_close(self: &Arc<Self>, method: &'static str, params: Value) {
        if !matches!(self.try_fire_and_forget(method, &params), Err(SendError::Full)) {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let transport = self.clone();
            rt.spawn(async move {
                for attempt in 0..3 {
                    tokio::time::sleep(Duration::from_millis(50 * (attempt + 1))).await;
                    if !matches!(transport.try_fire_and_forget(method, &params), Err(SendError::Full)) {
                        return;
                    }
                }
                transport.close(1011, "failed to enqueue cleanup RPC on saturated transport");
            });
        } else {
            self.close(1011, "failed to enqueue cleanup RPC on saturated transport");
        }
    }

    /// Sends a WebSocket Close frame with the given code and reason, fails pending RPCs, and stops reading.
    /// Queues Close before aborting the reader so the actor flushes a specific 4001/4006/4007 frame before exiting.
    pub fn close(&self, code: u16, reason: &str) {
        self.ws.close(Some(WsHandle::close_frame(code, reason)));
        self.mark_closed();
        if let Some(reader) = self.reader.lock().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
    }

    fn mark_closed(&self) {
        let pending = {
            let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed {
                return;
            }
            st.closed = true;
            std::mem::take(&mut st.map)
        };
        let cseq = self.control_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let closed_event = ExtEvent { seq: cseq, event: "transport.closed".into(), params: Value::Null };
        // Apply transport close synchronously to all tabs BEFORE failing pending RPC waiters.
        self.notify_control_observers(&closed_event);
        for (_, tx) in pending {
            let _ = tx.send(Err(disconnected_error(true)));
        }
        let _ = self.control_events.send(closed_event);
        let nseq = self.capture_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.capture_events.send(ExtEvent { seq: nseq, event: "transport.closed".into(), params: Value::Null });
    }

    pub fn shutdown(&self) {
        self.close(1000, "");
    }

    /// Closes the transport and waits briefly for the actor to finish flushing the Close frame.
    pub async fn shutdown_and_wait(&self) {
        self.close(1000, "");
        let _ = tokio::time::timeout(WRITE_TIMEOUT, self.ws.closed()).await;
    }
}

impl Drop for FfExtTransport {
    fn drop(&mut self) {
        self.mark_closed();
        if let Some(reader) = self.reader.lock().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
    }
}

fn disconnected_error(interrupted: bool) -> RpcError {
    RpcError {
        code: "disconnected".into(),
        message: "Firefox extension disconnected".into(),
        name: None,
        stack: None,
        is_syntax: false,
        interrupted,
        wire: None,
    }
}

fn overloaded_error() -> RpcError {
    RpcError {
        code: "overloaded".into(),
        message: "Firefox extension outbound queue is full".into(),
        name: None,
        stack: None,
        is_syntax: false,
        interrupted: false,
        wire: Some(Box::new(WireError::Overloaded)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use browse_core::{BrowserDriver, BrowserEvent};
    use tokio_tungstenite::tungstenite::protocol::Role;

    use crate::FfExtBrowserDriver;

    #[tokio::test]
    async fn late_closed_subscriber_resolves_immediately() {
        let (server, client) = tokio::io::duplex(4096);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let transport = FfExtTransport::from_ws(server_ws);
        let live_driver = FfExtBrowserDriver::from_transport(
            transport.clone(),
            HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
        );
        let mut live_events = live_driver.events();
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), transport.ws.closed()).await.unwrap();
        assert!(transport.is_closed());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), live_events.recv()).await.unwrap(),
            Ok(BrowserEvent::Disconnected)
        ));
        let mut after_exit = live_driver.events();
        assert!(matches!(after_exit.try_recv(), Err(broadcast::error::TryRecvError::Closed)));

        let late_driver = FfExtBrowserDriver::from_transport(
            transport,
            HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
        );
        let mut late_events = late_driver.events();
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(100), late_events.recv()).await.unwrap(),
            Ok(BrowserEvent::Disconnected) | Err(broadcast::error::RecvError::Closed)
        ));
        let mut late_after_exit = late_driver.events();
        assert!(matches!(late_after_exit.try_recv(), Err(broadcast::error::TryRecvError::Closed)));
    }

    #[tokio::test]
    async fn saturated_queue_reports_overloaded_and_closes_on_failed_cleanup() {
        use browse_core::ws::OUTBOUND_CAPACITY;

        let (ws, mock) = WsHandle::mock();
        for _ in 0..OUTBOUND_CAPACITY {
            ws.try_send_text(String::from("{}")).unwrap();
        }
        let transport = FfExtTransport::new_inner(ws);
        let err = transport.send("tabs.list", json!({})).await.unwrap_err();
        assert_eq!(err.code, "overloaded");
        assert!(!err.interrupted);
        assert_eq!(err.wire_error(), WireError::Overloaded);
        assert!(!matches!(err.into_driver_error(), DriverError::Closed(_)));
        assert!(!transport.is_closed());
        assert_eq!(mock.close_requested(), None);

        let (events, _) = broadcast::channel(8);
        let (net_wake, _) = tokio::sync::watch::channel(0u64);
        let mut cap = crate::tab::NetCaptureState::default();
        cap.leases.insert(
            "cap-1".into(),
            crate::tab::CaptureLeaseEntry { bodies: false, status: crate::tab::CaptureLeaseStatus::Active },
        );
        let shared = Arc::new(crate::tab::SharedTab {
            tab_id: 7,
            lease_id: "attach-1".into(),
            top: browse_core::FrameId::from(String::from("7:0")),
            transport: transport.clone(),
            state: Mutex::new(crate::tab::TabState {
                frames: HashMap::new(),
                doc_tokens: HashMap::new(),
                pressed_frames: Vec::new(),
                frame_epoch: 0,
                net: crate::quiet::NetActivity::default(),
                closed: None,
                pending_nav: None,
            }),
            events,
            net_wake,
            net_capture: tokio::sync::Mutex::new(cap),
        });
        crate::capture::reconcile_disable_lease(shared.clone(), "cap-1".into()).await;
        assert!(transport.is_closed());
        assert_eq!(mock.close_requested(), Some(Some(1011)));
        assert!(shared.net_capture.lock().await.leases.is_empty());

        let (ws2, mock2) = WsHandle::mock();
        for _ in 0..OUTBOUND_CAPACITY {
            ws2.try_send_text(String::from("{}")).unwrap();
        }
        let transport2 = FfExtTransport::new_inner(ws2);
        let t2 = transport2.clone();
        std::thread::spawn(move || {
            t2.fire_and_forget_or_close("tabs.captureNetwork", json!({ "enabled": false }));
        })
        .join()
        .unwrap();
        assert!(transport2.is_closed());
        assert_eq!(mock2.close_requested(), Some(Some(1011)));
    }

    #[test]
    fn from_reply_preserves_protocol_messages_and_tagged_timeout_ms() {
        let unsupported_msg = json!({ "id": 1, "error": { "code": "protocol", "message": "CSS feature not supported" } });
        let rpc = RpcError::from_reply(&unsupported_msg, &unsupported_msg["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Protocol(m) if m == "CSS feature not supported"));

        let unsupported_word = json!({ "id": 2, "error": { "code": "protocol", "message": "unsupported directive" } });
        let rpc = RpcError::from_reply(&unsupported_word, &unsupported_word["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Protocol(m) if m == "unsupported directive"));

        let tagged_timeout = json!({ "id": 3, "error": "slow", "err": { "code": "timeout", "ms": 4200 } });
        let rpc = RpcError::from_reply(&tagged_timeout, &tagged_timeout["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Timeout(d) if d == Duration::from_millis(4200)));

        let plain_timeout = json!({ "id": 4, "error": { "code": "timeout", "message": "slow" } });
        let rpc = RpcError::from_reply(&plain_timeout, &plain_timeout["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Timeout(d) if d == RPC_TIMEOUT));

        let missing_tab = json!({ "id": 5, "error": { "code": "protocol", "message": "Invalid tab ID: 42" } });
        let rpc = RpcError::from_reply(&missing_tab, &missing_tab["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Closed(CloseReason::Closed)));

        let explicit_unsupported = json!({ "id": 6, "error": { "code": "unsupported", "message": "custom" } });
        let rpc = RpcError::from_reply(&explicit_unsupported, &explicit_unsupported["error"]);
        assert!(matches!(rpc.into_driver_error(), DriverError::Unsupported("operation")));
        assert!(std::mem::size_of::<RpcError>() <= 128);
    }

    #[tokio::test]
    async fn disconnect_distinguishes_pre_send_from_in_flight() {
        let (server, client) = tokio::io::duplex(4096);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let transport = FfExtTransport::from_ws(server_ws);
        let inflight_transport = transport.clone();
        let inflight = tokio::spawn(async move { inflight_transport.send("tabs.list", json!({})).await });
        for _ in 0..50 {
            if !transport.pending.lock().unwrap().map.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!transport.pending.lock().unwrap().map.is_empty());
        drop(client);
        let err = tokio::time::timeout(Duration::from_secs(2), inflight).await.unwrap().unwrap().unwrap_err();
        assert_eq!(err.code, "disconnected");
        assert!(err.interrupted);
        assert!(matches!(err.into_driver_error(), DriverError::Interrupted { reattached: false, .. }));

        let pre_send = transport.send("tabs.list", json!({})).await.unwrap_err();
        assert_eq!(pre_send.code, "disconnected");
        assert!(!pre_send.interrupted);
        assert!(matches!(pre_send.into_driver_error(), DriverError::Closed(CloseReason::BrowserDisconnected)));
    }
}
