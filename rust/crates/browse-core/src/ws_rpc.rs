//! Minimal pending-request RPC table over [`WsHandle`], shared by WebSocket-backed browser drivers.
//!
//! Handles monotonic request-ID allocation, bounded cancellation tracking (for late replies to
//! side-effecting calls such as `tabs.open`), send/timeout wrapping, and idempotent close/drain so
//! callers keep full control over their own wire framing and close-notification ordering.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::ws::{SendError, WsHandle};

/// Outcome of one [`WsRpc::call`] invocation.
pub enum RpcOutcome<E> {
    Reply(Result<Value, E>),
    Closed { interrupted: bool },
    Overloaded,
    Timeout,
}

/// What an inbound response ID matched in [`WsRpc::take_reply`].
pub enum ReplySlot<E> {
    Waiter(oneshot::Sender<Result<Value, E>>),
    /// A request started with `track_cancel = true` that was dropped or timed out after being sent.
    Cancelled,
    Unknown,
}

struct Pending<E> {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value, E>>>,
    cancelled: VecDeque<u64>,
}

struct CallGuard<'a, E> {
    rpc: &'a WsRpc<E>,
    id: u64,
    armed: bool,
    sent: bool,
    track_cancel: bool,
}

impl<E> Drop for CallGuard<'_, E> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self.rpc.pending.lock().unwrap_or_else(|p| p.into_inner());
        st.map.remove(&self.id);
        if self.sent && self.track_cancel && !st.closed && self.rpc.cancelled_cap > 0 {
            if st.cancelled.len() >= self.rpc.cancelled_cap {
                st.cancelled.pop_front();
            }
            st.cancelled.push_back(self.id);
        }
    }
}

/// Pending-request multiplexer layered on top of a [`WsHandle`].
pub struct WsRpc<E> {
    ws: WsHandle,
    next_id: AtomicU64,
    cancelled_cap: usize,
    pending: Mutex<Pending<E>>,
}

impl<E> WsRpc<E> {
    pub fn new(ws: WsHandle, cancelled_cap: usize) -> Self {
        Self {
            ws,
            next_id: AtomicU64::new(1),
            cancelled_cap,
            pending: Mutex::new(Pending { closed: false, map: HashMap::new(), cancelled: VecDeque::new() }),
        }
    }

    pub fn ws(&self) -> &WsHandle {
        &self.ws
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn pending_len(&self) -> usize {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).map.len()
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed() || self.pending.lock().unwrap_or_else(|p| p.into_inner()).closed
    }

    pub fn try_send_text(&self, text: String) -> Result<(), SendError> {
        if self.is_closed() {
            return Err(SendError::Closed);
        }
        self.ws.try_send_text(text)
    }

    pub fn try_send_json<T: Serialize>(&self, value: &T) -> Result<(), SendError> {
        let text = serde_json::to_string(value).expect("RPC frame serializes to JSON");
        self.try_send_text(text)
    }

    /// Registers a waiter, encodes the frame with the allocated request ID, sends it, and waits up to `timeout`.
    /// When `track_cancel` is true, a call dropped or timed out after enqueueing is remembered so a late reply
    /// resolves to [`ReplySlot::Cancelled`].
    pub async fn call(&self, encode: impl FnOnce(u64) -> String, timeout: Duration, track_cancel: bool) -> RpcOutcome<E> {
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed || self.ws.is_closed() {
                return RpcOutcome::Closed { interrupted: false };
            }
            st.map.insert(id, tx);
        }
        let mut guard = CallGuard { rpc: self, id, armed: true, sent: false, track_cancel };
        if let Err(err) = self.ws.try_send_text(encode(id)) {
            return match err {
                SendError::Closed => RpcOutcome::Closed { interrupted: false },
                SendError::Full => RpcOutcome::Overloaded,
            };
        }
        guard.sent = true;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => {
                guard.armed = false;
                RpcOutcome::Reply(reply)
            }
            Ok(Err(_)) => {
                guard.armed = false;
                RpcOutcome::Closed { interrupted: true }
            }
            Err(_) => RpcOutcome::Timeout,
        }
    }

    /// Removes and returns the waiter (or cancelled-call marker) for an inbound reply `id`.
    pub fn take_reply(&self, id: u64) -> ReplySlot<E> {
        let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(tx) = st.map.remove(&id) {
            return ReplySlot::Waiter(tx);
        }
        if let Some(pos) = st.cancelled.iter().position(|&cid| cid == id) {
            st.cancelled.remove(pos);
            return ReplySlot::Cancelled;
        }
        ReplySlot::Unknown
    }

    /// Marks the table closed once and drains all pending waiters so the caller can notify observers
    /// before failing them. Returns `None` if already closed.
    pub fn close_pending(&self) -> Option<HashMap<u64, oneshot::Sender<Result<Value, E>>>> {
        let mut st = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return None;
        }
        st.closed = true;
        st.cancelled.clear();
        Some(std::mem::take(&mut st.map))
    }

    /// Requests an orderly WebSocket close frame (first close request wins).
    pub fn close_ws(&self, code: u16, reason: &str) {
        self.ws.close(Some(WsHandle::close_frame(code, reason)));
    }
}
