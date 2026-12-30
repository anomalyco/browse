//! Local-token-authenticated in-app CDP driver (`GET /in-app`) for OpenCode Desktop's embedded browser.
//!
//! Unlike the Chrome and Firefox extensions, OpenCode Desktop connects over loopback with the relay's
//! existing local bearer token (no pairing code) and no `Origin` header. It registers under the
//! reserved browser id `in-app` (`OpenCode Desktop (in-app)`), is visible only to OpenCode MCP clients,
//! and reuses `browse_cdp::CdpTabDriver` over a multiplexed JSON-RPC WebSocket.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
use browse_core::ws::{SendError, WRITE_TIMEOUT, WsActor, WsEvent, WsHandle};
use browse_core::{
    BrowserDriver, BrowserEvent, CloseReason, DriverError, DriverInfo, DriverResult, TabDriver, TabOptions, TargetId,
};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::protocol::{
    CLOSE_HELLO_OR_LIVENESS, CLOSE_INCOMPATIBLE, CLOSE_REPLACED, CLOSE_USER_DISCONNECT, str_field,
};
use crate::relay::{DriverEntry, Relay};
use crate::rlog;

pub const IN_APP_ROUTE: &str = "/in-app";
pub const IN_APP_ID: &str = "in-app";
pub const IN_APP_KEY: &str = "driver:in-app";
pub const IN_APP_NAME: &str = "OpenCode Desktop (in-app)";
pub const IN_APP_PROTOCOL: &str = "cdp-in-app";
pub const IN_APP_TRANSPORT: &str = "in-app";
pub const IN_APP_DRIVER_VERSION: i64 = 1;
pub const CAPABILITY_TABS_FOCUS: &str = "tabs.focus";

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Opening the first tab may wake/launch CEF in OpenCode Desktop, so give it generous headroom.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(5);
const BROWSER_EVENT_CAP: usize = 256;
const TAB_EVENT_CAP: usize = 2048;
const MAX_VERSION_LEN: usize = 128;
pub const MAX_IN_APP_SESSIONS: usize = 16_384;
const MAX_CANCELLED_OPENS: usize = 256;

/// Recognized optional capabilities advertised by OpenCode Desktop in `hello.params.capabilities`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InAppCapability {
    TabsFocus,
}

impl InAppCapability {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            CAPABILITY_TABS_FOCUS => Some(Self::TabsFocus),
            _ => None,
        }
    }
}

/// Ephemeral, in-memory visibility and default-preference state reported by OpenCode Desktop.
/// Never persisted; cleared and marked `closed` on disconnect so a racing `sessions.sync` cannot
/// repopulate it, and dropped with the live `DriverEntry`.
#[derive(Debug, Default)]
pub(crate) struct InAppSessions {
    pub(crate) closed: bool,
    pub(crate) prefer_in_app: bool,
    /// Maps each open session/subagent ID to its resolved root session ID (defaults to itself).
    pub(crate) sessions: HashMap<String, String>,
}

impl InAppSessions {
    /// Parses and validates a full `sessions.sync` (or `hello`) session snapshot.
    /// Rejects the entire payload on malformed fields, invalid IDs, or counts above `MAX_IN_APP_SESSIONS`
    /// so `sessions` and `roots` are never truncated out of sync.
    fn parse(params: &Value) -> Result<(bool, HashMap<String, String>), &'static str> {
        let Some(obj) = params.as_object() else {
            return Err("params must be an object");
        };
        let prefer_in_app = match obj.get("preferInApp") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err("preferInApp must be a boolean"),
        };
        let raw_sessions = match obj.get("sessions") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(list)) if list.len() <= MAX_IN_APP_SESSIONS => list.as_slice(),
            Some(Value::Array(_)) => return Err("sessions exceeds MAX_IN_APP_SESSIONS"),
            Some(_) => return Err("sessions must be an array"),
        };
        let raw_roots = match obj.get("roots") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) if map.len() <= MAX_IN_APP_SESSIONS => Some(map),
            Some(Value::Object(_)) => return Err("roots exceeds MAX_IN_APP_SESSIONS"),
            Some(_) => return Err("roots must be an object"),
        };
        if let Some(roots) = raw_roots {
            for (sid, root) in roots {
                if !browse_core::valid_session_id(sid) {
                    return Err("roots contains an invalid session ID key");
                }
                let Some(root) = root.as_str() else {
                    return Err("roots values must be strings");
                };
                if !browse_core::valid_session_id(root) {
                    return Err("roots contains an invalid root session ID");
                }
            }
        }
        let mut sessions = HashMap::with_capacity(raw_sessions.len());
        for item in raw_sessions {
            let Some(sid) = item.as_str() else {
                return Err("sessions entries must be strings");
            };
            if !browse_core::valid_session_id(sid) {
                return Err("sessions contains an invalid session ID");
            }
            let root = raw_roots
                .and_then(|roots| roots.get(sid))
                .and_then(Value::as_str)
                .unwrap_or(sid);
            sessions.insert(sid.to_string(), root.to_string());
        }
        Ok((prefer_in_app, sessions))
    }
}

/// Whether a browser name or id refers to the reserved in-app browser.
pub(crate) fn is_in_app_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case(IN_APP_ID)
        || trimmed.eq_ignore_ascii_case(IN_APP_NAME)
        || trimmed == IN_APP_KEY
}

#[derive(Debug, Clone)]
struct InAppRpcError {
    code: String,
    message: String,
    interrupted: bool,
    timeout_ms: Option<u64>,
}

impl InAppRpcError {
    fn from_reply(err: &Value) -> Self {
        if let Some(message) = err.as_str() {
            return Self { code: "protocol".into(), message: message.to_string(), interrupted: false, timeout_ms: None };
        }
        let code = err.get("code").and_then(Value::as_str).unwrap_or("protocol").to_string();
        let message = err.get("message").and_then(Value::as_str).unwrap_or("in-app driver error").to_string();
        let interrupted = err.get("interrupted").and_then(Value::as_bool).unwrap_or(false);
        let timeout_ms = err.get("ms").and_then(Value::as_u64);
        Self { code, message, interrupted, timeout_ms }
    }

    fn disconnected(message: impl Into<String>, interrupted: bool) -> Self {
        Self { code: "disconnected".into(), message: message.into(), interrupted, timeout_ms: None }
    }

    fn timeout(timeout: Duration, method: &str) -> Self {
        let ms = timeout.as_millis() as u64;
        Self {
            code: "timeout".into(),
            message: format!("{method} did not answer within {ms} ms"),
            interrupted: false,
            timeout_ms: Some(ms),
        }
    }

    fn into_driver_error(self) -> DriverError {
        match self.code.as_str() {
            "missing_tab" | "closed" => DriverError::Closed(CloseReason::Closed),
            "crashed" => DriverError::Closed(CloseReason::Crashed),
            "disconnected" if self.interrupted => DriverError::Interrupted {
                message: format!("{} while the command was in flight; it may already have run", self.message),
                reattached: false,
            },
            "disconnected" => DriverError::Closed(CloseReason::BrowserDisconnected),
            "detached" | "not_attached" if self.interrupted => {
                DriverError::Interrupted { message: self.message, reattached: false }
            }
            "detached" | "not_attached" => DriverError::Closed(CloseReason::Detached(self.message)),
            "unattachable" => DriverError::Unattachable(self.message),
            "timeout" => DriverError::Timeout(self.timeout_ms.map(Duration::from_millis).unwrap_or(RPC_TIMEOUT)),
            "unsupported" => DriverError::Unsupported("operation"),
            "refused" | "forbidden" => DriverError::Refused(self.message),
            _ => DriverError::Protocol(self.message),
        }
    }

    fn into_cdp_error(self) -> CdpError {
        match self.code.as_str() {
            "missing_tab" | "closed" | "crashed" => CdpError::TargetClosed,
            "disconnected" if self.interrupted => CdpError::Interrupted {
                message: format!("{} while the command was in flight; it may already have run", self.message),
                reattached: false,
            },
            "disconnected" => CdpError::Disconnected,
            "detached" | "not_attached" if self.interrupted => {
                CdpError::Interrupted { message: self.message, reattached: false }
            }
            "detached" | "not_attached" => CdpError::Detached(self.message),
            "unattachable" => CdpError::Unattachable(self.message),
            "timeout" => CdpError::Timeout(self.timeout_ms.unwrap_or(RPC_TIMEOUT.as_millis() as u64)),
            "refused" | "forbidden" => {
                if self.message.trim_start().starts_with("browse blocked") {
                    CdpError::Protocol(self.message)
                } else {
                    CdpError::Protocol(format!("browse blocked: {}", self.message))
                }
            }
            _ => CdpError::from_raw(self.message),
        }
    }
}

struct PendingState {
    closed: bool,
    map: HashMap<u64, oneshot::Sender<Result<Value, InAppRpcError>>>,
    /// Bounded ring of cancelled/timed-out `tabs.open` RPC IDs so a late `targetId` reply is closed.
    cancelled_opens: VecDeque<u64>,
}

struct PendingGuard<'a> {
    transport: &'a InAppTransport,
    id: u64,
    armed: bool,
    sent: bool,
    is_open: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut pending = self.transport.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.map.remove(&self.id);
        if self.sent && self.is_open && !pending.closed {
            if pending.cancelled_opens.len() >= MAX_CANCELLED_OPENS {
                pending.cancelled_opens.pop_front();
            }
            pending.cancelled_opens.push_back(self.id);
        }
    }
}

/// Multiplexed JSON-RPC transport for one connected `/in-app` WebSocket.
///
/// No idle liveness timeout is enforced: OpenCode Desktop keeps CEF asleep with 0 tabs until the first
/// `tabs.open`, and WebSocket-level ping/pong frames are handled by the underlying actor.
pub(crate) struct InAppTransport {
    ws: WsHandle,
    pending: Mutex<PendingState>,
    browser_events: broadcast::Sender<BrowserEvent>,
    tab_events: Mutex<HashMap<String, Arc<broadcast::Sender<CdpEvent>>>>,
    capabilities: HashSet<InAppCapability>,
    sessions: Arc<RwLock<InAppSessions>>,
    relay: Weak<Relay>,
    next_id: AtomicU64,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
}

impl InAppTransport {
    /// Starts the transport and returns a `BrowserEvent` receiver subscribed **before** the reader task
    /// starts, so an immediate disconnect can never be missed before registration.
    fn from_ws<S>(
        ws: WebSocketStream<S>,
        capabilities: HashSet<InAppCapability>,
        sessions: Arc<RwLock<InAppSessions>>,
        relay: Weak<Relay>,
    ) -> (Arc<Self>, broadcast::Receiver<BrowserEvent>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (handle, mut events) = WsActor::spawn(ws, WRITE_TIMEOUT);
        let (browser_events, initial_rx) = broadcast::channel(BROWSER_EVENT_CAP);
        let transport = Arc::new(Self {
            ws: handle,
            pending: Mutex::new(PendingState { closed: false, map: HashMap::new(), cancelled_opens: VecDeque::new() }),
            browser_events,
            tab_events: Mutex::new(HashMap::new()),
            capabilities,
            sessions,
            relay,
            next_id: AtomicU64::new(1),
            reader: Mutex::new(None),
        });

        // Hold a Weak reference so dropping the driver/transport actually runs Drop and aborts this task.
        let read_transport = Arc::downgrade(&transport);
        let reader = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(transport) = read_transport.upgrade() else { return };
                match event {
                    WsEvent::Text(text) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            transport.handle_message(value);
                        }
                    }
                    WsEvent::Pong => {}
                    WsEvent::Closed(_) => {
                        transport.mark_closed("In-app browser disconnected");
                        return;
                    }
                }
            }
            if let Some(transport) = read_transport.upgrade() {
                transport.mark_closed("In-app browser disconnected");
            }
        });
        *transport.reader.lock().unwrap_or_else(|p| p.into_inner()) = Some(reader.abort_handle());
        (transport, initial_rx)
    }

    fn is_closed(&self) -> bool {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).closed || self.ws.is_closed()
    }

    fn supports(&self, capability: InAppCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    fn try_send_raw(&self, value: &Value) -> Result<(), SendError> {
        self.ws.try_send_text(value.to_string())
    }

    fn close(&self, code: u16, reason: &str) {
        self.ws.close(Some(WsHandle::close_frame(code, reason)));
        self.mark_closed(reason);
    }

    fn mark_closed(&self, reason: &str) {
        let waiters = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if pending.closed {
                return;
            }
            pending.closed = true;
            pending.cancelled_opens.clear();
            std::mem::take(&mut pending.map)
        };
        {
            let mut sessions = self.sessions.write().unwrap_or_else(|p| p.into_inner());
            sessions.closed = true;
            sessions.prefer_in_app = false;
            sessions.sessions.clear();
        }
        for (_, tx) in waiters {
            let _ = tx.send(Err(InAppRpcError::disconnected(reason, true)));
        }
        self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let _ = self.browser_events.send(BrowserEvent::Disconnected);
    }

    fn tab_channel(&self, target_id: &str) -> Arc<broadcast::Sender<CdpEvent>> {
        let mut tabs = self.tab_events.lock().unwrap_or_else(|p| p.into_inner());
        tabs.entry(target_id.to_string()).or_insert_with(|| Arc::new(broadcast::channel(TAB_EVENT_CAP).0)).clone()
    }

    fn remove_tab_channel(&self, target_id: &str) {
        self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).remove(target_id);
    }

    fn handle_message(&self, value: Value) {
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            let (tx, was_cancelled_open) = {
                let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
                let tx = pending.map.remove(&id);
                let cancelled = if tx.is_none()
                    && let Some(pos) = pending.cancelled_opens.iter().position(|&cid| cid == id)
                {
                    pending.cancelled_opens.remove(pos);
                    true
                } else {
                    false
                };
                (tx, cancelled)
            };
            if let Some(tx) = tx {
                let outcome = match value.get("error").filter(|e| !e.is_null()) {
                    Some(err) => Err(InAppRpcError::from_reply(err)),
                    None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = tx.send(outcome);
            } else if was_cancelled_open
                && value.get("error").is_none_or(Value::is_null)
                && let Some(target_id) = value.get("result").and_then(|r| str_field(r, "targetId")).filter(|s| !s.is_empty())
            {
                // Close a tab whose tabs.open timed out or was cancelled before Desktop replied.
                rlog!("in_app.orphan_open_closed", targetId = target_id);
                let close_id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let _ = self.try_send_raw(&json!({ "id": close_id, "method": "tabs.close", "params": { "targetId": target_id } }));
            }
            return;
        }
        let Some(event) = value.get("event").and_then(Value::as_str) else { return };
        let params = value.get("params").cloned().unwrap_or_else(|| json!({}));
        match event {
            "cdp.event" => {
                let Some(target_id) = str_field(&params, "targetId") else { return };
                let Some(method) = str_field(&params, "method") else { return };
                let sender = self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).get(target_id).cloned();
                if let Some(sender) = sender {
                    let cdp_params = params.get("params").cloned().unwrap_or_else(|| json!({}));
                    let session_id = str_field(&params, "sessionId").filter(|s| !s.is_empty()).map(str::to_string);
                    let _ = sender.send(CdpEvent { method: method.to_string(), params: cdp_params, session_id });
                }
            }
            "tabs.opened" => {
                let Some(target_id) = str_field(&params, "targetId").filter(|s| !s.is_empty()) else { return };
                if params.get("lent").and_then(Value::as_bool).unwrap_or(false) {
                    // In-app tabs must be scoped to a Desktop root session; lent tabs carry none and would be invisible.
                    rlog!("in_app.lent_ignored", targetId = target_id);
                    return;
                }
                let opener = str_field(&params, "openerTargetId").filter(|s| !s.is_empty()).map(TargetId::from);
                let url = str_field(&params, "url").unwrap_or_default().to_string();
                let _ = self.browser_events.send(BrowserEvent::TabOpened {
                    target: TargetId::from(target_id),
                    opener,
                    url,
                    lent: false,
                });
            }
            "tabs.closed" => {
                let Some(target_id) = str_field(&params, "targetId").filter(|s| !s.is_empty()) else { return };
                self.remove_tab_channel(target_id);
                let _ = self.browser_events.send(BrowserEvent::TabClosed { target: TargetId::from(target_id) });
            }
            "tabs.crashed" => {
                let Some(target_id) = str_field(&params, "targetId").filter(|s| !s.is_empty()) else { return };
                let sender = self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).get(target_id).cloned();
                if let Some(sender) = sender {
                    let _ = sender.send(CdpEvent {
                        method: "Inspector.targetCrashed".into(),
                        params: json!({}),
                        session_id: None,
                    });
                }
            }
            "sessions.sync" => {
                let (prefer_in_app, sessions) = match InAppSessions::parse(&params) {
                    Ok(parsed) => parsed,
                    Err(reason) => {
                        rlog!("in_app.sessions_sync_rejected", reason = reason);
                        return;
                    }
                };
                {
                    let mut state = self.sessions.write().unwrap_or_else(|p| p.into_inner());
                    if state.closed {
                        return;
                    }
                    state.prefer_in_app = prefer_in_app;
                    state.sessions = sessions;
                }
                if let Some(relay) = self.relay.upgrade() {
                    relay.browsers_changed();
                }
            }
            _ => {}
        }
    }

    async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, InAppRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            if pending.closed {
                return Err(InAppRpcError::disconnected("In-app browser is not connected", false));
            }
            pending.map.insert(id, tx);
        }
        let mut guard = PendingGuard { transport: self, id, armed: true, sent: false, is_open: method == "tabs.open" };
        let frame = json!({ "id": id, "method": method, "params": params }).to_string();
        if let Err(err) = self.ws.try_send_text(frame) {
            return Err(match err {
                SendError::Closed => InAppRpcError::disconnected("In-app browser is not connected", false),
                SendError::Full => InAppRpcError {
                    code: "overloaded".into(),
                    message: "in-app browser send queue is full".into(),
                    interrupted: false,
                    timeout_ms: None,
                },
            });
        }
        guard.sent = true;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => {
                guard.armed = false;
                result
            }
            Ok(Err(_)) => {
                guard.armed = false;
                Err(InAppRpcError::disconnected("In-app browser disconnected", true))
            }
            Err(_) => Err(InAppRpcError::timeout(timeout, method)),
        }
    }
}

impl Drop for InAppTransport {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.get_mut().unwrap_or_else(|p| p.into_inner()).take() {
            reader.abort();
        }
    }
}

/// Attaches `callerSessionId` when a validated OpenCode session is in scope. Only tasks explicitly
/// scoped as `Caller::Internal` may omit it; an unset task-local fails closed.
fn attach_caller_session(params: &mut Value) -> Result<(), &'static str> {
    if let Some(session_id) = crate::serve::caller_session_id() {
        params["callerSessionId"] = json!(session_id);
        return Ok(());
    }
    if crate::serve::caller_is_internal() {
        return Ok(());
    }
    Err("browse blocked in-app operation: an OpenCode session (OpenCode-Browser-Session) is required")
}

struct InAppTabCdp {
    transport: Arc<InAppTransport>,
    target_id: String,
    events: Weak<broadcast::Sender<CdpEvent>>,
}

impl InAppTabCdp {
    /// Looks up the tab's effective `read_only` flag for CDP guardrails. Internal tasks (e.g.
    /// allowlist blanking) and a brand-new read-only tab's initial `Page.navigate` from
    /// `create_tab_direct_reserved` are exempted; `GuardedTabDriver` enforces read-only on all tool calls.
    fn is_read_only_for(&self, method: &str) -> bool {
        if crate::serve::caller_is_internal() {
            return false;
        }
        let Some(relay) = self.transport.relay.upgrade() else { return true };
        let st = relay.st();
        let Some(tab) = st.tabs.values().find(|t| t.link_key() == IN_APP_KEY && t.target_id() == self.target_id) else {
            return false;
        };
        if !tab.options.read_only {
            return false;
        }
        !(method == "Page.navigate" && tab.nav_seq == 0 && !crate::tabs::real_url(&tab.url))
    }

    /// URLs of pages in the same tab/opener/group **and** same `TabScope`, for cookie/storage scoping.
    fn page_urls(&self) -> Vec<String> {
        let Some(relay) = self.transport.relay.upgrade() else { return Vec::new() };
        let st = relay.st();
        let Some(me) = st.tabs.values().find(|t| t.link_key() == IN_APP_KEY && t.target_id() == self.target_id) else {
            return Vec::new();
        };
        let scope = me.scope();
        let group = me.options.group.clone();
        let my_id = me.id();
        st.tabs
            .values()
            .filter(|t| {
                t.scope() == scope
                    && (t.id() == my_id
                        || t.opener == Some(my_id)
                        || me.opener == Some(t.id())
                        || (group.is_some() && t.owner == crate::relay::Owner::Relay && t.options.group == group))
            })
            .map(|t| t.url.clone())
            .collect()
    }
}

#[async_trait]
impl Cdp for InAppTabCdp {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError> {
        let params = if params.is_null() { json!({}) } else { params };
        let read_only = self.is_read_only_for(method);
        if let Some(refusal) = crate::guardrails::guard_for_driver(method, &params, read_only, true, &|| self.page_urls()) {
            return Err(CdpError::Protocol(refusal));
        }
        let mut payload = json!({
            "targetId": self.target_id,
            "method": method,
            "params": params,
        });
        // `sessionId` is strictly the flattened CDP child/OOPIF session ID; the OpenCode caller
        // session travels separately in `callerSessionId`.
        if let Some(session_id) = session_id {
            payload["sessionId"] = json!(session_id);
        }
        attach_caller_session(&mut payload).map_err(|msg| CdpError::Protocol(msg.to_string()))?;
        let result = self.transport.call("cdp.send", payload, RPC_TIMEOUT).await.map_err(InAppRpcError::into_cdp_error)?;
        Ok(crate::guardrails::scope_result(method, result, &|| self.page_urls()))
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        match self.events.upgrade() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }
}

struct InAppBrowserDriver {
    info: DriverInfo,
    transport: Arc<InAppTransport>,
}

impl InAppBrowserDriver {
    fn new(transport: Arc<InAppTransport>) -> Arc<Self> {
        Arc::new(Self {
            info: DriverInfo {
                id: IN_APP_ID.into(),
                name: IN_APP_NAME.into(),
                protocol: IN_APP_PROTOCOL.into(),
                transport: IN_APP_TRANSPORT.into(),
                browser: "OpenCode Desktop".into(),
            },
            transport,
        })
    }
}

#[async_trait]
impl BrowserDriver for InAppBrowserDriver {
    fn info(&self) -> &DriverInfo {
        &self.info
    }

    fn events(&self) -> broadcast::Receiver<BrowserEvent> {
        self.transport.browser_events.subscribe()
    }

    async fn open(&self, url: Option<&str>, opts: &TabOptions) -> DriverResult<TargetId> {
        let Some(session_id) = crate::serve::caller_session_id() else {
            return Err(DriverError::Refused(
                "browse blocked opening an in-app tab: an OpenCode session (OpenCode-Browser-Session) is required".into(),
            ));
        };
        let allowed = {
            let state = self.transport.sessions.read().unwrap_or_else(|p| p.into_inner());
            !state.closed && state.sessions.contains_key(&session_id)
        };
        if !allowed {
            return Err(DriverError::Refused(
                "browse blocked opening an in-app tab: this session is not open in OpenCode Desktop".into(),
            ));
        }
        let mut params = json!({ "options": opts, "sessionId": session_id });
        if let Some(url) = url {
            params["url"] = json!(url);
        }
        let result = self.transport.call("tabs.open", params, OPEN_TIMEOUT).await.map_err(InAppRpcError::into_driver_error)?;
        let target_id = str_field(&result, "targetId")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| DriverError::Protocol("tabs.open did not return a targetId".into()))?;
        let _ = self.transport.tab_channel(target_id);
        Ok(TargetId::from(target_id))
    }

    async fn close(&self, target: &TargetId) -> DriverResult<()> {
        let mut params = json!({ "targetId": target.as_str() });
        attach_caller_session(&mut params).map_err(|msg| DriverError::Refused(msg.to_string()))?;
        let result = self.transport.call("tabs.close", params, RPC_TIMEOUT).await;
        match result {
            Ok(_) => {
                self.transport.remove_tab_channel(target.as_str());
                Ok(())
            }
            Err(err) if matches!(err.code.as_str(), "missing_tab" | "closed") => {
                self.transport.remove_tab_channel(target.as_str());
                Ok(())
            }
            // Keep the tab's CDP event channel intact if Desktop refused the close (e.g. wrong session).
            Err(err) => Err(err.into_driver_error()),
        }
    }

    async fn release(&self, target: &TargetId) -> DriverResult<()> {
        let mut params = json!({ "targetId": target.as_str() });
        attach_caller_session(&mut params).map_err(|msg| DriverError::Refused(msg.to_string()))?;
        let result = self.transport.call("tabs.release", params, RPC_TIMEOUT).await;
        match result {
            Ok(_) => {
                self.transport.remove_tab_channel(target.as_str());
                Ok(())
            }
            Err(err) if matches!(err.code.as_str(), "unsupported" | "missing_tab" | "closed") => {
                self.transport.remove_tab_channel(target.as_str());
                Ok(())
            }
            Err(err) => Err(err.into_driver_error()),
        }
    }

    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        if self.transport.is_closed() {
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }
        let sender = self.transport.tab_channel(target.as_str());
        let cdp: Arc<dyn Cdp> = Arc::new(InAppTabCdp {
            transport: self.transport.clone(),
            target_id: target.to_string(),
            events: Arc::downgrade(&sender),
        });
        Ok(CdpTabDriver::new(cdp))
    }

    async fn shutdown(&self) {
        self.transport.close(1000, "Relay closed in-app driver");
    }
}

fn remember_transport(relay: &Relay, reg_id: u64, transport: &Arc<InAppTransport>) {
    let mut map = relay.in_app_transports.lock().unwrap_or_else(|p| p.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(reg_id, Arc::downgrade(transport));
}

fn bound_transport(relay: &Relay, reg_id: u64) -> Option<Arc<InAppTransport>> {
    relay.in_app_transports.lock().unwrap_or_else(|p| p.into_inner()).get(&reg_id).and_then(Weak::upgrade)
}

fn close_bound_transport(relay: &Relay, reg_id: u64, code: u16, reason: &str) {
    let transport = relay.in_app_transports.lock().unwrap_or_else(|p| p.into_inner()).remove(&reg_id).and_then(|w| w.upgrade());
    if let Some(transport) = transport {
        transport.close(code, reason);
    }
}

/// Closes only the transport bound to this exact `DriverEntry` with close code 4007.
pub(crate) async fn close_for_user_disconnect(relay: &Relay, entry: &DriverEntry) {
    let _guard = relay.in_app_lock.lock().await;
    close_bound_transport(relay, entry.reg_id, CLOSE_USER_DISCONNECT, "Disconnected by user");
}

#[cfg(test)]
pub(crate) async fn send_cdp_for_test(
    relay: &Relay,
    entry: &DriverEntry,
    target_id: &str,
    method: &str,
    params: Value,
    cdp_session_id: Option<&str>,
) -> Result<Value, CdpError> {
    let transport = bound_transport(relay, entry.reg_id).ok_or(CdpError::Disconnected)?;
    let sender = transport.tab_channel(target_id);
    let cdp = InAppTabCdp { transport, target_id: target_id.to_string(), events: Arc::downgrade(&sender) };
    cdp.send(method, params, cdp_session_id).await
}

/// Brings an in-app tab with a waiting handoff to the front when Desktop supports `tabs.focus`.
pub(crate) async fn focus_tab(relay: &Relay, entry: &DriverEntry, target_id: &str) -> Result<(), (u16, String)> {
    let Some(transport) = bound_transport(relay, entry.reg_id) else {
        return Err((502, "In-app browser is not connected".into()));
    };
    if !transport.supports(InAppCapability::TabsFocus) {
        return Err((422, "OpenCode Desktop did not advertise tabs.focus; switch to the tab in OpenCode Desktop".into()));
    }
    let mut params = json!({ "targetId": target_id });
    attach_caller_session(&mut params).map_err(|msg| (403, msg.to_string()))?;
    match transport.call("tabs.focus", params, FOCUS_TIMEOUT).await {
        Ok(_) => Ok(()),
        Err(err) if err.code == "unsupported" => {
            Err((422, "OpenCode Desktop does not support bringing this tab to the front; switch to it in OpenCode Desktop".into()))
        }
        Err(err) => Err((502, format!("Couldn't bring in-app tab to the front: {}", err.message))),
    }
}

async fn close_raw<S>(ws: &mut WebSocketStream<S>, code: u16, reason: &str)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(Some(WsHandle::close_frame(code, reason)))).await;
    let _ = tokio::time::timeout(Duration::from_millis(500), ws.flush()).await;
}

/// Runs the `/in-app` hello handshake and registers the driver on an already-authenticated loopback socket.
pub(crate) async fn run<S>(relay: Arc<Relay>, mut ws: WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let hello = tokio::time::timeout(HELLO_TIMEOUT, async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(Message::Text(text)) => return serde_json::from_str::<Value>(&text).ok(),
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                _ => return None,
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let Some(hello) = hello.filter(|msg| str_field(msg, "method") == Some("hello")) else {
        close_raw(&mut ws, CLOSE_HELLO_OR_LIVENESS, "Expected hello message").await;
        return;
    };
    let params = &hello["params"];
    // /in-app is versioned strictly and independently via driverVersion (ignore any legacy protocolVersion field).
    let driver_version = params.get("driverVersion").and_then(Value::as_i64);
    if driver_version != Some(IN_APP_DRIVER_VERSION) {
        close_raw(
            &mut ws,
            CLOSE_INCOMPATIBLE,
            &format!("Incompatible driverVersion (relay speaks {IN_APP_DRIVER_VERSION})"),
        )
        .await;
        return;
    }

    let version = str_field(params, "browserVersion")
        .or_else(|| str_field(params, "version"))
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= MAX_VERSION_LEN && !v.chars().any(char::is_control))
        .map(str::to_string);
    let capabilities: HashSet<InAppCapability> = params
        .get("capabilities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(InAppCapability::parse)
        .collect();

    let initial_sessions = match InAppSessions::parse(params) {
        Ok((prefer_in_app, sessions)) => InAppSessions { closed: false, prefer_in_app, sessions },
        Err(reason) => {
            rlog!("in_app.hello_sessions_rejected", reason = reason);
            InAppSessions::default()
        }
    };
    let sessions = Arc::new(RwLock::new(initial_sessions));
    let (transport, events) = InAppTransport::from_ws(ws, capabilities, sessions, Arc::downgrade(&relay));
    if let Err(error) = register(&relay, transport.clone(), events, version).await {
        rlog!("in_app.register_failed", error = error.to_string());
        transport.close(1011, "Could not register in-app driver");
    }
}

async fn register(
    relay: &Arc<Relay>,
    transport: Arc<InAppTransport>,
    events: broadcast::Receiver<BrowserEvent>,
    version: Option<String>,
) -> anyhow::Result<Arc<DriverEntry>> {
    let _guard = relay.in_app_lock.lock().await;
    if relay.is_stopping() {
        anyhow::bail!("the relay is stopping");
    }
    // Never let a socket that died while waiting on in_app_lock replace a healthy driver.
    if transport.is_closed() {
        anyhow::bail!("in-app socket closed before registration");
    }
    let existing = relay.st().drivers.iter().find(|d| d.key == IN_APP_KEY).cloned();
    if let Some(existing) = existing {
        close_bound_transport(relay, existing.reg_id, CLOSE_REPLACED, "In-app driver replaced");
        relay.disconnect_driver_after_ffext_close(&existing, false).await;
    }
    if transport.is_closed() {
        anyhow::bail!("in-app socket closed while replacing previous driver");
    }

    let driver: Arc<dyn BrowserDriver> = InAppBrowserDriver::new(transport.clone());
    let endpoint = Some(format!("ws://127.0.0.1:{}{IN_APP_ROUTE}", relay.port));
    let relay_version = relay.version.clone();
    relay
        .register_driver_inner(
            driver,
            events,
            IN_APP_KEY.into(),
            IN_APP_NAME.into(),
            version,
            endpoint,
            true,
            Some(transport.sessions.clone()),
            |entry| {
                if transport.is_closed() {
                    return Err("in-app socket closed before publish");
                }
                remember_transport(relay, entry.reg_id, &transport);
                let ready = json!({
                    "type": "event",
                    "event": "relay.ready",
                    "params": {
                        "browserId": entry.id,
                        "browserName": entry.name,
                        "driverVersion": IN_APP_DRIVER_VERSION,
                        "relayVersion": relay_version,
                    }
                });
                if transport.try_send_raw(&ready).is_err() {
                    relay.in_app_transports.lock().unwrap_or_else(|p| p.into_inner()).remove(&entry.reg_id);
                    return Err("could not send relay.ready");
                }
                Ok(())
            },
        )
        .await
}
