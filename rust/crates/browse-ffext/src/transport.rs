//! Authenticated WebSocket JSON-RPC transport for a connected Firefox WebExtension background page.
//!
//! Authentication and origin checks live in `browse-relay`'s pairing handshake; this module only pumps RPC
//! requests, responses, and events on an already-verified WebSocket.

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

#[derive(Debug, Clone)]
pub struct ExtEvent {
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
                // Map known static reasons so callers get clean typed Unsupported errors.
                let msg = self.message.to_lowercase();
                if msg.contains("background tab screenshot") {
                    DriverError::Unsupported("background tab screenshot")
                } else if msg.contains("main world") {
                    DriverError::Unsupported("MAIN world execution")
                } else if msg.contains("dialog") {
                    DriverError::Unsupported("dialog handling")
                } else {
                    DriverError::Unsupported("operation")
                }
            }
            "refused" => DriverError::Refused(self.message),
            "timeout" => DriverError::Timeout(RPC_TIMEOUT),
            _ => DriverError::Protocol(self.message),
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

pub struct FfExtTransport {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>,
    events: broadcast::Sender<ExtEvent>,
    next_id: AtomicU64,
    closed: AtomicBool,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
    writer: Mutex<Option<tokio::task::AbortHandle>>,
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
                if sink.send(message).await.is_err() || closing {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        Self::from_split(outgoing_tx, stream, writer)
    }

    /// Takes ownership of an already-split WebSocket (outgoing channel, incoming stream, and writer task)
    /// once the relay's pairing handshake has succeeded.
    pub fn from_split<S>(
        outgoing: mpsc::UnboundedSender<Message>,
        mut stream: SplitStream<WebSocketStream<S>>,
        writer: tokio::task::JoinHandle<()>,
    ) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (events_tx, _) = broadcast::channel(512);
        let transport = Arc::new(Self {
            outgoing,
            pending: Mutex::new(HashMap::new()),
            events: events_tx,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            reader: Mutex::new(None),
            writer: Mutex::new(Some(writer.abort_handle())),
        });

        let read_transport = transport.clone();
        let reader = tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = value.get("id").and_then(Value::as_u64) {
                    let waiter = read_transport.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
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
                    let _ = read_transport.events.send(ExtEvent { event: event.to_string(), params });
                }
            }
            read_transport.mark_closed();
        });

        *transport.reader.lock().unwrap_or_else(|p| p.into_inner()) = Some(reader.abort_handle());
        transport
    }

    pub fn events(&self) -> broadcast::Receiver<ExtEvent> {
        self.events.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Sends a JSON message directly over the authenticated socket without expecting an RPC response.
    pub fn send_raw(&self, value: &Value) {
        if self.is_closed() {
            return;
        }
        let _ = self.outgoing.send(Message::Text(value.to_string().into()));
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        if self.is_closed() {
            return Err(disconnected_error());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(id, tx);
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        if self.outgoing.send(Message::Text(payload.into())).is_err() {
            self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            return Err(disconnected_error());
        }
        match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(disconnected_error()),
            Err(_) => {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                Err(RpcError {
                    code: "timeout".into(),
                    message: format!("Firefox extension RPC '{method}' timed out"),
                    name: None,
                    stack: None,
                    is_syntax: false,
                })
            }
        }
    }

    pub fn fire_and_forget(&self, method: &str, params: Value) {
        if self.is_closed() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        let _ = self.outgoing.send(Message::Text(payload.into()));
    }

    /// Sends a WebSocket Close frame with the given code and reason, fails pending RPCs, and stops reading.
    /// Leaves the writer task alive long enough to flush the Close frame to the peer.
    pub fn close(&self, code: u16, reason: &str) {
        let frame = Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: reason.to_string().into(),
        }));
        let _ = self.outgoing.send(frame);
        self.mark_closed();
        if let Some(reader) = self.reader.lock().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
    }

    fn mark_closed(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|p| p.into_inner()));
        for (_, tx) in pending {
            let _ = tx.send(Err(disconnected_error()));
        }
        let _ = self.events.send(ExtEvent { event: "transport.closed".into(), params: Value::Null });
    }

    pub fn shutdown(&self) {
        self.close(1000, "");
    }
}

impl Drop for FfExtTransport {
    fn drop(&mut self) {
        self.mark_closed();
        if let Some(reader) = self.reader.lock().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
        if let Some(writer) = self.writer.lock().unwrap_or_else(|p| p.into_inner()).take() {
            writer.abort();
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