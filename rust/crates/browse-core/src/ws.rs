//! Single-task, unsplit WebSocket actor with bounded outbound and inbound queues.
//!
//! Owning the unsplit `WebSocketStream` inside one task removes `ws.split()`'s `BiLock` and makes a half-dead
//! socket (stalled writer while the reader still receives keepalives) impossible: any write that misses
//! `write_timeout` drops the stream immediately and publishes a terminal `LinkState::Closed`.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::WebSocketStream;
pub use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::Message;
pub use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// Default deadline for flushing one outbound frame onto the underlying stream.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum queued outbound frames before `try_send_*` returns `SendError::Full`.
pub const OUTBOUND_CAPACITY: usize = 256;
/// Maximum queued inbound frames before the actor fails closed with `CloseReason::InboundOverflow`.
pub const INBOUND_CAPACITY: usize = 4096;
/// Fallback maximum queued inbound text bytes when a stream's `WebSocketConfig` leaves `max_message_size` unset.
pub const INBOUND_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Upper bound on flushing a close frame or waiting for the peer's close acknowledgment.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

enum Outbound {
    Text(String),
    Ping,
}

enum Inbound {
    Text(Utf8Bytes),
    Pong,
}

enum Io {
    Outbound(Option<Outbound>),
    Inbound(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>),
}

enum ReplyWait {
    Done,
    PeerClosed,
    Abort,
}

/// Terminal reason a WebSocket actor stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Requested,
    PeerClosed(Option<u16>),
    ReadError,
    WriteError,
    WriteTimeout,
    InboundOverflow,
    TransportGone,
}

/// Lifecycle state of one WebSocket link. `Closed(_)` is strictly terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Open,
    Closed(CloseReason),
}

/// Why a non-blocking outbound send did not enqueue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    Closed,
    Full,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Closed => f.write_str("websocket is closed"),
            SendError::Full => f.write_str("websocket outbound queue is full"),
        }
    }
}

impl std::error::Error for SendError {}

/// Inbound events emitted by [`WsActor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsEvent {
    Text(Utf8Bytes),
    Pong,
    Closed(CloseReason),
}

/// Predicate matching the inbound text frame that completes a [`WsHandle::close_after`] exchange.
pub type ReplyMatcher = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone)]
struct CloseRequest {
    final_frame: Option<(String, Option<ReplyMatcher>)>,
    frame: Option<CloseFrame>,
}

/// Cheaply cloneable handle to a running [`WsActor`].
#[derive(Clone)]
pub struct WsHandle {
    cmd: mpsc::Sender<Outbound>,
    close: watch::Sender<Option<CloseRequest>>,
    state: watch::Receiver<LinkState>,
}

impl WsHandle {
    /// Builds a `CloseFrame` from a numeric status code and UTF-8 reason.
    pub fn close_frame(code: u16, reason: impl Into<String>) -> CloseFrame {
        let reason: String = reason.into();
        CloseFrame { code: CloseCode::from(code), reason: reason.into() }
    }

    pub fn try_send_text(&self, text: String) -> Result<(), SendError> {
        self.try_send(Outbound::Text(text))
    }

    pub fn try_send_ping(&self) -> Result<(), SendError> {
        self.try_send(Outbound::Ping)
    }

    fn try_send(&self, msg: Outbound) -> Result<(), SendError> {
        if self.is_closed() || self.close.borrow().is_some() {
            return Err(SendError::Closed);
        }
        self.cmd.try_send(msg).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => SendError::Full,
            mpsc::error::TrySendError::Closed(_) => SendError::Closed,
        })
    }

    /// Requests an orderly close on a dedicated channel so a full outbound queue can never block it.
    /// The first close request wins (so a later generic close cannot overwrite a specific code).
    pub fn close(&self, frame: Option<CloseFrame>) {
        self.request_close(CloseRequest { final_frame: None, frame });
    }

    /// Sends `text` (within `write_timeout`) immediately before the close frame, bypassing a full queue.
    /// When `await_reply` is `Some`, also waits up to `write_timeout` for an inbound text frame matching it
    /// before initiating the WebSocket close handshake. First close request wins.
    pub fn close_after(&self, text: String, await_reply: Option<ReplyMatcher>, frame: Option<CloseFrame>) {
        self.request_close(CloseRequest { final_frame: Some((text, await_reply)), frame });
    }

    fn request_close(&self, req: CloseRequest) {
        self.close.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(req);
            true
        });
    }

    pub fn state(&self) -> LinkState {
        *self.state.borrow()
    }

    pub fn is_closed(&self) -> bool {
        matches!(self.state(), LinkState::Closed(_))
    }

    /// Resolves immediately if already closed, otherwise waits until the actor enters `LinkState::Closed`.
    pub async fn closed(&self) -> CloseReason {
        let mut rx = self.state.clone();
        loop {
            if let LinkState::Closed(reason) = *rx.borrow_and_update() {
                return reason;
            }
            if rx.changed().await.is_err() {
                return match *rx.borrow() {
                    LinkState::Closed(reason) => reason,
                    LinkState::Open => CloseReason::TransportGone,
                };
            }
        }
    }

    /// Creates a handle paired with a synchronous outbound recorder, for unit tests without a background socket.
    #[cfg(feature = "testing")]
    pub fn mock() -> (Self, MockWs) {
        let (cmd, cmd_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (close, close_rx) = watch::channel(None);
        let (state_tx, state) = watch::channel(LinkState::Open);
        (Self { cmd, close, state }, MockWs { cmd: cmd_rx, close: close_rx, seen_close: false, _state: state_tx })
    }
}

/// Outbound message recorder returned by [`WsHandle::mock`].
#[cfg(feature = "testing")]
pub struct MockWs {
    cmd: mpsc::Receiver<Outbound>,
    close: watch::Receiver<Option<CloseRequest>>,
    seen_close: bool,
    _state: watch::Sender<LinkState>,
}

#[cfg(feature = "testing")]
impl MockWs {
    pub fn try_recv(&mut self) -> Result<String, mpsc::error::TryRecvError> {
        loop {
            match self.cmd.try_recv() {
                Ok(Outbound::Text(text)) => return Ok(text),
                Ok(Outbound::Ping) => continue,
                Err(err) => {
                    if !self.seen_close
                        && let Some(req) = self.close.borrow_and_update().clone()
                    {
                        self.seen_close = true;
                        if let Some((text, _)) = req.final_frame {
                            return Ok(text);
                        }
                    }
                    return Err(err);
                }
            }
        }
    }

    /// Returns `Some(code)` once `close*` has been requested (`code` is `None` for an empty Close frame).
    pub fn close_requested(&self) -> Option<Option<u16>> {
        self.close.borrow().as_ref().map(|req| req.frame.as_ref().map(|f| u16::from(f.code)))
    }
}

struct InboundTx {
    tx: mpsc::Sender<Inbound>,
    max_bytes: usize,
    queued_bytes: Arc<AtomicUsize>,
}

impl InboundTx {
    fn push(&self, item: Inbound) -> Result<(), mpsc::error::TrySendError<()>> {
        let len = match &item {
            Inbound::Text(text) => text.len(),
            Inbound::Pong => 0,
        };
        let permit = self.tx.try_reserve()?;
        if len > 0 && self.queued_bytes.load(Ordering::Acquire).saturating_add(len) > self.max_bytes {
            return Err(mpsc::error::TrySendError::Full(()));
        }
        if len > 0 {
            self.queued_bytes.fetch_add(len, Ordering::AcqRel);
        }
        permit.send(item);
        Ok(())
    }
}

/// Bounded inbound event stream paired with a [`WsHandle`].
///
/// Surfaces local/error closes immediately instead of burying them behind queued text frames, while draining
/// any messages that arrived before a peer-initiated close.
pub struct WsEvents {
    rx: mpsc::Receiver<Inbound>,
    queued_bytes: Arc<AtomicUsize>,
    state: watch::Receiver<LinkState>,
    closed_emitted: bool,
}

impl WsEvents {
    fn take_inbound(&self, item: Inbound) -> WsEvent {
        match item {
            Inbound::Text(text) => {
                self.queued_bytes.fetch_sub(text.len(), Ordering::AcqRel);
                WsEvent::Text(text)
            }
            Inbound::Pong => WsEvent::Pong,
        }
    }

    fn current_close(&mut self) -> Option<CloseReason> {
        match *self.state.borrow_and_update() {
            LinkState::Closed(reason) => Some(reason),
            LinkState::Open => None,
        }
    }

    fn emit_closed(&mut self, reason: CloseReason) -> Option<WsEvent> {
        self.closed_emitted = true;
        self.rx.close();
        while let Ok(item) = self.rx.try_recv() {
            let _ = self.take_inbound(item);
        }
        Some(WsEvent::Closed(reason))
    }

    /// After a peer-initiated close, `state_tx.send` happens-after every `events.push`, so a `try_recv`
    /// here sees every frame queued before the close; local/error closes still preempt buffered frames.
    fn close_or_drain(&mut self, reason: CloseReason) -> Option<WsEvent> {
        if matches!(reason, CloseReason::PeerClosed(_))
            && let Ok(item) = self.rx.try_recv()
        {
            return Some(self.take_inbound(item));
        }
        self.emit_closed(reason)
    }

    pub async fn recv(&mut self) -> Option<WsEvent> {
        if self.closed_emitted {
            return None;
        }
        loop {
            if let Some(reason) = self.current_close() {
                return self.close_or_drain(reason);
            }
            if let Ok(item) = self.rx.try_recv() {
                return Some(self.take_inbound(item));
            }
            tokio::select! {
                biased;
                changed = self.state.changed() => {
                    if changed.is_err() {
                        let reason = self.current_close().unwrap_or(CloseReason::TransportGone);
                        return self.close_or_drain(reason);
                    }
                }
                item = self.rx.recv() => match item {
                    Some(item) => return Some(self.take_inbound(item)),
                    None => {
                        let reason = self.current_close().unwrap_or(CloseReason::TransportGone);
                        return self.emit_closed(reason);
                    }
                }
            }
        }
    }
}

/// Entry point for spawning a single-task unsplit WebSocket actor.
pub struct WsActor;

impl WsActor {
    fn inbound_max_bytes<S>(ws: &WebSocketStream<S>) -> usize {
        ws.get_config().max_message_size.unwrap_or(INBOUND_MAX_BYTES)
    }

    /// Spawns one actor owning `ws` and returns its control handle plus its bounded inbound event stream.
    ///
    /// Aligns the queued inbound byte budget with `ws.get_config().max_message_size` (falling back to
    /// [`INBOUND_MAX_BYTES`] when unset) so transports configured for larger frames (such as BiDi) can receive
    /// them without tripping overflow.
    pub fn spawn<S>(ws: WebSocketStream<S>, write_timeout: Duration) -> (WsHandle, WsEvents)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let max_inbound_bytes = Self::inbound_max_bytes(&ws);
        Self::spawn_with_limits(ws, write_timeout, INBOUND_CAPACITY, max_inbound_bytes)
    }

    fn spawn_with_limits<S>(
        ws: WebSocketStream<S>,
        write_timeout: Duration,
        inbound_capacity: usize,
        max_inbound_bytes: usize,
    ) -> (WsHandle, WsEvents)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (close_tx, close_rx) = watch::channel(None);
        let (state_tx, state_rx) = watch::channel(LinkState::Open);
        let (events_tx, events_rx) = mpsc::channel(inbound_capacity);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let inbound_tx = InboundTx { tx: events_tx, max_bytes: max_inbound_bytes, queued_bytes: queued_bytes.clone() };
        let events = WsEvents { rx: events_rx, queued_bytes, state: state_rx.clone(), closed_emitted: false };
        tokio::spawn(run_actor(ws, write_timeout, cmd_rx, close_rx, state_tx, inbound_tx));
        (WsHandle { cmd: cmd_tx, close: close_tx, state: state_rx }, events)
    }
}

async fn run_actor<S>(
    mut ws: WebSocketStream<S>,
    write_timeout: Duration,
    mut cmd_rx: mpsc::Receiver<Outbound>,
    mut close_rx: watch::Receiver<Option<CloseRequest>>,
    state_tx: watch::Sender<LinkState>,
    events: InboundTx,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let reason = loop {
        tokio::select! {
            biased;
            _ = close_rx.changed() => {
                break close_or_gone(&mut ws, &mut close_rx, write_timeout).await;
            }
            _ = events.tx.closed() => {
                break close_or_gone(&mut ws, &mut close_rx, write_timeout).await;
            }
            io = async {
                tokio::select! {
                    outbound = cmd_rx.recv() => Io::Outbound(outbound),
                    next = ws.next() => Io::Inbound(next),
                }
            } => match io {
                Io::Outbound(Some(outbound)) => {
                    let msg = match outbound {
                        Outbound::Text(text) => Message::Text(text.into()),
                        Outbound::Ping => Message::Ping(Vec::new().into()),
                    };
                    match tokio::time::timeout(write_timeout, ws.send(msg)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => break CloseReason::WriteError,
                        Err(_) => break CloseReason::WriteTimeout,
                    }
                }
                Io::Outbound(None) => {
                    break close_or_gone(&mut ws, &mut close_rx, write_timeout).await;
                }
                Io::Inbound(Some(Ok(msg @ (Message::Text(_) | Message::Pong(_))))) => {
                    let item = match msg {
                        Message::Text(text) => Inbound::Text(text),
                        Message::Pong(_) => Inbound::Pong,
                        _ => unreachable!(),
                    };
                    match events.push(item) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(())) => break CloseReason::InboundOverflow,
                        Err(mpsc::error::TrySendError::Closed(())) => {
                            break close_or_gone(&mut ws, &mut close_rx, write_timeout).await;
                        }
                    }
                }
                Io::Inbound(Some(Ok(Message::Ping(_)))) => {
                    // tokio-tungstenite auto-queues the pong; flush so it is not stalled when outbound is idle.
                    match tokio::time::timeout(write_timeout, ws.flush()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => break CloseReason::WriteError,
                        Err(_) => break CloseReason::WriteTimeout,
                    }
                }
                Io::Inbound(Some(Ok(Message::Close(frame)))) => {
                    let code = frame.map(|f| u16::from(f.code));
                    // Flush tungstenite's auto-queued Close acknowledgment before dropping the socket.
                    let _ = tokio::time::timeout(write_timeout.min(CLOSE_TIMEOUT), ws.flush()).await;
                    break CloseReason::PeerClosed(code);
                }
                Io::Inbound(Some(Ok(Message::Binary(_) | Message::Frame(_)))) => {}
                Io::Inbound(Some(Err(_))) => break CloseReason::ReadError,
                Io::Inbound(None) => break CloseReason::PeerClosed(None),
            }
        }
    };
    let _ = state_tx.send(LinkState::Closed(reason));
    cmd_rx.close();
    drop(events);
    drop(ws);
}

async fn close_or_gone<S>(
    ws: &mut WebSocketStream<S>,
    close_rx: &mut watch::Receiver<Option<CloseRequest>>,
    write_timeout: Duration,
) -> CloseReason
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let req = close_rx.borrow_and_update().clone();
    if let Some(req) = req {
        flush_close(ws, req, write_timeout).await;
        CloseReason::Requested
    } else {
        CloseReason::TransportGone
    }
}

async fn flush_close<S>(ws: &mut WebSocketStream<S>, req: CloseRequest, write_timeout: Duration)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let close_timeout = write_timeout.min(CLOSE_TIMEOUT);
    if let Some((text, await_reply)) = req.final_frame {
        if !matches!(tokio::time::timeout(write_timeout, ws.send(Message::Text(text.into()))).await, Ok(Ok(()))) {
            return;
        }
        if let Some(is_reply) = await_reply {
            let waited = tokio::time::timeout(write_timeout, async {
                loop {
                    match ws.next().await {
                        Some(Ok(Message::Text(text))) if is_reply(text.as_str()) => return ReplyWait::Done,
                        Some(Ok(Message::Ping(_))) => {
                            if ws.flush().await.is_err() {
                                return ReplyWait::Abort;
                            }
                        }
                        Some(Ok(Message::Close(_))) => return ReplyWait::PeerClosed,
                        None | Some(Err(_)) => return ReplyWait::Abort,
                        Some(Ok(_)) => {}
                    }
                }
            })
            .await;
            match waited {
                Ok(ReplyWait::Done) | Err(_) => {}
                Ok(ReplyWait::PeerClosed) => {
                    let _ = tokio::time::timeout(close_timeout, ws.flush()).await;
                    return;
                }
                Ok(ReplyWait::Abort) => return,
            }
        }
    }
    if !matches!(tokio::time::timeout(close_timeout, ws.close(req.frame)).await, Ok(Ok(()))) {
        return;
    }
    // Wait boundedly for the peer's Close acknowledgment so TCP finishes cleanly instead of resetting.
    let _ = tokio::time::timeout(close_timeout, async {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    async fn ws_pair(buf: usize, write_timeout: Duration) -> (WsHandle, WsEvents, WebSocketStream<DuplexStream>) {
        let (server, client) = tokio::io::duplex(buf);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let client_ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (handle, events) = WsActor::spawn(server_ws, write_timeout);
        (handle, events, client_ws)
    }

    #[tokio::test]
    async fn stalled_send_closes_with_write_timeout() {
        let (handle, mut events, _peer) = ws_pair(64, Duration::from_millis(50)).await;
        handle.try_send_text("x".repeat(4096)).unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(2), handle.closed()).await.unwrap();
        assert_eq!(reason, CloseReason::WriteTimeout);
        assert_eq!(handle.state(), LinkState::Closed(CloseReason::WriteTimeout));
        assert!(handle.is_closed());
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv()).await.unwrap();
        assert_eq!(event, Some(WsEvent::Closed(CloseReason::WriteTimeout)));
    }

    #[tokio::test]
    async fn overflow_returns_full_and_close_preempts_queue() {
        let (handle, _events, mut peer) = ws_pair(4096, Duration::from_millis(200)).await;
        for _ in 0..OUTBOUND_CAPACITY {
            assert_eq!(handle.try_send_text(String::from("hi")), Ok(()));
        }
        assert_eq!(handle.try_send_text(String::from("overflow")), Err(SendError::Full));
        handle.close(Some(WsHandle::close_frame(1000, "full")));
        handle.close(Some(WsHandle::close_frame(4009, "ignored")));
        match tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1000);
                assert_eq!(frame.reason.as_str(), "full");
            }
            other => panic!("expected close frame, got {other:?}"),
        }
        drop(peer);
        let reason = tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap();
        assert_eq!(reason, CloseReason::Requested);
    }

    #[tokio::test]
    async fn close_after_flushes_before_closing_even_if_receiver_dropped() {
        let (handle, events, mut peer) = ws_pair(4096, Duration::from_secs(1)).await;
        let payload = "reload";
        handle.close_after(String::from(payload), None, Some(WsHandle::close_frame(4002, "reload")));
        drop(events);
        drop(handle);
        match tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap() {
            Some(Ok(Message::Text(text))) => assert_eq!(text.as_str(), payload),
            other => panic!("expected final text, got {other:?}"),
        }
        match tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 4002);
                assert_eq!(frame.reason.as_str(), "reload");
            }
            other => panic!("expected close frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn close_after_waits_for_matching_reply_and_bounds_timeout() {
        let (handle, events, mut peer) = ws_pair(4096, Duration::from_secs(1)).await;
        let end = "bye:7";
        let is_ack_7: ReplyMatcher = Arc::new(|text: &str| text == "ack:7");
        handle.close_after(String::from(end), Some(is_ack_7), Some(WsHandle::close_frame(1000, "bye")));
        drop(events);
        drop(handle);
        match tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap() {
            Some(Ok(Message::Text(text))) => assert_eq!(text.as_str(), end),
            other => panic!("expected final text, got {other:?}"),
        }
        peer.send(Message::Text(String::from("event:log").into())).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(40), peer.next()).await.is_err(), "Close sent before reply");
        peer.send(Message::Text(String::from("ack:7").into())).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap() {
            Some(Ok(Message::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1000);
                assert_eq!(frame.reason.as_str(), "bye");
            }
            other => panic!("expected close frame after reply, got {other:?}"),
        }

        let (handle, events, mut peer) = ws_pair(4096, Duration::from_millis(60)).await;
        let start = std::time::Instant::now();
        let is_ack_9: ReplyMatcher = Arc::new(|text: &str| text == "ack:9");
        handle.close_after(String::from("bye:9"), Some(is_ack_9), None);
        drop(events);
        drop(handle);
        assert!(matches!(tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap(), Some(Ok(Message::Text(_)))));
        let close = tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap();
        assert!(matches!(close, Some(Ok(Message::Close(_)))), "expected close after timeout, got {close:?}");
        assert!(start.elapsed() >= Duration::from_millis(45), "closed too early: {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn peer_initiated_close_flushes_close_ack() {
        let (handle, mut events, mut peer) = ws_pair(4096, Duration::from_secs(1)).await;
        peer.send(Message::Close(Some(WsHandle::close_frame(1000, "done")))).await.unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(1), peer.next()).await.unwrap();
        assert!(matches!(ack, Some(Ok(Message::Close(_)))), "expected close ack, got {ack:?}");
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap(), CloseReason::PeerClosed(Some(1000)));
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::PeerClosed(Some(1000)))));
    }

    #[tokio::test]
    async fn inbound_overflow_fails_closed_and_preempts_buffered_text() {
        let (server, client) = tokio::io::duplex(4096);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (handle, mut events) = WsActor::spawn_with_limits(server_ws, WRITE_TIMEOUT, 4, 16);
        peer.send(Message::Text(String::from("1234567890").into())).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), events.recv()).await.unwrap(), Some(WsEvent::Text(Utf8Bytes::from_static("1234567890"))));
        // Consuming freed the 10-byte budget; two unconsumed 10-byte frames exceed 16 bytes.
        peer.send(Message::Text(String::from("1234567890").into())).await.unwrap();
        peer.send(Message::Text(String::from("1234567890").into())).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap(), CloseReason::InboundOverflow);
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::InboundOverflow)));

        let (server, client) = tokio::io::duplex(4096);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let mut peer = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (handle, mut events) = WsActor::spawn_with_limits(server_ws, WRITE_TIMEOUT, 2, 1024);
        for _ in 0..3 {
            peer.send(Message::Text(String::from("a").into())).await.unwrap();
        }
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap(), CloseReason::InboundOverflow);
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::InboundOverflow)));
    }

    #[tokio::test]
    async fn dropping_last_handle_exits_actor_even_when_events_retained() {
        let (handle, mut events, _peer) = ws_pair(4096, Duration::from_secs(1)).await;
        drop(handle);
        let event = tokio::time::timeout(Duration::from_secs(1), events.recv()).await.unwrap();
        assert_eq!(event, Some(WsEvent::Closed(CloseReason::TransportGone)));
        assert_eq!(events.recv().await, None);
    }

    #[tokio::test]
    async fn peer_close_drains_final_reply_queued_before_closure() {
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

        // End-to-end: reply arrives right before peer Close and actor closes before recv() starts.
        let (handle, mut events, mut peer) = ws_pair(4096, Duration::from_secs(1)).await;
        peer.send(Message::Text(Utf8Bytes::from_static("final"))).await.unwrap();
        peer.send(Message::Close(Some(WsHandle::close_frame(1000, "bye")))).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap(), CloseReason::PeerClosed(Some(1000)));
        assert_eq!(events.recv().await, Some(WsEvent::Text(Utf8Bytes::from_static("final"))));
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::PeerClosed(Some(1000)))));
        assert_eq!(events.recv().await, None);

        // Deterministic race: recv() sees an empty queue and parks, then replies + PeerClosed land together.
        for drop_sender in [false, true] {
            let (tx, rx) = mpsc::channel(4);
            let queued_bytes = Arc::new(AtomicUsize::new(0));
            let inbound = InboundTx { tx, max_bytes: 64, queued_bytes: queued_bytes.clone() };
            let (state_tx, state_rx) = watch::channel(LinkState::Open);
            let mut events = WsEvents { rx, queued_bytes: queued_bytes.clone(), state: state_rx, closed_emitted: false };
            {
                let mut fut = pin!(events.recv());
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
                inbound.push(Inbound::Text(Utf8Bytes::from_static("r1"))).unwrap();
                inbound.push(Inbound::Text(Utf8Bytes::from_static("r2"))).unwrap();
                state_tx.send(LinkState::Closed(CloseReason::PeerClosed(Some(1000)))).unwrap();
                if drop_sender {
                    drop(state_tx);
                    drop(inbound);
                }
                assert_eq!(fut.await, Some(WsEvent::Text(Utf8Bytes::from_static("r1"))));
            }
            assert_eq!(events.recv().await, Some(WsEvent::Text(Utf8Bytes::from_static("r2"))));
            assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::PeerClosed(Some(1000)))));
            assert_eq!(events.recv().await, None);
            assert_eq!(queued_bytes.load(Ordering::Acquire), 0);
        }

        // Local/error closes still preempt queued messages and release their byte accounting.
        let (tx, rx) = mpsc::channel(4);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let inbound = InboundTx { tx, max_bytes: 64, queued_bytes: queued_bytes.clone() };
        let (state_tx, state_rx) = watch::channel(LinkState::Open);
        let mut events = WsEvents { rx, queued_bytes: queued_bytes.clone(), state: state_rx, closed_emitted: false };
        inbound.push(Inbound::Text(Utf8Bytes::from_static("stale"))).unwrap();
        state_tx.send(LinkState::Closed(CloseReason::Requested)).unwrap();
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::Requested)));
        assert_eq!(queued_bytes.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn inbound_limit_aligns_with_websocket_config_and_forwards_without_copy() {
        use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

        let (server, _client) = tokio::io::duplex(64);
        let big_cfg = WebSocketConfig::default().max_message_size(Some(1 << 30));
        let big_ws = WebSocketStream::from_raw_socket(server, Role::Server, Some(big_cfg)).await;
        assert_eq!(WsActor::inbound_max_bytes(&big_ws), 1 << 30);

        let (server, _client) = tokio::io::duplex(64);
        let unset_cfg = WebSocketConfig::default().max_message_size(None);
        let unset_ws = WebSocketStream::from_raw_socket(server, Role::Server, Some(unset_cfg)).await;
        assert_eq!(WsActor::inbound_max_bytes(&unset_ws), INBOUND_MAX_BYTES);

        let (server, client) = tokio::io::duplex(4096);
        let small_cfg = WebSocketConfig::default().max_message_size(Some(16)).max_frame_size(Some(16));
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, Some(small_cfg)).await;
        let mut peer = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (handle, mut events) = WsActor::spawn(server_ws, WRITE_TIMEOUT);
        peer.send(Message::Text(Utf8Bytes::from_static("0123456789abcdef"))).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), events.recv()).await.unwrap(), Some(WsEvent::Text(Utf8Bytes::from_static("0123456789abcdef"))));
        peer.send(Message::Text(Utf8Bytes::from_static("0123456789"))).await.unwrap();
        peer.send(Message::Text(Utf8Bytes::from_static("0123456789"))).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), handle.closed()).await.unwrap(), CloseReason::InboundOverflow);
        assert_eq!(events.recv().await, Some(WsEvent::Closed(CloseReason::InboundOverflow)));

        let (tx, rx) = mpsc::channel(2);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let inbound = InboundTx { tx, max_bytes: 16, queued_bytes: queued_bytes.clone() };
        let (_state_tx, state_rx) = watch::channel(LinkState::Open);
        let mut events = WsEvents { rx, queued_bytes: queued_bytes.clone(), state: state_rx, closed_emitted: false };
        let payload = Utf8Bytes::from(String::from("zero-copy"));
        let ptr = payload.as_ptr();
        inbound.push(Inbound::Text(payload)).unwrap();
        match events.recv().await {
            Some(WsEvent::Text(received)) => assert_eq!(received.as_ptr(), ptr),
            other => panic!("expected text, got {other:?}"),
        }
        assert_eq!(inbound.push(Inbound::Text(Utf8Bytes::from("x".repeat(17)))), Err(mpsc::error::TrySendError::Full(())));
        assert_eq!(queued_bytes.load(Ordering::Acquire), 0);
    }
}