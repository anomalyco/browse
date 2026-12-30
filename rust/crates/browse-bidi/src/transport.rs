//! The WebDriver BiDi wire: the `BiDiTransport` seam (so tests can script a fake browser) and `BiDiClient`, one
//! WebSocket session to a browser's `/session` endpoint.
//!
//! A browser such as Firefox allows a single BiDi session at a time, and keeps it until `session.end`: closing the
//! socket without ending the session leaves the endpoint refusing every later client. `BiDiClient` therefore ends
//! the session on `shutdown` and, best effort, when it is dropped.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use browse_core::ws::{ReplyMatcher, SendError, WRITE_TIMEOUT, WsActor, WsEvent, WsHandle};
use browse_core::{CloseReason, DriverError, DriverResult};
use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
/// Full-page screenshots arrive as one base64 message, which can be far larger than tungstenite's defaults.
const MAX_MESSAGE: usize = 1 << 30;

/// A failed BiDi command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BiDiError {
    /// The browser answered with an error; `error` is the WebDriver error code (`no such frame`, `unknown command`, ...).
    Command { error: String, message: String },
    /// The outbound WebSocket queue is full; the command was not sent.
    Overloaded,
    /// The connection closed before the browser answered.
    Closed,
}

impl BiDiError {
    /// The WebDriver error code, when the browser answered.
    pub fn code(&self) -> Option<&str> {
        match self {
            BiDiError::Command { error, .. } => Some(error),
            BiDiError::Overloaded | BiDiError::Closed => None,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            BiDiError::Command { message, .. } => message,
            BiDiError::Overloaded => "the outbound command queue is full",
            BiDiError::Closed => "the connection closed",
        }
    }
}

impl fmt::Display for BiDiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BiDiError::Command { error, message } if message.is_empty() => f.write_str(error),
            BiDiError::Command { error, message } => write!(f, "{error}: {message}"),
            BiDiError::Overloaded => f.write_str("the browser WebSocket send queue is full"),
            BiDiError::Closed => f.write_str("the browser connection closed"),
        }
    }
}

impl std::error::Error for BiDiError {}

/// One event the session received.
#[derive(Debug, Clone)]
pub struct BiDiEvent {
    pub method: String,
    pub params: Value,
}

/// A WebDriver BiDi session: commands and the session's events.
/// A `'static` future for a queued BiDi command's reply that does not keep the transport alive.
pub type BiDiReply = Pin<Box<dyn Future<Output = Result<Value, BiDiError>> + Send>>;

#[async_trait]
pub trait BiDiTransport: Send + Sync {
    async fn send(&self, method: &str, params: Value) -> Result<Value, BiDiError>;
    /// Queues a command synchronously and returns a `'static` future for its reply without keeping the transport
    /// alive. Dropping the last `BiDiClient` ends the session and wakes pending replies with [`BiDiError::Closed`].
    fn send_detached(
        &self,
        method: &str,
        params: Value,
    ) -> Result<BiDiReply, BiDiError>;
    /// Every event the session receives. The channel closes when the connection does.
    fn events(&self) -> broadcast::Receiver<BiDiEvent>;
}

#[derive(Default)]
struct PendingState {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value, BiDiError>>>,
}

type PendingMap = Arc<Mutex<PendingState>>;

/// Removes a command's pending entry when its caller stops waiting, answered or not.
struct PendingGuard {
    id: u64,
    pending: PendingMap,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).map.remove(&self.id);
    }
}

fn close_pending(pending: &PendingMap) {
    let waiting: Vec<_> = {
        let mut st = pending.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        st.map.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiting {
        let _ = tx.send(Err(BiDiError::Closed));
    }
}

/// A WebDriver BiDi session over one WebSocket.
pub struct BiDiClient {
    ws: WsHandle,
    pending: PendingMap,
    next: AtomicU64,
    events: Arc<Mutex<Option<broadcast::Sender<BiDiEvent>>>>,
    ended: AtomicBool,
    capabilities: Value,
}

/// `ws://host:port` (what Firefox prints) becomes the session endpoint `ws://host:port/session`.
pub fn session_url(url: &str) -> String {
    let trimmed = url.trim();
    let rest = trimmed.split_once("://").map(|(_, rest)| rest).unwrap_or(trimmed);
    if rest.contains('/') && !rest.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{}/session", trimmed.trim_end_matches('/'))
    }
}

impl BiDiClient {
    /// Connects to `url` (`ws://127.0.0.1:<port>` or its `/session` endpoint) and starts a session that leaves
    /// user prompts open for browse to answer.
    pub async fn connect(url: &str) -> DriverResult<Arc<BiDiClient>> {
        let url = session_url(url);
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, open_stream(&url))
            .await
            .map_err(|_| DriverError::Timeout(CONNECT_TIMEOUT))??;
        Self::connect_stream(&url, stream).await
    }

    /// Like `connect`, but only to a loopback address unless `allow_remote`: the peer is checked on the open TCP
    /// connection, before the WebSocket handshake. Returns the client and whether its peer is loopback.
    pub async fn connect_loopback_checked(url: &str, allow_remote: bool) -> DriverResult<(Arc<BiDiClient>, bool)> {
        let url = session_url(url);
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, open_stream(&url))
            .await
            .map_err(|_| DriverError::Timeout(CONNECT_TIMEOUT))??;
        let local = stream.peer_addr().map(|peer| peer.ip().is_loopback()).unwrap_or(false);
        if !local && !allow_remote {
            return Err(DriverError::Refused(format!("the WebDriver BiDi endpoint at {url} is not on this computer")));
        }
        Ok((Self::connect_stream(&url, stream).await?, local))
    }

    /// Starts a session over a TCP connection the caller already opened to `url`'s host (so it could check the peer).
    /// No `Origin` header is sent: Firefox refuses a WebSocket upgrade that has one.
    pub async fn connect_stream(url: &str, stream: tokio::net::TcpStream) -> DriverResult<Arc<BiDiClient>> {
        let url = session_url(url);
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (socket, _) =
            tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::client_async_with_config(url.as_str(), stream, Some(config)))
                .await
                .map_err(|_| DriverError::Timeout(CONNECT_TIMEOUT))?
                .map_err(|error| {
                    DriverError::Refused(format!("could not connect to the WebDriver BiDi endpoint at {url}: {error}"))
                })?;
        let (ws, mut incoming) = WsActor::spawn(socket, WRITE_TIMEOUT);
        let pending: PendingMap = Arc::default();
        let (events, _) = broadcast::channel(4096);
        let events = Arc::new(Mutex::new(Some(events)));

        let reader_pending = pending.clone();
        let reader_events = events.clone();
        tokio::spawn(async move {
            while let Some(event) = incoming.recv().await {
                match event {
                    WsEvent::Text(text) => dispatch(text.as_str(), &reader_pending, &reader_events),
                    WsEvent::Closed(_) => break,
                    WsEvent::Pong => {}
                }
            }
            close_pending(&reader_pending);
            reader_events.lock().unwrap_or_else(|p| p.into_inner()).take();
        });

        let mut client = BiDiClient {
            ws,
            pending,
            next: AtomicU64::new(1),
            events,
            ended: AtomicBool::new(true),
            capabilities: Value::Null,
        };
        let status = client.timed("session.status", json!({})).await?;
        if status.get("ready").and_then(Value::as_bool) == Some(false) {
            let message = status.get("message").and_then(Value::as_str).unwrap_or("not ready");
            return Err(DriverError::Refused(format!(
                "the browser's WebDriver BiDi endpoint at {url} is busy ({message}): another client holds its only session; close that client, or restart the browser"
            )));
        }
        let capabilities = json!({ "alwaysMatch": { "unhandledPromptBehavior": { "default": "ignore" } } });
        let session = match client.send("session.new", json!({ "capabilities": capabilities })).await {
            Ok(session) => session,
            Err(BiDiError::Command { error, message }) if error == "session not created" => {
                return Err(DriverError::Refused(format!(
                    "the browser refused a WebDriver BiDi session ({message}); another client may hold it, or the browser needs a restart"
                )));
            }
            Err(error) => return Err(crate::map_error(error)),
        };
        client.ended.store(false, Ordering::SeqCst);
        client.capabilities = session.get("capabilities").cloned().unwrap_or(Value::Null);
        Ok(Arc::new(client))
    }

    async fn timed(&self, method: &str, params: Value) -> DriverResult<Value> {
        match tokio::time::timeout(SESSION_TIMEOUT, self.send(method, params)).await {
            Ok(result) => result.map_err(crate::map_error),
            Err(_) => Err(DriverError::Timeout(SESSION_TIMEOUT)),
        }
    }

    /// The capabilities `session.new` returned (`browserName`, `browserVersion`, ...).
    pub fn capabilities(&self) -> &Value {
        &self.capabilities
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed() || self.pending.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    /// After `browser.close`, suppress both `session.end` and commands from tabs being dropped.
    pub(crate) fn mark_ended(&self) {
        self.ended.store(true, Ordering::SeqCst);
        close_pending(&self.pending);
    }

    /// Queues `session.end` on the dedicated close channel at most once so cancellation, timeout, or a later
    /// `Drop` cannot preempt it with a bare Close frame.
    fn request_end(&self) -> bool {
        if self.ended.swap(true, Ordering::SeqCst) || self.is_closed() {
            return false;
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let end = json!({ "id": id, "method": "session.end", "params": {} });
        self.ws.close_after(end.to_string(), Some(is_reply_to(id)), None);
        true
    }

    /// Ends the session so the browser accepts a new client. Idempotent.
    pub async fn shutdown(&self) {
        if self.request_end() {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.ws.closed()).await;
        }
    }

    #[cfg(test)]
    pub(crate) fn ws(&self) -> &WsHandle {
        &self.ws
    }
}

/// Opens the TCP connection a `ws://host:port/...` URL names.
async fn open_stream(url: &str) -> DriverResult<tokio::net::TcpStream> {
    let refused = |detail: String| DriverError::Refused(format!("could not connect to the WebDriver BiDi endpoint at {url}: {detail}"));
    let uri: tokio_tungstenite::tungstenite::http::Uri = url.parse().map_err(|error| refused(format!("{error}")))?;
    if uri.scheme_str() != Some("ws") {
        return Err(refused("only ws:// endpoints are supported".into()));
    }
    let host = uri.host().ok_or_else(|| refused("the URL has no host".into()))?;
    let port = uri.port_u16().unwrap_or(80);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    tokio::net::TcpStream::connect((host, port)).await.map_err(|error| refused(error.to_string()))
}

impl Drop for BiDiClient {
    fn drop(&mut self) {
        // The actor sends this and awaits its reply before closing the socket, so the browser frees its session.
        if !self.request_end() {
            self.ws.close(None);
        }
        // Wake detached waiters immediately instead of waiting on the `session.end` reply; `request_end` must run
        // first because it checks `is_closed()`.
        close_pending(&self.pending);
    }
}

fn is_reply_to(id: u64) -> ReplyMatcher {
    Arc::new(move |text: &str| {
        serde_json::from_str::<Value>(text)
            .is_ok_and(|v| v.get("method").is_none() && v.get("id").and_then(Value::as_u64) == Some(id))
    })
}

fn dispatch(text: &str, pending: &PendingMap, events: &Mutex<Option<broadcast::Sender<BiDiEvent>>>) {
    let Ok(value) = serde_json::from_str::<Value>(text) else { return };
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "event" || (value.get("id").is_none() && value.get("method").is_some()) {
        let method = value.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        if let Some(sender) = events.lock().unwrap().as_ref() {
            let _ = sender.send(BiDiEvent { method, params });
        }
        return;
    }
    let Some(id) = value.get("id").and_then(Value::as_u64) else { return };
    let Some(tx) = pending.lock().unwrap_or_else(|p| p.into_inner()).map.remove(&id) else { return };
    let result = if kind == "error" || value.get("error").is_some_and(Value::is_string) {
        Err(BiDiError::Command {
            error: value.get("error").and_then(Value::as_str).unwrap_or("unknown error").to_string(),
            message: value.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        })
    } else {
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    };
    let _ = tx.send(result);
}

type Enqueued = (oneshot::Receiver<Result<Value, BiDiError>>, PendingGuard);

impl BiDiClient {
    fn enqueue(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Enqueued, BiDiError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed || self.ws.is_closed() {
                return Err(BiDiError::Closed);
            }
            st.map.insert(id, tx);
        }
        let guard = PendingGuard { id, pending: self.pending.clone() };
        let message = json!({ "id": id, "method": method, "params": params });
        if let Err(err) = self.ws.try_send_text(message.to_string()) {
            return Err(match err {
                SendError::Closed => BiDiError::Closed,
                SendError::Full => BiDiError::Overloaded,
            });
        }
        Ok((rx, guard))
    }
}

#[async_trait]
impl BiDiTransport for BiDiClient {
    async fn send(&self, method: &str, params: Value) -> Result<Value, BiDiError> {
        let (rx, _guard) = self.enqueue(method, params)?;
        rx.await.unwrap_or(Err(BiDiError::Closed))
    }

    fn send_detached(
        &self,
        method: &str,
        params: Value,
    ) -> Result<BiDiReply, BiDiError> {
        let (rx, guard) = self.enqueue(method, params)?;
        Ok(Box::pin(async move {
            let _guard = guard;
            rx.await.unwrap_or(Err(BiDiError::Closed))
        }))
    }

    fn events(&self) -> broadcast::Receiver<BiDiEvent> {
        match self.events.lock().unwrap().as_ref() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }
}

/// Maps a BiDi error by its WebDriver error code (never its message) to the typed driver error. Commands with their
/// own meaning for a code (`no such history entry`, `no such network data`, ...) handle it before calling this.
pub fn map_error(error: BiDiError) -> DriverError {
    let (code, message) = match error {
        BiDiError::Closed => return DriverError::Closed(CloseReason::BrowserDisconnected),
        BiDiError::Overloaded => return DriverError::Protocol("browser WebSocket send queue is full".into()),
        BiDiError::Command { error, message } => (error, message),
    };
    match code.as_str() {
        "no such frame" | "no such node" | "no such handle" | "stale element reference" | "detached shadow root" => {
            DriverError::Stale
        }
        "unknown command" => DriverError::Unsupported("this WebDriver BiDi command"),
        "invalid session id" => DriverError::Closed(CloseReason::BrowserDisconnected),
        "no such alert" => DriverError::NoDialog,
        "unable to set file input" => DriverError::Refused(message),
        _ if message.is_empty() => DriverError::Protocol(code),
        _ => DriverError::Protocol(format!("{code}: {message}")),
    }
}

/// An open session whose outgoing commands (including any from Drop) the test can inspect.
#[cfg(test)]
pub(crate) fn recording_client() -> (Arc<BiDiClient>, browse_core::ws::MockWs) {
    let (ws, messages) = WsHandle::mock();
    let client = BiDiClient {
        ws,
        pending: Arc::default(),
        next: AtomicU64::new(1),
        events: Arc::default(),
        ended: AtomicBool::new(false),
        capabilities: Value::Null,
    };
    (Arc::new(client), messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(error: &str, message: &str) -> BiDiError {
        BiDiError::Command { error: error.into(), message: message.into() }
    }

    #[test]
    fn session_urls() {
        assert_eq!(session_url("ws://127.0.0.1:9222"), "ws://127.0.0.1:9222/session");
        assert_eq!(session_url("ws://127.0.0.1:9222/"), "ws://127.0.0.1:9222/session");
        assert_eq!(session_url("ws://127.0.0.1:9222/session"), "ws://127.0.0.1:9222/session");
        assert_eq!(session_url("ws://127.0.0.1:9222/session/abc"), "ws://127.0.0.1:9222/session/abc");
    }

    #[test]
    fn errors_map_by_code() {
        assert!(matches!(map_error(command("no such frame", "Browsing Context with id x not found")), DriverError::Stale));
        assert!(matches!(map_error(command("no such node", "")), DriverError::Stale));
        assert!(matches!(map_error(command("no such handle", "")), DriverError::Stale));
        assert!(matches!(map_error(command("unknown command", "emulation.nope")), DriverError::Unsupported(_)));
        assert!(matches!(
            map_error(command("invalid session id", "")),
            DriverError::Closed(CloseReason::BrowserDisconnected)
        ));
        assert!(matches!(map_error(BiDiError::Closed), DriverError::Closed(CloseReason::BrowserDisconnected)));
        assert!(matches!(map_error(BiDiError::Overloaded), DriverError::Protocol(_)));
        assert!(matches!(map_error(command("unable to set file input", "not a file input")), DriverError::Refused(m) if m == "not a file input"));
        assert!(matches!(map_error(command("no such alert", "")), DriverError::NoDialog));
        // The message text never decides the variant.
        assert!(matches!(map_error(command("invalid argument", "no such frame")), DriverError::Protocol(_)));
    }

    #[test]
    fn dispatch_routes_answers_and_events() {
        let pending: PendingMap = Arc::default();
        let (sender, mut rx) = broadcast::channel(8);
        let events = Mutex::new(Some(sender));
        let (tx, mut answer) = oneshot::channel();
        pending.lock().unwrap().map.insert(3, tx);
        dispatch(r#"{"type":"event","method":"log.entryAdded","params":{"text":"hi"}}"#, &pending, &events);
        let event = rx.try_recv().unwrap();
        assert_eq!(event.method, "log.entryAdded");
        assert_eq!(event.params["text"], "hi");
        dispatch(r#"{"type":"error","id":3,"error":"no such frame","message":"gone"}"#, &pending, &events);
        assert_eq!(answer.try_recv().unwrap(), Err(command("no such frame", "gone")));
        assert!(pending.lock().unwrap().map.is_empty());
        let (tx, mut answer) = oneshot::channel();
        pending.lock().unwrap().map.insert(4, tx);
        dispatch(r#"{"type":"success","id":4,"result":{"ok":1}}"#, &pending, &events);
        assert_eq!(answer.try_recv().unwrap(), Ok(json!({ "ok": 1 })));
        dispatch("not json", &pending, &events);
        dispatch(r#"{"type":"success","id":99,"result":{}}"#, &pending, &events);
    }

    #[test]
    fn is_reply_to_matches_only_responses_with_id() {
        let is_reply = is_reply_to(7);
        assert!(is_reply(r#"{"type":"success","id":7,"result":{}}"#));
        assert!(is_reply(r#"{"type":"error","id":7,"error":"unknown error","message":"boom"}"#));
        assert!(!is_reply(r#"{"type":"success","id":8,"result":{}}"#));
        assert!(!is_reply(r#"{"type":"success","id":"7","result":{}}"#));
        assert!(!is_reply(r#"{"type":"event","method":"log.entryAdded","params":{}}"#));
        assert!(!is_reply(r#"{"id":7,"method":"session.end","params":{}}"#));
        assert!(!is_reply("not json"));
    }

    #[tokio::test]
    async fn cancelled_shutdown_still_sends_session_end_before_close() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (server, client_io) = tokio::io::duplex(256);
        let client_ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let mut peer = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (ws, _events) = WsActor::spawn(client_ws, Duration::from_secs(2));
        let client = BiDiClient {
            ws,
            pending: Arc::default(),
            next: AtomicU64::new(1),
            events: Arc::default(),
            ended: AtomicBool::new(false),
            capabilities: Value::Null,
        };

        // Stall the in-flight write on the tiny duplex buffer and queue a follow-up frame (below OUTBOUND_CAPACITY).
        let big = format!(r#"{{"id":100,"pad":"{}"}}"#, "x".repeat(4096));
        client.ws.try_send_text(big.clone()).unwrap();
        client.ws.try_send_text(String::from(r#"{"id":101,"method":"queued"}"#)).unwrap();
        tokio::task::yield_now().await;

        // Time out explicit shutdown while the write is blocked, then drop the client so Drop runs ws.close(None).
        assert!(tokio::time::timeout(Duration::from_millis(20), client.shutdown()).await.is_err());
        drop(client);

        // Drain frames until session.end arrives (the stalled big frame may arrive first; Close must not preempt it).
        let mut end_id = None;
        for _ in 0..3 {
            match tokio::time::timeout(Duration::from_secs(2), peer.next()).await.unwrap() {
                Some(Ok(Message::Text(text))) => {
                    let msg: Value = serde_json::from_str(&text).unwrap();
                    if msg.get("method").and_then(Value::as_str) == Some("session.end") {
                        end_id = msg.get("id").and_then(Value::as_u64);
                        break;
                    }
                    assert_eq!(text.as_str(), big, "unexpected queued frame before session.end");
                }
                other => panic!("expected session.end before close, got {other:?}"),
            }
        }
        let end_id = end_id.expect("peer must receive session.end");
        assert!(tokio::time::timeout(Duration::from_millis(40), peer.next()).await.is_err(), "Close sent before session.end reply");
        peer.send(Message::Text(format!(r#"{{"type":"success","id":{end_id},"result":{{}}}}"#).into())).await.unwrap();
        let close = tokio::time::timeout(Duration::from_secs(2), peer.next()).await.unwrap();
        assert!(matches!(close, Some(Ok(Message::Close(_)))), "expected close after reply, got {close:?}");
    }

    #[tokio::test]
    async fn cancelled_key_does_not_keep_client_alive_or_hold_key_lock_after_drop() {
        use browse_core::{BrowserDriver, DriverInfo, FrameId, KeyEvent, Modifiers, TargetId};
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (perform_tx, perform_rx) = oneshot::channel::<u64>();
        let (end_tx, end_rx) = oneshot::channel::<u64>();
        let (finish_tx, finish_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut perform_tx = Some(perform_tx);
            let mut end_id = None;
            while let Some(frame) = peer.next().await {
                let Message::Text(text) = frame.unwrap() else { continue };
                let msg: Value = serde_json::from_str(&text).unwrap();
                let id = msg["id"].as_u64().unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let result = match method {
                    "session.status" => json!({ "ready": true, "message": "" }),
                    "session.new" => json!({ "sessionId": "s1", "capabilities": { "browserName": "firefox" } }),
                    "session.subscribe" => json!({ "subscription": format!("sub-{id}") }),
                    "session.unsubscribe" => json!({}),
                    "browsingContext.getTree" => {
                        json!({ "contexts": [{ "context": "top", "url": "http://a/", "parent": null, "children": [] }] })
                    }
                    "script.evaluate" => json!({ "type": "success", "result": { "type": "number", "value": 0 } }),
                    "script.callFunction" => json!({ "type": "success", "result": { "type": "boolean", "value": true } }),
                    "input.performActions" => {
                        // Withhold the reply while keeping the socket open.
                        if let Some(tx) = perform_tx.take() {
                            let _ = tx.send(id);
                        }
                        continue;
                    }
                    "session.end" => {
                        end_id = Some(id);
                        let _ = end_tx.send(id);
                        break;
                    }
                    other => panic!("unexpected BiDi command: {other}"),
                };
                let reply = json!({ "type": "success", "id": id, "result": result });
                peer.send(Message::Text(reply.to_string().into())).await.unwrap();
            }
            let end_id = end_id.expect("peer must receive session.end");
            // Keep the socket open (and session.end unanswered) until the test verifies drop and lock release.
            let _ = finish_rx.await;
            let reply = json!({ "type": "success", "id": end_id, "result": {} });
            peer.send(Message::Text(reply.to_string().into())).await.unwrap();
            let close = tokio::time::timeout(Duration::from_secs(2), peer.next()).await.unwrap();
            assert!(matches!(close, Some(Ok(Message::Close(_)))), "expected close after reply, got {close:?}");
        });

        let client = BiDiClient::connect(&format!("ws://{addr}/session")).await.unwrap();
        let weak_client = Arc::downgrade(&client);
        let transport: Arc<dyn BiDiTransport> = client.clone();
        let transport_id = Arc::as_ptr(&transport).cast::<()>() as usize;
        let info = DriverInfo {
            id: "bidi+ws".into(),
            name: "WebDriver BiDi".into(),
            protocol: "webdriver-bidi".into(),
            transport: "ws".into(),
            browser: "test".into(),
        };
        let driver = crate::BiDiBrowserDriver::new(info, transport).await.unwrap();
        let tab = driver.attach(&TargetId::from("top")).await.unwrap();

        let key_task = {
            let tab = tab.clone();
            tokio::spawn(async move {
                tab.key(KeyEvent {
                    down: true,
                    key: "Enter".into(),
                    code: "Enter".into(),
                    text: String::new(),
                    modifiers: Modifiers::NONE,
                    mac: false,
                })
                .await
            })
        };

        let _perform_id = tokio::time::timeout(Duration::from_secs(2), perform_rx).await.unwrap().unwrap();
        key_task.abort();
        let _ = key_task.await;

        let lock = crate::focus::key_lock_for(transport_id, &FrameId::from("top")).expect("key lock must exist");
        let weak_lock = Arc::downgrade(&lock);
        assert!(lock.try_lock().is_err(), "cancelled performActions must keep the key lock while the client is alive");

        // Drop every external owner without replying to the stalled input.performActions command.
        drop(tab);
        drop(driver);
        drop(client);

        let _end_id = tokio::time::timeout(Duration::from_secs(2), end_rx).await.unwrap().unwrap();
        assert!(weak_client.upgrade().is_none(), "stalled detached waiter must not keep BiDiClient alive");
        let guard = tokio::time::timeout(Duration::from_secs(2), lock.lock())
            .await
            .expect("dropping BiDiClient must wake the detached waiter and release the key lock");
        drop(guard);
        drop(lock);
        assert!(weak_lock.upgrade().is_none(), "key lock must have no remaining strong owners");

        let _ = finish_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
    }
}
