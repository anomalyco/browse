//! One connected browser: its extension's WebSocket and the request/response correlation over it
//! (cli/src/relay/rpc.ts). A timed-out command fails only that command; the socket is closed only when it stops
//! answering WebSocket pings, or the worker stops answering for a minute (then it is asked to reload).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};

use browse_core::ws::{SendError, WsHandle};
use browse_core::{NetQuiet, NetQuietDisarm, WireError};

use crate::protocol::{self, BROWSER_RELOADING, BROWSER_UNRESPONSIVE, CLOSE_HELLO_OR_LIVENESS, NOT_CONNECTED};
use crate::rlog;

/// The longest a `net.quiet` waits: the extension caps it here too.
const NET_QUIET_MAX: Duration = Duration::from_secs(10);
/// How much longer than its own wait the relay gives a `net.quiet` answer to arrive.
const NET_QUIET_SLACK: Duration = Duration::from_secs(2);

/// The extension's `net.quiet` answer; `None` unless the tab was armed.
pub fn net_quiet_answer(answer: &Value) -> Option<NetQuiet> {
    if answer.get("armed").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    Some(NetQuiet {
        quiet: answer.get("quiet").and_then(Value::as_bool).unwrap_or(false),
        inflight: answer.get("inflight").and_then(Value::as_u64).map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX)),
        since_last: Duration::from_millis(answer.get("sinceLastMs").and_then(Value::as_f64).map_or(0, |ms| ms.max(0.0) as u64)),
    })
}

#[derive(Debug, Clone)]
pub struct Timeouts {
    pub command: Duration,
    pub ping: Duration,
    pub debugger: Duration,
    pub await_promise: Duration,
    pub liveness: Duration,
    pub wedged_after: Duration,
}

fn configured(variable: &str, fallback: u64, min: u64, max: u64) -> Duration {
    let value = std::env::var(variable).ok().and_then(|raw| raw.trim().parse::<u64>().ok());
    Duration::from_millis(value.map(|v| v.clamp(min, max)).unwrap_or(fallback))
}

impl Timeouts {
    pub fn from_env() -> Self {
        Self {
            command: configured("OPENCODE_BROWSER_EXTENSION_TIMEOUT_MS", 30_000, 15_000, 300_000),
            ping: configured("OPENCODE_BROWSER_PING_TIMEOUT_MS", 10_000, 1_000, 30_000),
            debugger: Duration::from_secs(60),
            await_promise: Duration::from_secs(300),
            liveness: Duration::from_secs(10),
            wedged_after: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorOrigin {
    /// Returned directly by the extension (e.g. `debugger.attach` refusal before attach).
    Extension,
    /// Classified/synthesized by the relay (e.g. `debugger_on` on an already-attached tab, or local queue full).
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCause {
    TargetClosed,
    TargetCrashed,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    NotConnected(String),
    Timeout { message: String, ms: Option<u64> },
    Wire { message: String, kind: WireError, origin: ErrorOrigin },
    /// The link or target closed. `interrupted` is true when the command was already queued/in flight
    /// and may have executed before the connection dropped.
    Closed { message: String, cause: CloseCause, interrupted: bool },
}

impl RpcError {
    pub fn remote(message: String) -> Self {
        Self::Wire { kind: WireError::Protocol { message: message.clone() }, message, origin: ErrorOrigin::Relay }
    }

    pub fn from_wire(message: &str, err: Option<&Value>) -> Self {
        Self::Wire { message: message.to_string(), kind: WireError::decode(err, message), origin: ErrorOrigin::Extension }
    }

    pub fn protected_ui(message: String, interrupted: bool) -> Self {
        Self::Wire { message, kind: WireError::ProtectedUi { interrupted, ext_id: None }, origin: ErrorOrigin::Relay }
    }

    pub fn unattachable(message: String, interrupted: bool) -> Self {
        Self::Wire { message, kind: WireError::Unattachable { interrupted }, origin: ErrorOrigin::Relay }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RpcError::NotConnected(m)
            | RpcError::Timeout { message: m, .. }
            | RpcError::Wire { message: m, .. }
            | RpcError::Closed { message: m, .. } => f.write_str(m),
        }
    }
}

impl std::error::Error for RpcError {}

pub(crate) struct Pending {
    reply: oneshot::Sender<Result<Value, RpcError>>,
    debugger_tab: Option<i64>,
}

#[derive(Default)]
struct PendingState {
    closed: bool,
    map: HashMap<u64, Pending>,
}

/// Frees the pending slot and the ping count however the call ends, including when its task is aborted mid-await.
struct PendingGuard {
    link: Arc<Link>,
    id: u64,
    ping: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.link.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).map.remove(&self.id);
        if self.ping {
            self.link.pings.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// An RPC already registered in `Link::pending` and queued onto the WebSocket outbound channel via [`Link::enqueue`].
pub(crate) struct EnqueuedCall {
    guard: PendingGuard,
    receive: oneshot::Receiver<Result<Value, RpcError>>,
    limit: Duration,
    replies: u64,
    method: String,
}

impl EnqueuedCall {
    /// Waits for the extension's reply to this already-enqueued command.
    pub(crate) async fn wait(self) -> Result<Value, RpcError> {
        let Self { guard, receive, limit, replies, method } = self;
        let outcome = tokio::time::timeout(limit, receive).await;
        let link = guard.link.clone();
        let ping = guard.ping;
        drop(guard);
        match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Closed { message: "Extension disconnected".into(), cause: CloseCause::Disconnected, interrupted: true }),
            Err(_) => {
                if ping {
                    let since = *link.unanswered_since.lock().unwrap().get_or_insert_with(Instant::now);
                    if since.elapsed() >= link.timeouts.wedged_after {
                        link.unresponsive.store(true, Ordering::SeqCst);
                        link.close_with_final(
                            json!({ "id": 0, "method": "runtime.reload" }).to_string(),
                            CLOSE_HELLO_OR_LIVENESS,
                            "Extension stopped answering commands; asked it to reload",
                        );
                        return Err(RpcError::Timeout { message: BROWSER_RELOADING.into(), ms: None });
                    }
                    if link.replies.load(Ordering::SeqCst) != replies {
                        return Ok(json!({}));
                    }
                    link.unresponsive.store(true, Ordering::SeqCst);
                    return Err(RpcError::Timeout { message: BROWSER_UNRESPONSIVE.into(), ms: None });
                }
                link.probe_liveness();
                let ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
                Err(RpcError::Timeout { message: format!("Extension command timed out after {ms}ms: {method}"), ms: Some(ms) })
            }
        }
    }
}

fn fail_waiters(waiters: Vec<Pending>, reason: &str) {
    for pending in waiters {
        let _ = pending.reply.send(Err(RpcError::Closed { message: reason.to_string(), cause: CloseCause::Disconnected, interrupted: true }));
    }
}

pub struct Link {
    pub key: String,
    pub id: String,
    pub name: String,
    pub generation: u64,
    pub version: Option<String>,
    pub build: Option<String>,
    pub origin: Option<String>,
    pub protocol: protocol::Compatibility,
    pub capabilities: HashSet<String>,
    pub local: bool,
    pub connected_at: u64,
    ws: WsHandle,
    timeouts: Timeouts,
    pending: Mutex<PendingState>,
    next_id: AtomicU64,
    ready: AtomicBool,
    unresponsive: AtomicBool,
    replies: AtomicU64,
    unanswered_since: Mutex<Option<Instant>>,
    pings: AtomicUsize,
    probing: AtomicBool,
    pub pong: Notify,
    pub human_input: Mutex<Option<bool>>,
    /// The Labs features the user turned on in this browser's options page (like "pdf").
    pub labs: Mutex<HashSet<String>>,
    /// The browser's idleMinutes setting pushed in the `settings` event (outer `None` = not pushed yet; inner `None` = never).
    pub idle_ttl: Mutex<Option<Option<Duration>>>,
    pub announced: Mutex<HashSet<i64>>,
    pub announced_agent: Mutex<HashSet<i64>>,
    pub inventory: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Announced tabs still being set up.
    pub inventory_pending: Mutex<HashSet<i64>>,
    /// Announced tabs whose setup failed transiently before `link_ready`, so reconciliation keeps their ownership.
    pub inventory_transient: Mutex<HashSet<i64>>,
    /// Tabs the user took back via `toolbar.clicked` on this link, plus a monotonic per-tab generation so any
    /// attachment started before a take-back is rejected even if the user later lends the tab again.
    take_backs: Mutex<TakeBackState>,
    /// Wakes re-lends waiting for an in-flight `debugger.detach` on this link to finish.
    detach_done: Notify,
}

#[derive(Default)]
struct TakeBackState {
    revoked: HashSet<i64>,
    pending_lend: HashMap<i64, usize>,
    detaching: HashMap<i64, usize>,
    generation: HashMap<i64, u64>,
}

pub struct LinkInfo {
    pub key: String,
    pub id: String,
    pub name: String,
    pub generation: u64,
    pub version: Option<String>,
    pub build: Option<String>,
    pub origin: Option<String>,
    pub protocol: protocol::Compatibility,
    pub capabilities: HashSet<String>,
    pub local: bool,
}

impl Link {
    pub fn new(info: LinkInfo, ws: WsHandle, timeouts: Timeouts) -> Self {
        Self {
            key: info.key,
            id: info.id,
            name: info.name,
            generation: info.generation,
            version: info.version,
            build: info.build,
            origin: info.origin,
            protocol: info.protocol,
            capabilities: info.capabilities,
            local: info.local,
            connected_at: browse_core::time::now_ms(),
            ws,
            timeouts,
            pending: Mutex::new(PendingState::default()),
            next_id: AtomicU64::new(1),
            ready: AtomicBool::new(false),
            unresponsive: AtomicBool::new(false),
            replies: AtomicU64::new(0),
            unanswered_since: Mutex::new(None),
            pings: AtomicUsize::new(0),
            probing: AtomicBool::new(false),
            pong: Notify::new(),
            human_input: Mutex::new(None),
            labs: Mutex::new(HashSet::new()),
            idle_ttl: Mutex::new(None),
            announced: Mutex::new(HashSet::new()),
            announced_agent: Mutex::new(HashSet::new()),
            inventory: Mutex::new(Vec::new()),
            inventory_pending: Mutex::new(HashSet::new()),
            inventory_transient: Mutex::new(HashSet::new()),
            take_backs: Mutex::new(TakeBackState::default()),
            detach_done: Notify::new(),
        }
    }

    /// Current `(revoked, generation)` snapshot for `tab`.
    pub fn take_back_state(&self, tab: i64) -> (bool, u64) {
        let tb = self.take_backs.lock().unwrap();
        (tb.revoked.contains(&tab), tb.generation.get(&tab).copied().unwrap_or(0))
    }

    /// Whether a `toolbar.clicked` user lend is currently in flight (not yet finished) for `tab`.
    pub fn has_pending_lend(&self, tab: i64) -> bool {
        self.take_backs.lock().unwrap().pending_lend.contains_key(&tab)
    }

    /// Marks `tab` taken back and advances its generation, invalidating every in-flight attachment for it.
    pub fn mark_taken_back(&self, tab: i64) -> u64 {
        let mut tb = self.take_backs.lock().unwrap();
        tb.revoked.insert(tab);
        tb.pending_lend.remove(&tab);
        let entry = tb.generation.entry(tab).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Clears `tab`'s taken-back mark, records an in-flight user lend, and returns the current generation.
    pub fn begin_lend(&self, tab: i64) -> u64 {
        let mut tb = self.take_backs.lock().unwrap();
        tb.revoked.remove(&tab);
        let count = tb.pending_lend.entry(tab).or_insert(0);
        *count = count.saturating_add(1);
        tb.generation.get(&tab).copied().unwrap_or(0)
    }

    /// Clears one in-flight user lend started at `generation` once it finishes or is skipped.
    pub fn finish_lend(&self, tab: i64, generation: u64) {
        let mut tb = self.take_backs.lock().unwrap();
        if tb.revoked.contains(&tab) || tb.generation.get(&tab).copied().unwrap_or(0) != generation {
            return;
        }
        let remove = tb.pending_lend.get_mut(&tab).is_some_and(|count| {
            *count = count.saturating_sub(1);
            *count == 0
        });
        if remove {
            tb.pending_lend.remove(&tab);
        }
    }

    /// Atomically verifies `tab` is still revoked at `expected_gen` (when given) and records an in-flight
    /// `debugger.detach` so a concurrent re-lend waits until the detach finishes instead of returning early.
    pub fn begin_detach(&self, tab: i64, expected_gen: Option<u64>) -> bool {
        let mut tb = self.take_backs.lock().unwrap();
        if let Some(g) = expected_gen
            && (!tb.revoked.contains(&tab) || tb.generation.get(&tab).copied().unwrap_or(0) != g)
        {
            return false;
        }
        let count = tb.detaching.entry(tab).or_insert(0);
        *count = count.saturating_add(1);
        true
    }

    /// Clears one in-flight `debugger.detach` for `tab` and wakes any waiting re-lend once none remain.
    pub fn finish_detach(&self, tab: i64) {
        let notify = {
            let mut tb = self.take_backs.lock().unwrap();
            let remove = tb.detaching.get_mut(&tab).is_some_and(|count| {
                *count = count.saturating_sub(1);
                *count == 0
            });
            if remove {
                tb.detaching.remove(&tab);
            }
            remove
        };
        if notify {
            self.detach_done.notify_waiters();
        }
    }

    /// Waits until no `debugger.detach` is in flight for `tab` on this link.
    pub async fn wait_detach(&self, tab: i64) {
        loop {
            let notified = self.detach_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.take_backs.lock().unwrap().detaching.contains_key(&tab) {
                return;
            }
            notified.await;
        }
    }

    /// Clears `tab`'s taken-back mark on a lend and returns the current generation so older attachments stay stale.
    pub fn clear_taken_back(&self, tab: i64) -> u64 {
        let mut tb = self.take_backs.lock().unwrap();
        tb.revoked.remove(&tab);
        tb.generation.get(&tab).copied().unwrap_or(0)
    }

    pub fn supports(&self, capability: &str) -> bool {
        self.capabilities.contains(capability)
    }

    /// Whether the extension holds a tab past its own idle cleanup (`tabs.keepOpen`, `keepOpen` on `tabs.create`).
    /// An announced `keep-open` is authoritative; otherwise the extension must be new enough to handle it anyway.
    pub fn keeps_open(&self) -> bool {
        self.supports(protocol::CAPABILITY_KEEP_OPEN) || self.version.as_deref().is_some_and(protocol::version_keeps_open)
    }

    pub fn is_closed(&self) -> bool {
        self.ws.is_closed() || self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).closed
    }

    /// Paired, inventory reconciled, answering and speaking our protocol.
    pub fn connected(&self) -> bool {
        !self.is_closed() && self.ready.load(Ordering::SeqCst) && !self.unresponsive() && self.protocol.compatible
    }

    pub fn accepts_commands(&self) -> bool {
        !self.is_closed() && self.protocol.compatible
    }

    pub fn unresponsive(&self) -> bool {
        self.unresponsive.load(Ordering::SeqCst)
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    pub fn mark_ready(&self) {
        if self.protocol.compatible {
            self.ready.store(true, Ordering::SeqCst);
        }
    }

    /// Announced tabs are still being set up.
    pub fn inventory_pending(&self) -> bool {
        !self.inventory_pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_empty()
    }

    pub fn ping_pending(&self) -> bool {
        self.pings.load(Ordering::SeqCst) > 0
    }

    pub fn human_input(&self) -> Option<bool> {
        *self.human_input.lock().unwrap()
    }

    /// Whether this browser has the Labs feature `lab` on: from its options page, or OPENCODE_BROWSER_LABS on the relay.
    pub fn lab_enabled(&self, lab: &str) -> bool {
        self.labs.lock().unwrap().contains(lab) || crate::settings::labs_override().contains(&lab)
    }

    pub fn idle_ttl(&self) -> Option<Option<Duration>> {
        *self.idle_ttl.lock().unwrap()
    }

    pub fn set_idle_ttl(&self, ttl: Option<Duration>) {
        *self.idle_ttl.lock().unwrap() = Some(ttl);
    }

    pub fn send_raw(&self, value: &Value) {
        let _ = self.ws.try_send_text(value.to_string());
    }

    fn mark_closed(&self) -> (bool, Vec<Pending>) {
        let mut st = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let first = !st.closed;
        st.closed = true;
        let waiting = st.map.drain().map(|(_, pending)| pending).collect();
        (first, waiting)
    }

    /// Marks the link closed and queues the WebSocket close frame without logging or waking waiters so callers
    /// can pair it atomically with removing the link under the relay state lock. Call [`Self::finish_close`] after
    /// releasing that lock.
    pub(crate) fn begin_close(&self, code: u16, reason: &str) -> (bool, Vec<Pending>) {
        let state = self.mark_closed();
        self.ws.close(Some(WsHandle::close_frame(code, reason)));
        state
    }

    pub(crate) fn finish_close(&self, first: bool, waiting: Vec<Pending>, code: u16, reason: &str) {
        if first {
            rlog!("extension.closing", browser = self.id.clone(), code = code, reason = reason);
        }
        fail_waiters(waiting, if reason.is_empty() { "Extension disconnected" } else { reason });
    }

    /// The relay ends the link: it stops counting as connected now, fails waiting commands immediately, and asks the
    /// WebSocket actor to drop the socket without waiting for the extension to answer.
    pub fn close(&self, code: u16, reason: &str) {
        let (first, waiting) = self.begin_close(code, reason);
        self.finish_close(first, waiting, code, reason);
    }

    fn close_with_final(&self, final_text: String, code: u16, reason: &str) {
        let (first, waiting) = self.mark_closed();
        if first {
            rlog!("extension.closing", browser = self.id.clone(), code = code, reason = reason);
        }
        self.ws.close_after(final_text, None, Some(WsHandle::close_frame(code, reason)));
        fail_waiters(waiting, if reason.is_empty() { "Extension disconnected" } else { reason });
    }

    /// The socket closed: every waiting command fails.
    pub fn disconnected(&self, reason: &str) {
        let (_, waiting) = self.mark_closed();
        fail_waiters(waiting, reason);
    }

    pub fn reject_all(&self, reason: &str) {
        let waiting: Vec<Pending> = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .map
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        fail_waiters(waiting, reason);
    }

    pub fn reject_tab(&self, tab: i64, cause: CloseCause, reason: &str) {
        let mut st = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let ids: Vec<u64> = st.map.iter().filter(|(_, p)| p.debugger_tab == Some(tab)).map(|(id, _)| *id).collect();
        for id in ids {
            if let Some(entry) = st.map.remove(&id) {
                let _ = entry.reply.send(Err(RpcError::Closed { message: reason.to_string(), cause, interrupted: true }));
            }
        }
    }

    pub fn note_reply(&self) {
        self.replies.fetch_add(1, Ordering::SeqCst);
        self.unresponsive.store(false, Ordering::SeqCst);
    }

    /// A `{ id, result | error }` from the extension.
    pub fn handle_response(&self, message: &Value) {
        self.note_reply();
        *self.unanswered_since.lock().unwrap() = None;
        let Some(id) = message.get("id").and_then(Value::as_u64) else { return };
        let Some(pending) = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).map.remove(&id) else { return };
        let outcome = match message.get("error").and_then(Value::as_str) {
            Some(error) => Err(RpcError::from_wire(error, message.get("err"))),
            None => Ok(message.get("result").cloned().unwrap_or_else(|| json!({}))),
        };
        let _ = pending.reply.send(outcome);
    }

    fn timeout_for(&self, method: &str, params: &Value) -> Duration {
        let cdp = params.get("method").and_then(Value::as_str);
        let awaits = matches!(cdp, Some("Runtime.evaluate" | "Runtime.callFunctionOn")) && params["params"]["awaitPromise"] == true;
        let base = match method {
            _ if method == "debugger.sendCommand" && awaits => self.timeouts.await_promise,
            "ping" => self.timeouts.ping,
            "debugger.sendCommand" => self.timeouts.debugger,
            _ => self.timeouts.command,
        };
        if method == "debugger.sendCommand"
            && cdp == Some("Runtime.evaluate")
            && let Some(ms) = params["params"]["timeout"].as_f64()
            && ms.is_finite()
            && ms > 0.0
        {
            // Give V8's own `Runtime.evaluate` timeout room to return its termination error before dropping the RPC
            // (including when `eval` runs at the 300 s cap matching `await_promise`).
            let grace = Duration::from_secs(2);
            let cap = self.timeouts.await_promise.saturating_add(grace);
            let requested = Duration::try_from_secs_f64(ms / 1000.0).unwrap_or(cap).saturating_add(grace);
            return base.max(requested.min(cap));
        }
        base
    }

    /// Synchronously registers and enqueues a command onto the WebSocket outbound queue without awaiting or logging,
    /// so callers can pair it atomically with a check under the relay state lock (lock order: `Relay::state` ->
    /// `Link::pending`). Drop the relay state lock before calling [`EnqueuedCall::wait`].
    pub(crate) fn enqueue(self: &Arc<Self>, method: &str, params: Value, timeout: Option<Duration>) -> Result<EnqueuedCall, RpcError> {
        if !self.protocol.compatible {
            return Err(RpcError::NotConnected(protocol::advice(self.protocol.version, None)));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (reply, receive) = oneshot::channel();
        let debugger_tab = (method == "debugger.sendCommand").then(|| params.get("tabId").and_then(Value::as_i64)).flatten();
        let limit = timeout.unwrap_or_else(|| self.timeout_for(method, &params));
        let mut message = json!({ "id": id, "method": method });
        if !params.is_null() {
            message["params"] = params;
        }
        let encoded = message.to_string();
        let replies = self.replies.load(Ordering::SeqCst);
        {
            let mut st = self.pending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if st.closed || self.ws.is_closed() {
                return Err(RpcError::NotConnected(NOT_CONNECTED.into()));
            }
            if let Err(err) = self.ws.try_send_text(encoded) {
                return Err(match err {
                    SendError::Closed => RpcError::NotConnected(NOT_CONNECTED.into()),
                    SendError::Full => RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay },
                });
            }
            st.map.insert(id, Pending { reply, debugger_tab });
        }
        let ping = method == "ping";
        if ping {
            self.pings.fetch_add(1, Ordering::SeqCst);
        }
        let guard = PendingGuard { link: self.clone(), id, ping };
        Ok(EnqueuedCall { guard, receive, limit, replies, method: method.to_string() })
    }

    /// Sends a command (with the browser's own tab ids) and waits for its answer.
    pub async fn call(self: &Arc<Self>, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, RpcError> {
        self.enqueue(method, params, timeout)?.wait().await
    }

    /// Asks the extension whether tab `local` (the browser's own id) went network-quiet (`net.quiet`). `None` when
    /// it can't tell: an extension without `net-quiet`, or a tab it isn't watching (`{armed: false}`). `disarm`:
    /// whether it stops watching the tab once it answers.
    pub async fn net_quiet(self: &Arc<Self>, local: i64, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> Result<Option<NetQuiet>, RpcError> {
        if !self.supports(protocol::CAPABILITY_NET_QUIET) {
            return Ok(None);
        }
        let max = max.min(NET_QUIET_MAX);
        let disarm = match disarm {
            NetQuietDisarm::Never => json!(false),
            NetQuietDisarm::IfIdle => json!("idle"),
            NetQuietDisarm::Always => json!("always"),
        };
        let params = json!({ "tabId": local, "quietMs": quiet.as_millis() as u64, "maxMs": max.as_millis() as u64, "disarm": disarm });
        let answer = self.call("net.quiet", params, Some(max + NET_QUIET_SLACK)).await?;
        Ok(net_quiet_answer(&answer))
    }

    /// A WebSocket ping the browser answers itself: no pong means the connection is gone, so close it.
    fn probe_liveness(self: &Arc<Self>) {
        if self.probing.swap(true, Ordering::SeqCst) || self.is_closed() {
            return;
        }
        let link = self.clone();
        tokio::spawn(async move {
            let notified = link.pong.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let _ = link.ws.try_send_ping();
            let answered = tokio::time::timeout(link.timeouts.liveness, notified).await.is_ok();
            link.probing.store(false, Ordering::SeqCst);
            if !answered {
                link.close(CLOSE_HELLO_OR_LIVENESS, "Extension websocket did not answer liveness probe");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(capabilities: &[&str]) -> LinkInfo {
        LinkInfo {
            key: "k".into(),
            id: "chrome".into(),
            name: "Chrome".into(),
            generation: 1,
            version: Some("9.9.9".into()),
            build: None,
            origin: None,
            protocol: protocol::compatibility(Some(&json!(protocol::EXTENSION_PROTOCOL_VERSION))),
            capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
            local: true,
        }
    }

    async fn ws_pair() -> (
        WsHandle,
        browse_core::ws::WsEvents,
        tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
    ) {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (server, client) = tokio::io::duplex(8192);
        let server_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (ws, events) = browse_core::ws::WsActor::spawn(server_ws, browse_core::ws::WRITE_TIMEOUT);
        (ws, events, client_ws)
    }

    /// A link to a fake extension announcing `capabilities` that answers every command with `answer`.
    async fn link(capabilities: &[&str], answer: Value) -> (Arc<Link>, Arc<Mutex<Vec<Value>>>) {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        let (ws, events, mut peer) = ws_pair().await;
        let link = Arc::new(Link::new(info(capabilities), ws, Timeouts::from_env()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (answering, recorded) = (link.clone(), seen.clone());
        tokio::spawn(async move {
            let _events = events;
            while let Some(Ok(Message::Text(text))) = peer.next().await {
                let command: Value = serde_json::from_str(&text).unwrap();
                recorded.lock().unwrap().push(command.clone());
                answering.handle_response(&json!({ "id": command["id"], "result": answer.clone() }));
            }
        });
        (link, seen)
    }

    const QUIET: Duration = Duration::from_millis(120);

    #[tokio::test]
    async fn net_quiet_needs_the_capability() {
        let (link, seen) = link(&[protocol::CAPABILITY_TAB_PAGES], json!({ "armed": true, "quiet": true })).await;
        assert_eq!(link.net_quiet(5, QUIET, Duration::from_secs(1), NetQuietDisarm::Never).await, Ok(None));
        assert!(seen.lock().unwrap().is_empty(), "an older extension is never asked");
    }

    #[tokio::test]
    async fn an_unarmed_tab_cant_tell() {
        let (link, seen) = link(&[protocol::CAPABILITY_NET_QUIET], json!({ "armed": false })).await;
        assert_eq!(link.net_quiet(5, QUIET, Duration::from_secs(60), NetQuietDisarm::IfIdle).await, Ok(None));
        let sent = seen.lock().unwrap()[0].clone();
        assert_eq!(sent["method"], "net.quiet");
        assert_eq!(sent["params"], json!({ "tabId": 5, "quietMs": 120, "maxMs": 10_000, "disarm": "idle" }), "the wait is capped");
    }

    #[tokio::test]
    async fn an_armed_tab_answers() {
        let (link, seen) = link(&[protocol::CAPABILITY_NET_QUIET], json!({ "armed": true, "quiet": false, "inflight": 2, "sinceLastMs": 40 })).await;
        let answer = link.net_quiet(5, QUIET, Duration::from_millis(400), NetQuietDisarm::Always).await.unwrap().unwrap();
        assert_eq!(answer, NetQuiet { quiet: false, inflight: 2, since_last: Duration::from_millis(40) });
        assert_eq!(seen.lock().unwrap()[0]["params"]["disarm"], json!("always"));
    }

    /// An aborted call (its HTTP client went away) frees its pending slot and ping count at once.
    #[tokio::test]
    async fn an_aborted_call_frees_its_slot() {
        let (ws, _events, _peer) = ws_pair().await;
        let link = Arc::new(Link::new(info(&[]), ws, Timeouts::from_env()));
        let waiting = link.clone();
        let call = tokio::spawn(async move { waiting.call("ping", Value::Null, Some(Duration::from_secs(60))).await });
        while !link.ping_pending() {
            tokio::task::yield_now().await;
        }
        assert_eq!(link.pending.lock().unwrap().map.len(), 1);
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(link.pending.lock().unwrap().map.is_empty());
        assert!(!link.ping_pending());
    }

    #[test]
    fn net_quiet_answers_parse_defensively() {
        assert_eq!(net_quiet_answer(&json!({})), None);
        assert_eq!(net_quiet_answer(&json!({ "armed": "yes" })), None);
        let quiet = net_quiet_answer(&json!({ "armed": true, "quiet": true, "inflight": 0, "sinceLastMs": 121.6 })).unwrap();
        assert_eq!(quiet, NetQuiet { quiet: true, inflight: 0, since_last: Duration::from_millis(121) });
    }

    #[test]
    fn from_wire_decodes_tagged_err_and_unknown_codes() {
        let tagged = RpcError::from_wire("readable", Some(&json!({ "code": "nav_detached", "url": "https://a.test" })));
        assert_eq!(tagged.to_string(), "readable");
        assert!(matches!(tagged, RpcError::Wire { kind: WireError::NavDetached { ref url, cause: None }, origin: ErrorOrigin::Extension, .. } if url == "https://a.test"));
        let future = RpcError::from_wire("readable", Some(&json!({ "code": "future_code" })));
        assert!(matches!(future, RpcError::Wire { kind: WireError::Protocol { ref message }, origin: ErrorOrigin::Extension, .. } if message == "readable"));
        assert!(std::mem::size_of::<RpcError>() <= 128);
    }

    #[tokio::test]
    async fn runtime_evaluate_rpc_timeout_leaves_grace_for_v8_timeout() {
        let (ws, _events, _peer) = ws_pair().await;
        let link = Link::new(info(&[]), ws, Timeouts::from_env());
        let cmd = |await_promise: bool, timeout: Option<u64>| {
            let mut inner = json!({ "expression": "1", "awaitPromise": await_promise });
            if let Some(ms) = timeout {
                inner["timeout"] = json!(ms);
            }
            json!({ "tabId": 1, "method": "Runtime.evaluate", "params": inner })
        };
        assert_eq!(link.timeout_for("debugger.sendCommand", &cmd(true, None)), Duration::from_secs(300));
        assert_eq!(link.timeout_for("debugger.sendCommand", &cmd(true, Some(2_000))), Duration::from_secs(300));
        assert_eq!(link.timeout_for("debugger.sendCommand", &cmd(true, Some(300_000))), Duration::from_secs(302));
        assert_eq!(link.timeout_for("debugger.sendCommand", &cmd(false, Some(90_000))), Duration::from_secs(92));
        assert_eq!(link.timeout_for("debugger.sendCommand", &cmd(false, Some(999_999))), Duration::from_secs(302));
    }
}
