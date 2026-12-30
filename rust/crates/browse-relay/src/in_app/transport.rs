//! One host connection: calls and their replies, each target's life, and whether the host still answers.
//! Its lock is a leaf: the relay's state lock may be held while taking it, never the reverse.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use browse_cdp::CdpEvent;
use browse_core::ws::{SendError, WsEvent, WsEvents, WsHandle};
use browse_core::{BrowserEvent, SessionId, TabOptions, TargetId};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::cdp;
use super::wire::{Event, InboundFrame, Reply, Rpc, RpcError, SessionSync, opened};
use crate::relay::PaneId;
use crate::rlog;

pub(super) const RPC_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_INFLIGHT_OPENS: usize = 64;
const EARLY_CLOSED_CAP: usize = 256;
/// A host that leaves an abandoned open unanswered this long is dropped.
const CANCELLED_OPEN_LIMIT: Duration = Duration::from_secs(120);
const INTERNAL_ERROR: u16 = 1011;
const SATURATED: &str = "failed to enqueue cleanup on a saturated transport";

type Opened = Result<TargetId, RpcError>;

enum PendingRpc {
    Normal(oneshot::Sender<Reply>),
    /// Kept until its reply, the end of the connection or its pane's detach, even once nobody waits, so a late
    /// target can be closed.
    Open { pane: PaneId, tx: oneshot::Sender<Opened>, cancelled_at: Option<Instant> },
}

enum TargetSlot {
    Pending { pane: PaneId, events: broadcast::Sender<CdpEvent> },
    Attached { pane: PaneId, events: broadcast::Sender<CdpEvent> },
}

impl TargetSlot {
    fn get(&self) -> (PaneId, &broadcast::Sender<CdpEvent>) {
        match self {
            Self::Pending { pane, events } | Self::Attached { pane, events } => (*pane, events),
        }
    }
}

/// One pane's share of the connection, kept after revocation until its cleanup is done.
pub(super) struct PaneLink {
    pub events: broadcast::Sender<BrowserEvent>,
    pub revoked: Arc<AtomicBool>,
    pub fallback: Option<SessionId>,
}

/// Where session updates go.
enum Phase {
    /// Not installed yet. Each update is a full snapshot, so only the last one received matters.
    Handshaking(SessionSync),
    Live,
    Closed,
}

struct Inner {
    phase: Phase,
    pending: HashMap<u64, PendingRpc>,
    targets: HashMap<TargetId, TargetSlot>,
    panes: HashMap<PaneId, PaneLink>,
    /// Targets that closed before the reply naming them arrived.
    early_closed: VecDeque<TargetId>,
    /// Cleanup frames waiting to retry after a full queue, keyed by target so a close or reuse cancels them.
    pending_closes: HashMap<TargetId, (PaneId, u64)>,
}

impl Inner {
    fn live_pane(&self, pane: PaneId) -> Option<&PaneLink> {
        self.panes.get(&pane).filter(|link| !link.revoked.load(Ordering::SeqCst))
    }

    fn owner(&self, target: &TargetId) -> Option<PaneId> {
        self.targets.get(target).map(|slot| slot.get().0)
    }

    fn insert(&mut self, pane: PaneId, target: TargetId) {
        self.pending_closes.remove(&target);
        self.targets.insert(target, TargetSlot::Pending { pane, events: broadcast::channel(1024).0 });
    }

    fn end(&mut self, target: &TargetId, reason: &str) -> Option<PaneId> {
        let slot = self.targets.remove(target)?;
        let (pane, events) = slot.get();
        emit(events, cdp::detached(reason));
        if let Some(link) = self.live_pane(pane) {
            emit(&link.events, BrowserEvent::TabClosed { target: target.clone() });
        }
        Some(pane)
    }

    fn opens(&self) -> usize {
        self.pending.values().filter(|rpc| matches!(rpc, PendingRpc::Open { .. })).count()
    }

    /// Settles an open. The second value is a target now open that nobody will use.
    fn settle(&mut self, pane: PaneId, reply: Reply, wanted: bool) -> (Opened, Option<TargetId>) {
        let target = match opened(reply) {
            Ok(target) => target,
            Err(error) => return (Err(error), None),
        };
        if let Some(at) = self.early_closed.iter().position(|closed| *closed == target) {
            self.early_closed.remove(at);
            (Err(RpcError::closed()), None)
        } else if self.targets.contains_key(&target) {
            (Err(RpcError::protocol("The in-app browser named a tab it had already opened")), None)
        } else if !wanted || self.live_pane(pane).is_none() {
            (Err(RpcError::closed()), Some(target))
        } else {
            self.insert(pane, target.clone());
            (Ok(target), None)
        }
    }

    fn route(&mut self, event: Event) -> Result<(), &'static str> {
        match event {
            Event::Sessions(_) => {}
            Event::Cdp { target, event } => {
                if let Some((pane, events)) = self.targets.get(&target).map(TargetSlot::get)
                    && self.live_pane(pane).is_some()
                {
                    emit(events, cdp::normalize(event));
                }
            }
            Event::Opened { target, opener, url } => {
                if self.targets.contains_key(&target) {
                    return Err("popup names an open tab");
                }
                let pane = self.owner(&opener).ok_or("popup of an unknown tab")?;
                let link = self.live_pane(pane).ok_or("popup in a closed session")?;
                emit(&link.events, BrowserEvent::TabOpened { target: target.clone(), opener: Some(opener), url, lent: false });
                self.insert(pane, target);
            }
            Event::Crashed(target) => {
                if let Some(slot) = self.targets.get(&target) {
                    emit(slot.get().1, cdp::crashed());
                }
            }
            Event::Closed(target) => {
                let was_closing = self.pending_closes.remove(&target).is_some();
                if self.end(&target, "target_closed").is_none() && !was_closing && self.opens() > 0 && !self.early_closed.contains(&target) {
                    if self.early_closed.len() >= EARLY_CLOSED_CAP {
                        self.early_closed.pop_front();
                    }
                    self.early_closed.push_back(target);
                }
            }
            // This protocol never attaches a detached tab again.
            Event::Detached(target) => {
                self.pending_closes.remove(&target);
                self.end(&target, "detached");
            },
        }
        Ok(())
    }
}

fn emit<T>(events: &broadcast::Sender<T>, event: T) {
    let _ = events.send(event);
}

pub(super) struct Transport {
    ws: WsHandle,
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    pong_seq: watch::Sender<u64>,
    inbound_seq: watch::Sender<u64>,
    closed: watch::Sender<bool>,
}

impl Transport {
    pub(super) fn new(ws: WsHandle, initial: SessionSync) -> Arc<Self> {
        let inner = Inner { phase: Phase::Handshaking(initial), pending: HashMap::new(), targets: HashMap::new(), panes: HashMap::new(), early_closed: VecDeque::new(), pending_closes: HashMap::new() };
        let (pong_seq, inbound_seq, closed) = (watch::channel(0).0, watch::channel(0).0, watch::channel(false).0);
        Arc::new(Self { ws, inner: Mutex::new(inner), next_id: AtomicU64::new(1), pong_seq, inbound_seq, closed })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) async fn wait_closed(&self) {
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }

    /// Handles frames until the connection ends; `sync` applies session updates after `go_live`.
    pub(super) async fn read(self: &Arc<Self>, mut events: WsEvents, sync: impl Fn(SessionSync)) {
        loop {
            let text = match events.recv().await {
                Some(WsEvent::Text(text)) => {
                    self.inbound_seq.send_modify(|seq| *seq += 1);
                    text
                }
                Some(WsEvent::Pong) => {
                    self.inbound_seq.send_modify(|seq| *seq += 1);
                    self.pong_seq.send_modify(|seq| *seq += 1);
                    continue;
                }
                Some(WsEvent::Closed(_)) | None => return self.mark_closed(),
            };
            let handled = match InboundFrame::decode(&text) {
                Ok(InboundFrame::Reply { id, reply }) => {
                    self.answer(id, reply);
                    Ok(())
                }
                Ok(InboundFrame::Event(Event::Sessions(update))) => {
                    let mut inner = self.lock();
                    match &mut inner.phase {
                        Phase::Handshaking(latest) => *latest = update,
                        Phase::Live => {
                            drop(inner);
                            sync(update);
                        }
                        Phase::Closed => {}
                    }
                    Ok(())
                }
                Ok(InboundFrame::Event(event)) => self.lock().route(event).map_err(String::from),
                Err(reason) => Err(reason),
            };
            if let Err(reason) = handled {
                rlog!("in_app.frame_rejected", reason = reason.chars().take(200).collect::<String>());
            }
        }
    }

    /// Ends the handshake by sending `ready`, and hands over the latest sessions. Nothing changes on failure.
    pub(super) fn go_live(&self, ready: String) -> Option<SessionSync> {
        let mut inner = self.lock();
        if !matches!(inner.phase, Phase::Handshaking(_)) {
            return None;
        }
        self.ws.try_send_text(ready).ok()?;
        match std::mem::replace(&mut inner.phase, Phase::Live) {
            Phase::Handshaking(latest) => Some(latest),
            Phase::Live | Phase::Closed => None,
        }
    }

    /// Whether the host answers a ping within `limit`. While the outbound queue is full, any frame from it counts.
    pub(super) async fn probe(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let (mut pongs, mut frames) = (self.pong_seq.subscribe(), self.inbound_seq.subscribe());
        let attempt = async {
            loop {
                match self.ws.try_send_ping() {
                    Ok(()) => return pongs.changed().await.is_ok(),
                    Err(SendError::Closed) => return false,
                    Err(SendError::Full) => {
                        if let Ok(seen) = timeout(Duration::from_millis(50), frames.changed()).await {
                            return seen.is_ok();
                        }
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = self.wait_closed() => false,
            _ = self.ws.closed() => false,
            alive = timeout_at(deadline, attempt) => alive.unwrap_or(false),
        }
    }

    fn answer(self: &Arc<Self>, id: u64, reply: Reply) {
        let mut inner = self.lock();
        let orphan = match inner.pending.remove(&id) {
            Some(PendingRpc::Normal(tx)) => {
                let _ = tx.send(reply);
                None
            }
            Some(PendingRpc::Open { pane, tx, cancelled_at }) => {
                let (result, orphan) = inner.settle(pane, reply, cancelled_at.is_none());
                if inner.opens() == 0 {
                    inner.early_closed.clear();
                }
                let unclaimed = tx.send(result).err().and_then(Result::ok);
                if let Some(target) = &unclaimed {
                    inner.end(target, "target_closed");
                }
                unclaimed.or(orphan).and_then(|target| {
                    let rpc = Rpc::Close(target.clone());
                    self.enqueue_cleanup(&mut inner, pane, target, &rpc).map(|retry| (pane, retry))
                })
            }
            // A late answer, or one to a call nobody waits on.
            None => None,
        };
        drop(inner);
        if let Some((pane, (target, token, frame))) = orphan {
            self.retry_cleanup(pane, target, token, frame);
        }
    }

    fn send(&self, inner: &mut Inner, rpc: &Rpc<'_>, waiter: PendingRpc) -> Result<u64, RpcError> {
        if !matches!(inner.phase, Phase::Live) {
            return Err(RpcError::disconnected(false));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.ws.try_send_text(rpc.encode(id)).map_err(|error| match error {
            SendError::Closed => RpcError::disconnected(false),
            SendError::Full => RpcError::overloaded("Too many commands are waiting for the in-app browser"),
        })?;
        inner.pending.insert(id, waiter);
        Ok(id)
    }

    pub(super) async fn open(self: &Arc<Self>, pane: PaneId, session: &SessionId, options: &TabOptions, limit: Duration) -> Opened {
        let (tx, rx) = oneshot::channel();
        let id = {
            let mut inner = self.lock();
            inner.live_pane(pane).ok_or_else(|| RpcError::disconnected(false))?;
            if inner.opens() >= MAX_INFLIGHT_OPENS {
                return Err(RpcError::overloaded("Too many in-app tabs are opening at once"));
            }
            self.send(&mut inner, &Rpc::Open { session, options }, PendingRpc::Open { pane, tx, cancelled_at: None })?
        };
        let mut guard = OpenGuard { transport: self, pane, id, waiting: Some(rx) };
        let answer = timeout(limit, guard.waiting.as_mut().expect("armed above")).await.map_err(|_| RpcError::timeout("tabs.open", limit))?;
        guard.waiting = None;
        answer.unwrap_or_else(|_| Err(RpcError::disconnected(false)))
    }

    pub(super) async fn call(&self, pane: PaneId, target: &TargetId, rpc: Rpc<'_>, limit: Duration) -> Reply {
        let (tx, rx) = oneshot::channel();
        let _guard = {
            let mut inner = self.lock();
            // Cleaning up a target outlives its pane.
            if !matches!(rpc, Rpc::Close(_) | Rpc::Release(_)) {
                inner.live_pane(pane).ok_or_else(|| RpcError::disconnected(false))?;
            }
            if inner.owner(target) != Some(pane) {
                return Err(RpcError::closed());
            }
            CallGuard(self, self.send(&mut inner, &rpc, PendingRpc::Normal(tx))?)
        };
        let answer = timeout(limit, rx).await.map_err(|_| RpcError::timeout(rpc.method(), limit))?;
        answer.unwrap_or_else(|_| Err(RpcError::disconnected(true)))
    }

    /// Ends one of `pane`'s targets, or all of them, here at once and tells the host without waiting.
    pub(super) fn discard(self: &Arc<Self>, pane: PaneId, which: Option<&TargetId>, rpc: fn(TargetId) -> Rpc<'static>) {
        let mut inner = self.lock();
        let mine = |(target, slot): &(&TargetId, &TargetSlot)| slot.get().0 == pane && which.is_none_or(|w| w == *target);
        let gone: Vec<TargetId> = inner.targets.iter().filter(mine).map(|(target, _)| target.clone()).collect();
        let mut retries = Vec::new();
        for target in gone {
            inner.end(&target, "target_closed");
            let call = rpc(target.clone());
            if let Some(retry) = self.enqueue_cleanup(&mut inner, pane, target, &call) {
                retries.push(retry);
            }
        }
        drop(inner);
        for (target, token, frame) in retries {
            self.retry_cleanup(pane, target, token, frame);
        }
    }

    fn expire_later(self: &Arc<Self>, id: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let (transport, mut closed) = (Arc::downgrade(self), self.closed.subscribe());
        runtime.spawn(async move {
            if timeout(CANCELLED_OPEN_LIMIT, closed.wait_for(|closed| *closed)).await.is_ok() {
                return;
            }
            let Some(transport) = transport.upgrade() else { return };
            let unanswered = matches!(transport.lock().pending.get(&id), Some(PendingRpc::Open { cancelled_at: Some(_), .. }));
            if unanswered {
                transport.close(INTERNAL_ERROR, "an abandoned tabs.open went unanswered");
            }
        });
    }

    /// Enqueues target cleanup under `inner` so a concurrent close or ID reuse cannot slip between removing the slot
    /// and sending the frame. Returns the retry tuple only when the outbound queue is full.
    fn enqueue_cleanup(&self, inner: &mut Inner, pane: PaneId, target: TargetId, rpc: &Rpc<'_>) -> Option<(TargetId, u64, String)> {
        if matches!(inner.phase, Phase::Closed) {
            return None;
        }
        let token = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = rpc.encode(token);
        if self.ws.try_send_text(frame.clone()) != Err(SendError::Full) {
            return None;
        }
        inner.pending_closes.insert(target.clone(), (pane, token));
        Some((target, token, frame))
    }

    /// Retries cleanup that hit a full queue unless the host already closed/reused the target or the pane detached.
    /// If the queue stays full, closes the connection and every tab with it.
    fn retry_cleanup(self: &Arc<Self>, pane: PaneId, target: TargetId, token: u64, frame: String) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return self.close(INTERNAL_ERROR, SATURATED);
        };
        let transport = self.clone();
        runtime.spawn(async move {
            for ms in [50, 100, 150] {
                sleep(Duration::from_millis(ms)).await;
                let mut inner = transport.lock();
                if inner.pending_closes.get(&target) != Some(&(pane, token)) {
                    return;
                }
                if transport.ws.try_send_text(frame.clone()) != Err(SendError::Full) {
                    inner.pending_closes.remove(&target);
                    return;
                }
            }
            let still_needed = {
                let mut inner = transport.lock();
                let current = inner.pending_closes.get(&target) == Some(&(pane, token));
                if current {
                    inner.pending_closes.remove(&target);
                }
                current
            };
            if still_needed {
                transport.close(INTERNAL_ERROR, SATURATED);
            }
        });
    }

    pub(super) fn with_panes<T>(&self, f: impl FnOnce(&mut HashMap<PaneId, PaneLink>) -> T) -> T {
        f(&mut self.lock().panes)
    }

    pub(super) fn owns(&self, pane: PaneId, target: &TargetId) -> bool {
        self.lock().owner(target) == Some(pane)
    }

    /// Ends `target` here alone, unless it is no longer `pane`'s.
    pub(super) fn forget(&self, pane: PaneId, target: &TargetId) {
        let mut inner = self.lock();
        if inner.owner(target) == Some(pane) {
            inner.end(target, "target_closed");
        }
    }

    /// Ends `pane`, its targets and its unfinished opens here alone, telling the host nothing.
    pub(super) fn detach(&self, pane: PaneId) {
        let mut inner = self.lock();
        // Publish revocation under `inner` so a concurrent reply cannot see a revoked pane before its opens are dropped.
        if let Some(link) = inner.panes.remove(&pane) {
            link.revoked.store(true, Ordering::SeqCst);
        }
        inner.pending_closes.retain(|_, (owner, _)| *owner != pane);
        let opens: Vec<u64> = inner.pending.iter().filter(|(_, rpc)| matches!(rpc, PendingRpc::Open { pane: owner, .. } if *owner == pane)).map(|(id, _)| *id).collect();
        for id in opens {
            if let Some(PendingRpc::Open { tx, .. }) = inner.pending.remove(&id) {
                let _ = tx.send(Err(RpcError::closed()));
            }
        }
        if inner.opens() == 0 {
            inner.early_closed.clear();
        }
        let gone: Vec<TargetId> = inner.targets.iter().filter(|(_, slot)| slot.get().0 == pane).map(|(target, _)| target.clone()).collect();
        for target in gone {
            inner.end(&target, "target_closed");
        }
    }

    pub(super) fn attach(&self, pane: PaneId, target: &TargetId) -> Result<broadcast::WeakSender<CdpEvent>, RpcError> {
        let mut inner = self.lock();
        match inner.targets.get_mut(target) {
            Some(slot @ TargetSlot::Pending { .. }) if slot.get().0 == pane => {
                let events = slot.get().1.clone();
                *slot = TargetSlot::Attached { pane, events: events.clone() };
                Ok(events.downgrade())
            }
            Some(TargetSlot::Attached { pane: owner, .. }) if *owner == pane => Err(RpcError::protocol("That in-app tab is already attached")),
            _ => Err(RpcError::closed()),
        }
    }

    pub(super) fn close(&self, code: u16, reason: &str) {
        self.ws.close(Some(WsHandle::close_frame(code, reason)));
        self.mark_closed();
    }

    pub(super) async fn shutdown(&self, limit: Duration) {
        self.close(1000, "relay closed");
        let _ = timeout(limit, self.ws.closed()).await;
    }

    fn mark_closed(&self) {
        let mut inner = self.lock();
        inner.phase = Phase::Closed;
        inner.panes.drain().for_each(|(_, link)| emit(&link.events, BrowserEvent::Disconnected));
        inner.targets.drain().for_each(|(_, slot)| emit(slot.get().1, cdp::detached("disconnected")));
        // Dropped senders tell their waiters the connection is gone.
        inner.pending.clear();
        inner.pending_closes.clear();
        self.closed.send_replace(true);
    }
}

struct CallGuard<'a>(&'a Transport, u64);

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().pending.remove(&self.1);
    }
}

/// Abandons an unfinished open. Either its reply landed and is found here, or the reader finds this receiver closed
/// and cleans up; exactly one side closes the target.
struct OpenGuard<'a> {
    transport: &'a Arc<Transport>,
    pane: PaneId,
    id: u64,
    waiting: Option<oneshot::Receiver<Opened>>,
}

impl Drop for OpenGuard<'_> {
    fn drop(&mut self) {
        let Some(mut rx) = self.waiting.take() else { return };
        if let Some(PendingRpc::Open { cancelled_at, .. }) = self.transport.lock().pending.get_mut(&self.id) {
            *cancelled_at = Some(Instant::now());
            self.transport.expire_later(self.id);
        }
        rx.close();
        if let Ok(Ok(target)) = rx.try_recv() {
            // Nothing to close once the target ended, was detached or went to another pane.
            self.transport.discard(self.pane, Some(&target), Rpc::Close);
        }
    }
}

/// Lets tests reach interleavings of one open that its public calls can't arrange.
#[cfg(test)]
impl Transport {
    pub(super) fn targets(&self) -> usize {
        self.lock().targets.keys().filter(|t| t.as_str() != "probe").count()
    }

    /// Events sent to the target "probe", which no relay pane owns: one arriving means earlier frames were handled.
    pub(super) fn probe_target(&self) -> broadcast::Receiver<CdpEvent> {
        let (mut inner, pane, target) = (self.lock(), PaneId(std::num::NonZeroU32::MAX), TargetId::from("probe"));
        inner.panes.entry(pane).or_insert_with(|| PaneLink { events: broadcast::channel(1).0, revoked: Default::default(), fallback: None });
        if !inner.targets.contains_key(&target) {
            inner.insert(pane, target.clone());
        }
        inner.targets[&target].get().1.subscribe()
    }

    /// Answers the waiting open with `target` after its receiver closed, the way `tx.send` loses to `rx.close`.
    pub(super) fn answer_closed_receiver(self: &Arc<Self>, target: &str) {
        let (tx, mut rx) = oneshot::channel();
        let id = {
            let mut inner = self.lock();
            let (id, pane) = inner.pending.iter().find_map(|(id, rpc)| if let PendingRpc::Open { pane, .. } = rpc { Some((*id, *pane)) } else { None }).expect("an open waits");
            inner.pending.insert(id, PendingRpc::Open { pane, tx, cancelled_at: None });
            id
        };
        rx.close();
        self.answer(id, Ok(serde_json::json!({ "targetId": target })));
        assert!(rx.try_recv().is_err());
    }
}
