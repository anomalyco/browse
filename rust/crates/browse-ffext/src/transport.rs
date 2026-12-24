//! Authenticated WebSocket JSON-RPC transport for a connected Firefox WebExtension background page.
//!
//! Authentication and origin checks live in `browse-relay`'s pairing handshake; this module pumps RPC
//! requests, responses, and separates control/lifecycle events from high-volume network capture events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::{CloseReason, DriverError, JsError};
use futures_util::stream::SplitStream;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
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
}

impl RpcError {
    pub fn into_driver_error(self) -> DriverError {
        match self.code.as_str() {
            "stale" => DriverError::Stale,
            "closed" => DriverError::Closed(CloseReason::Closed),
            "disconnected" => DriverError::Closed(CloseReason::BrowserDisconnected),
            "unsupported" => {
                let msg = self.message.to_lowercase();
                if msg.contains("background tab screenshot") {
                    DriverError::Unsupported("background tab screenshot")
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
            "refused" | "forbidden" => DriverError::Refused(self.message),
            "timeout" => DriverError::Timeout(RPC_TIMEOUT),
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
    outgoing: Mutex<Option<mpsc::UnboundedSender<Message>>>,
    pending: Mutex<PendingState>,
    control_observers: Mutex<HashMap<u64, ControlObserver>>,
    control_events: broadcast::Sender<ExtEvent>,
    capture_events: broadcast::Sender<ExtEvent>,
    next_id: AtomicU64,
    next_lease: AtomicU64,
    next_observer: AtomicU64,
    control_seq: AtomicU64,
    capture_seq: AtomicU64,
    closed: AtomicBool,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
    writer: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl FfExtTransport {
    /// Starts the RPC reader/writer pumps over an already-upgraded, already-authenticated WebSocket.
    pub fn from_stream<S>(ws: WebSocketStream<S>) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut sink, stream) = ws.split();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel::<Message>();
        let writer = tokio::spawn(async move {
            while let Some(message) = outgoing_rx.recv().await {
                let closing = matches!(message, Message::Close(_));
                let sent = tokio::time::timeout(WRITE_TIMEOUT, sink.send(message)).await;
                if !matches!(sent, Ok(Ok(()))) || closing {
                    break;
                }
            }
            drop(outgoing_rx);
            let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.close()).await;
        });
        Self::from_split(outgoing_tx, stream, writer)
    }

    /// Takes ownership of an already-split WebSocket (outgoing channel, incoming stream, and writer task)
    /// once the relay's pairing handshake has succeeded. The writer must drop its receiver when it stops: that closes
    /// the transport even while the extension keeps sending.
    pub fn from_split<S>(
        outgoing: mpsc::UnboundedSender<Message>,
        mut stream: SplitStream<WebSocketStream<S>>,
        writer: tokio::task::JoinHandle<()>,
    ) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (control_tx, _) = broadcast::channel(CONTROL_CHANNEL_CAP);
        let (capture_tx, _) = broadcast::channel(CAPTURE_CHANNEL_CAP);
        // The reader watches the writer through this; it is aborted on close and drop, so it never keeps the writer up.
        let writable = outgoing.clone();
        let transport = Arc::new(Self {
            outgoing: Mutex::new(Some(outgoing)),
            pending: Mutex::new(PendingState { closed: false, map: HashMap::new() }),
            control_observers: Mutex::new(HashMap::new()),
            control_events: control_tx,
            capture_events: capture_tx,
            next_id: AtomicU64::new(1),
            next_lease: AtomicU64::new(1),
            next_observer: AtomicU64::new(1),
            control_seq: AtomicU64::new(0),
            capture_seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            reader: Mutex::new(None),
            writer: Mutex::new(Some(writer)),
        });

        let read_transport = transport.clone();
        let reader = tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    next = stream.next() => next,
                    _ = writable.closed() => break,
                };
                let Some(msg) = next else { break };
                let text = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let waiter = read_transport.pending.lock().unwrap_or_else(|p| p.into_inner()).map.remove(&id);
                    if let Some(tx) = waiter {
                        if let Some(err) = value.get("error") {
                            let rpc_err = RpcError {
                                code: err.get("code").and_then(Value::as_str).unwrap_or("protocol").to_string(),
                                message: err.get("message").and_then(Value::as_str).unwrap_or("extension error").to_string(),
                                name: err.get("name").and_then(Value::as_str).map(str::to_string),
                                stack: err.get("stack").and_then(Value::as_str).map(str::to_string),
                                is_syntax: err.get("isSyntax").and_then(Value::as_bool).unwrap_or(false),
                            };
                            let _ = tx.send(Err(rpc_err));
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
        self.closed.load(Ordering::Acquire)
    }

    fn enqueue(&self, message: Message) -> bool {
        let guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().is_some_and(|tx| tx.send(message).is_ok())
    }

    /// Sends a JSON message directly over the authenticated socket without expecting an RPC response.
    pub fn send_raw(&self, value: &Value) {
        if self.is_closed() {
            return;
        }
        let _ = self.enqueue(Message::Text(value.to_string().into()));
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.send_with_timeout(method, params, RPC_TIMEOUT).await
    }

    pub async fn send_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed {
                return Err(disconnected_error());
            }
            st.map.insert(id, tx);
        }
        let mut guard = PendingGuard { transport: self, id, armed: true };
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        if !self.enqueue(Message::Text(payload.into())) {
            return Err(disconnected_error());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => {
                guard.armed = false;
                result
            }
            Ok(Err(_)) => {
                guard.armed = false;
                Err(disconnected_error())
            }
            Err(_) => Err(RpcError {
                code: "timeout".into(),
                message: format!("Firefox extension RPC '{method}' timed out"),
                name: None,
                stack: None,
                is_syntax: false,
            }),
        }
    }

    pub fn fire_and_forget(&self, method: &str, params: Value) {
        if self.is_closed() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        let _ = self.enqueue(Message::Text(payload.into()));
    }

    /// Sends a WebSocket Close frame with the given code and reason, fails pending RPCs, and stops reading.
    /// Drops the outgoing channel right after queueing Close so the writer task flushes it and terminates cleanly.
    pub fn close(&self, code: u16, reason: &str) {
        if let Some(tx) = self.outgoing.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let frame = Message::Close(Some(CloseFrame {
                code: CloseCode::from(code),
                reason: reason.to_string().into(),
            }));
            let _ = tx.send(frame);
        }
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
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut st.map)
        };
        let cseq = self.control_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let closed_event = ExtEvent { seq: cseq, event: "transport.closed".into(), params: Value::Null };
        // Apply transport close synchronously to all tabs BEFORE failing pending RPC waiters.
        self.notify_control_observers(&closed_event);
        for (_, tx) in pending {
            let _ = tx.send(Err(disconnected_error()));
        }
        let _ = self.control_events.send(closed_event);
        let nseq = self.capture_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.capture_events.send(ExtEvent { seq: nseq, event: "transport.closed".into(), params: Value::Null });
    }

    pub fn shutdown(&self) {
        self.close(1000, "");
    }

    /// Closes the transport and waits briefly for the writer task to flush the Close frame.
    pub async fn shutdown_and_wait(&self) {
        self.close(1000, "");
        let writer = self.writer.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut handle) = writer
            && tokio::time::timeout(WRITE_TIMEOUT, &mut handle).await.is_err()
        {
            handle.abort();
        }
    }
}

impl Drop for FfExtTransport {
    fn drop(&mut self) {
        // Drop outgoing first so the writer drains any already-queued Close frame and exits under WRITE_TIMEOUT
        // without aborting a Close 4001/4006/4007 mid-flush.
        let _ = self.outgoing.lock().unwrap_or_else(|p| p.into_inner()).take();
        self.mark_closed();
        if let Some(reader) = self.reader.lock().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
    }
}

fn disconnected_error() -> RpcError {
    RpcError {
        code: "disconnected".into(),
        message: "Firefox extension disconnected".into(),
        name: None,
        stack: None,
        is_syntax: false,
    }
}