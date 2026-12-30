//! Local-token-authenticated embedded CDP driver (`GET /in-app`).
//!
//! Connects over loopback with the relay's existing local bearer token (no pairing code, no `Origin`
//! header), parses every wire frame once into typed `serde` structs/enums, reuses `browse_core::ws_rpc::WsRpc`
//! and `browse_cdp::CdpTabDriver`, and registers as `DriverKind::Embedded` using constants generated from
//! `driver-protocol.json`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
pub use browse_core::driver_protocol_gen::{
    DRIVER_ID, DRIVER_KEY, DRIVER_NAME, DRIVER_PROTOCOL, DRIVER_ROUTE, DRIVER_TRANSPORT, DRIVER_VERSION,
    MAX_DRIVER_SESSIONS, MAX_DRIVER_VERSION_LEN,
};
use browse_core::ws::{WRITE_TIMEOUT, WsActor, WsEvent, WsHandle};
use browse_core::ws_rpc::{ReplySlot, RpcOutcome, WsRpc};
use browse_core::{
    BrowserDriver, BrowserEvent, CloseReason, DriverError, DriverInfo, DriverResult, ScopeId, SessionId, TabDriver,
    TabOptions, TargetId, UrlSource,
};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::broadcast;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::guardrails::GuardPolicy;
use crate::protocol::{CLOSE_HELLO_OR_LIVENESS, CLOSE_INCOMPATIBLE, CLOSE_REPLACED, CLOSE_USER_DISCONNECT};
use crate::relay::{DriverEntry, DriverKind, Relay};
use crate::rlog;
use crate::serve::Caller;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Opening the first tab may lazily start the host's browser engine (e.g. CEF).
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(5);
const BROWSER_EVENT_CAP: usize = 256;
const TAB_EVENT_CAP: usize = 2048;
const MAX_CANCELLED_OPENS: usize = 256;

/// Whether a browser name, id, or key refers to the reserved embedded browser.
pub(crate) fn is_reserved_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.eq_ignore_ascii_case(DRIVER_ID) || trimmed.eq_ignore_ascii_case(DRIVER_NAME) || trimmed == DRIVER_KEY
}

// ---------------------------------------------------------------------------
// Typed wire protocol (driver-protocol.json, v1 — no legacy aliases)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum InAppCapability {
    TabsFocus,
}

/// Bounded map of `sessionId -> scopeId`, validated and capped while streaming during deserialization.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SessionMap(pub(crate) HashMap<SessionId, ScopeId>);

impl<'de> Deserialize<'de> for SessionMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SessionMapVisitor;
        impl<'de> Visitor<'de> for SessionMapVisitor {
            type Value = SessionMap;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a map of at most {MAX_DRIVER_SESSIONS} sessionId -> scopeId entries")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
                let hint = access.size_hint().unwrap_or(0).min(MAX_DRIVER_SESSIONS);
                let mut map = HashMap::with_capacity(hint);
                while let Some((sid, scope)) = access.next_entry::<SessionId, ScopeId>()? {
                    if map.len() >= MAX_DRIVER_SESSIONS && !map.contains_key(&sid) {
                        return Err(serde::de::Error::custom("sessions exceeds MAX_DRIVER_SESSIONS"));
                    }
                    map.insert(sid, scope);
                }
                Ok(SessionMap(map))
            }
        }
        deserializer.deserialize_map(SessionMapVisitor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionSnapshot {
    #[serde(default)]
    prefer_in_app: bool,
    #[serde(default)]
    sessions: SessionMap,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params")]
enum HelloFrame {
    #[serde(rename = "hello")]
    Hello(HelloParams),
}

#[derive(Debug, Deserialize)]
struct MethodProbe {
    method: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HelloParams {
    driver_version: u32,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    capabilities: HashSet<InAppCapability>,
    #[serde(default)]
    url_source: UrlSource,
    #[serde(default)]
    prefer_in_app: bool,
    #[serde(default)]
    sessions: SessionMap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ErrorCode {
    MissingTab,
    Unattachable,
    Detached,
    Timeout,
    Crashed,
    Disconnected,
    Overloaded,
    Unsupported,
    Refused,
    Protocol,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DriverRpcError {
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) interrupted: bool,
    #[serde(default)]
    pub(crate) ms: Option<u64>,
}

impl DriverRpcError {
    fn disconnected(message: impl Into<String>, interrupted: bool) -> Self {
        Self { code: ErrorCode::Disconnected, message: message.into(), interrupted, ms: None }
    }

    fn into_driver_error(self) -> DriverError {
        match self.code {
            ErrorCode::MissingTab => DriverError::Closed(CloseReason::Closed),
            ErrorCode::Crashed => DriverError::Closed(CloseReason::Crashed),
            ErrorCode::Disconnected if self.interrupted => DriverError::Interrupted {
                message: format!("{} while the command was in flight; it may already have run", self.message),
                reattached: false,
            },
            ErrorCode::Disconnected => DriverError::Closed(CloseReason::BrowserDisconnected),
            ErrorCode::Detached if self.interrupted => DriverError::Interrupted { message: self.message, reattached: false },
            ErrorCode::Detached => DriverError::Closed(CloseReason::Detached(self.message)),
            ErrorCode::Unattachable => DriverError::Unattachable(self.message),
            ErrorCode::Timeout => DriverError::Timeout(self.ms.map(Duration::from_millis).unwrap_or(RPC_TIMEOUT)),
            ErrorCode::Unsupported => DriverError::Unsupported("operation"),
            ErrorCode::Refused => DriverError::Refused(self.message),
            ErrorCode::Overloaded | ErrorCode::Protocol => DriverError::Protocol(self.message),
        }
    }

    fn into_cdp_error(self) -> CdpError {
        match self.code {
            ErrorCode::MissingTab | ErrorCode::Crashed => CdpError::TargetClosed,
            ErrorCode::Disconnected if self.interrupted => CdpError::Interrupted {
                message: format!("{} while the command was in flight; it may already have run", self.message),
                reattached: false,
            },
            ErrorCode::Disconnected => CdpError::Disconnected,
            ErrorCode::Detached if self.interrupted => CdpError::Interrupted { message: self.message, reattached: false },
            ErrorCode::Detached => CdpError::Detached(self.message),
            ErrorCode::Unattachable => CdpError::Unattachable(self.message),
            ErrorCode::Timeout => CdpError::Timeout(self.ms.unwrap_or(RPC_TIMEOUT.as_millis() as u64)),
            ErrorCode::Refused => {
                if self.message.trim_start().starts_with("browse blocked") {
                    CdpError::Protocol(self.message)
                } else {
                    CdpError::Protocol(format!("browse blocked: {}", self.message))
                }
            }
            ErrorCode::Overloaded | ErrorCode::Unsupported | ErrorCode::Protocol => CdpError::from_raw(self.message),
        }
    }
}

#[derive(Serialize)]
struct OutboundRequest<'a> {
    id: u64,
    #[serde(flatten)]
    command: OutboundCommand<'a>,
}

#[derive(Serialize)]
#[serde(tag = "method", content = "params")]
enum OutboundCommand<'a> {
    #[serde(rename = "tabs.open")]
    TabsOpen(TabsOpenParams<'a>),
    #[serde(rename = "tabs.close")]
    TabsClose(TabTargetParams<'a>),
    #[serde(rename = "tabs.release")]
    TabsRelease(TabTargetParams<'a>),
    #[serde(rename = "tabs.focus")]
    TabsFocus(TabTargetParams<'a>),
    #[serde(rename = "cdp.send")]
    CdpSend(CdpSendParams<'a>),
}

impl OutboundCommand<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::TabsOpen(_) => "tabs.open",
            Self::TabsClose(_) => "tabs.close",
            Self::TabsRelease(_) => "tabs.release",
            Self::TabsFocus(_) => "tabs.focus",
            Self::CdpSend(_) => "cdp.send",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TabsOpenParams<'a> {
    options: &'a TabOptions,
    session_id: &'a SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TabTargetParams<'a> {
    target_id: &'a TargetId,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_session_id: Option<&'a SessionId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CdpSendParams<'a> {
    target_id: &'a TargetId,
    method: &'a str,
    params: &'a Value,
    /// Flattened CDP child/OOPIF session ID (distinct from `callerSessionId`).
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    caller_session_id: Option<&'a SessionId>,
}

#[derive(Serialize)]
struct RelayReadyFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    event: &'static str,
    params: RelayReadyParams<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RelayReadyParams<'a> {
    browser_id: &'a str,
    browser_name: &'a str,
    driver_version: u32,
    relay_version: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TabsOpenResult {
    target_id: TargetId,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum InboundFrame {
    Reply(InboundReply),
    Event(InboundEvent),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboundReply {
    id: u64,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<DriverRpcError>,
}

fn empty_object() -> Value {
    json!({})
}

#[derive(Deserialize)]
#[serde(tag = "event", content = "params")]
enum InboundEvent {
    #[serde(rename = "cdp.event")]
    CdpEvent(CdpEventParams),
    #[serde(rename = "tabs.opened")]
    TabsOpened(TabsOpenedParams),
    #[serde(rename = "tabs.closed")]
    TabsClosed(TargetOnlyParams),
    #[serde(rename = "tabs.crashed")]
    TabsCrashed(TargetOnlyParams),
    #[serde(rename = "sessions.sync")]
    SessionsSync(SessionSnapshot),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CdpEventParams {
    target_id: TargetId,
    method: String,
    #[serde(default = "empty_object")]
    params: Value,
    #[serde(default)]
    session_id: Option<String>,
}

/// Popups only: embedded drivers do not lend unscoped user tabs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TabsOpenedParams {
    target_id: TargetId,
    opener_target_id: TargetId,
    #[serde(default)]
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TargetOnlyParams {
    target_id: TargetId,
}

// ---------------------------------------------------------------------------
// In-memory session state & transport
// ---------------------------------------------------------------------------

/// Ephemeral, in-memory visibility and default-preference state reported by the embedded host.
/// Never persisted; cleared and marked `closed` on disconnect so a racing `sessions.sync` cannot repopulate it.
#[derive(Debug, Default)]
pub(crate) struct InAppSessions {
    pub(crate) closed: bool,
    pub(crate) prefer_in_app: bool,
    pub(crate) sessions: HashMap<SessionId, ScopeId>,
}

/// Multiplexed JSON-RPC transport for one connected `/in-app` WebSocket (no idle 0-tab liveness kill).
pub(crate) struct InAppTransport {
    rpc: WsRpc<DriverRpcError>,
    browser_events: broadcast::Sender<BrowserEvent>,
    tab_events: Mutex<HashMap<TargetId, Arc<broadcast::Sender<CdpEvent>>>>,
    capabilities: HashSet<InAppCapability>,
    sessions: Arc<RwLock<InAppSessions>>,
    relay: Weak<Relay>,
    reader: Mutex<Option<tokio::task::AbortHandle>>,
}

impl InAppTransport {
    /// Starts the transport and returns a `BrowserEvent` receiver subscribed before the reader task starts.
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
            rpc: WsRpc::new(handle, MAX_CANCELLED_OPENS),
            browser_events,
            tab_events: Mutex::new(HashMap::new()),
            capabilities,
            sessions,
            relay,
            reader: Mutex::new(None),
        });

        let weak = Arc::downgrade(&transport);
        let reader = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(transport) = weak.upgrade() else { return };
                match event {
                    WsEvent::Text(text) => match serde_json::from_str::<InboundFrame>(&text) {
                        Ok(frame) => transport.handle_frame(frame),
                        Err(error) => rlog!("in_app.frame_rejected", error = error.to_string()),
                    },
                    WsEvent::Pong => {}
                    WsEvent::Closed(_) => {
                        transport.mark_closed("In-app browser disconnected");
                        return;
                    }
                }
            }
            if let Some(transport) = weak.upgrade() {
                transport.mark_closed("In-app browser disconnected");
            }
        });
        *transport.reader.lock().unwrap_or_else(|p| p.into_inner()) = Some(reader.abort_handle());
        (transport, initial_rx)
    }

    pub(crate) fn close(&self, code: u16, reason: &str) {
        self.rpc.close_ws(code, reason);
        self.mark_closed(reason);
    }

    fn mark_closed(&self, reason: &str) {
        let Some(waiters) = self.rpc.close_pending() else { return };
        {
            let mut sessions = self.sessions.write().unwrap_or_else(|p| p.into_inner());
            sessions.closed = true;
            sessions.prefer_in_app = false;
            sessions.sessions.clear();
        }
        for (_, tx) in waiters {
            let _ = tx.send(Err(DriverRpcError::disconnected(reason, true)));
        }
        self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let _ = self.browser_events.send(BrowserEvent::Disconnected);
    }

    fn tab_channel(&self, target: &TargetId) -> Arc<broadcast::Sender<CdpEvent>> {
        let mut tabs = self.tab_events.lock().unwrap_or_else(|p| p.into_inner());
        tabs.entry(target.clone()).or_insert_with(|| Arc::new(broadcast::channel(TAB_EVENT_CAP).0)).clone()
    }

    fn remove_tab_channel(&self, target: &TargetId) {
        self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).remove(target);
    }

    fn handle_frame(&self, frame: InboundFrame) {
        match frame {
            InboundFrame::Reply(reply) => match self.rpc.take_reply(reply.id) {
                ReplySlot::Waiter(tx) => {
                    let outcome = match reply.error {
                        Some(err) => Err(err),
                        None => Ok(reply.result.unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(outcome);
                }
                ReplySlot::Cancelled if reply.error.is_none() => {
                    if let Some(opened) = reply.result.and_then(|v| serde_json::from_value::<TabsOpenResult>(v).ok())
                        && !opened.target_id.as_str().is_empty()
                    {
                        rlog!("in_app.orphan_open_closed", targetId = opened.target_id.as_str());
                        let req = OutboundRequest {
                            id: self.rpc.next_id(),
                            command: OutboundCommand::TabsClose(TabTargetParams {
                                target_id: &opened.target_id,
                                caller_session_id: None,
                            }),
                        };
                        let _ = self.rpc.try_send_json(&req);
                    }
                }
                ReplySlot::Cancelled | ReplySlot::Unknown => {}
            },
            InboundFrame::Event(event) => match event {
                InboundEvent::CdpEvent(ev) => {
                    let sender = self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).get(&ev.target_id).cloned();
                    if let Some(sender) = sender {
                        let session_id = ev.session_id.filter(|s| !s.is_empty());
                        let _ = sender.send(CdpEvent { method: ev.method, params: ev.params, session_id });
                    }
                }
                InboundEvent::TabsOpened(ev) => {
                    if ev.target_id.as_str().is_empty() || ev.opener_target_id.as_str().is_empty() {
                        return;
                    }
                    let _ = self.browser_events.send(BrowserEvent::TabOpened {
                        target: ev.target_id,
                        opener: Some(ev.opener_target_id),
                        url: ev.url,
                        lent: false,
                    });
                }
                InboundEvent::TabsClosed(ev) if !ev.target_id.as_str().is_empty() => {
                    self.remove_tab_channel(&ev.target_id);
                    let _ = self.browser_events.send(BrowserEvent::TabClosed { target: ev.target_id });
                }
                InboundEvent::TabsCrashed(ev) if !ev.target_id.as_str().is_empty() => {
                    let sender = self.tab_events.lock().unwrap_or_else(|p| p.into_inner()).get(&ev.target_id).cloned();
                    if let Some(sender) = sender {
                        let _ = sender.send(CdpEvent { method: "Inspector.targetCrashed".into(), params: json!({}), session_id: None });
                    }
                }
                InboundEvent::SessionsSync(snapshot) => {
                    {
                        let mut state = self.sessions.write().unwrap_or_else(|p| p.into_inner());
                        if state.closed {
                            return;
                        }
                        state.prefer_in_app = snapshot.prefer_in_app;
                        state.sessions = snapshot.sessions.0;
                    }
                    if let Some(relay) = self.relay.upgrade() {
                        relay.browsers_changed();
                    }
                }
                InboundEvent::TabsClosed(_) | InboundEvent::TabsCrashed(_) => {}
            },
        }
    }

    async fn call(&self, command: OutboundCommand<'_>, timeout: Duration) -> Result<Value, DriverRpcError> {
        let name = command.name();
        let track_cancel = matches!(command, OutboundCommand::TabsOpen(_));
        let outcome = self
            .rpc
            .call(
                |id| serde_json::to_string(&OutboundRequest { id, command }).expect("RPC request serializes"),
                timeout,
                track_cancel,
            )
            .await;
        match outcome {
            RpcOutcome::Reply(result) => result,
            RpcOutcome::Closed { interrupted } => Err(DriverRpcError::disconnected("In-app browser is not connected", interrupted)),
            RpcOutcome::Overloaded => Err(DriverRpcError {
                code: ErrorCode::Overloaded,
                message: "in-app browser send queue is full".into(),
                interrupted: false,
                ms: None,
            }),
            RpcOutcome::Timeout => {
                let ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
                Err(DriverRpcError {
                    code: ErrorCode::Timeout,
                    message: format!("{name} did not answer within {ms} ms"),
                    interrupted: false,
                    ms: Some(ms),
                })
            }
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

/// Resolves the caller session to forward on an embedded-driver command.
/// Only `Caller::Internal` may omit it; any other caller without a valid OpenCode session fails closed.
fn require_caller_session(caller: &Caller) -> Result<Option<SessionId>, &'static str> {
    match caller {
        Caller::Internal => Ok(None),
        Caller::External { .. } => caller
            .session_id()
            .cloned()
            .map(Some)
            .ok_or("browse blocked in-app operation: an OpenCode session (OpenCode-Browser-Session) is required"),
    }
}

// ---------------------------------------------------------------------------
// Cdp + BrowserDriver implementations
// ---------------------------------------------------------------------------

struct InAppTabCdp {
    transport: Arc<InAppTransport>,
    target: TargetId,
    events: Weak<broadcast::Sender<CdpEvent>>,
}

impl InAppTabCdp {
    fn is_read_only_for(&self, caller: &Caller, method: &str) -> bool {
        if caller.is_internal() {
            return false;
        }
        let Some(relay) = self.transport.relay.upgrade() else { return true };
        let st = relay.st();
        let Some(tab) = st.tabs.values().find(|t| t.link_key() == DRIVER_KEY && t.target_id() == self.target.as_str()) else {
            return false;
        };
        tab.options.read_only && !(method == "Page.navigate" && tab.nav_seq == 0 && !crate::tabs::real_url(&tab.url))
    }

    fn page_urls(&self) -> Vec<String> {
        let Some(relay) = self.transport.relay.upgrade() else { return Vec::new() };
        let st = relay.st();
        let Some(me) = st.tabs.values().find(|t| t.link_key() == DRIVER_KEY && t.target_id() == self.target.as_str()) else {
            return Vec::new();
        };
        let (scope, group, my_id) = (me.scope(), me.options.group.clone(), me.id());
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
        let caller = crate::serve::caller();
        let caller_session = require_caller_session(&caller).map_err(|msg| CdpError::Protocol(msg.to_string()))?;
        let params = if params.is_null() { json!({}) } else { params };
        let policy = GuardPolicy::from_env(self.is_read_only_for(&caller, method), true);
        if let Some(refusal) = crate::guardrails::guard_with(method, &params, policy, &|| self.page_urls()) {
            return Err(CdpError::Protocol(refusal));
        }
        let cmd = OutboundCommand::CdpSend(CdpSendParams {
            target_id: &self.target,
            method,
            params: &params,
            session_id,
            caller_session_id: caller_session.as_ref(),
        });
        let result = self.transport.call(cmd, RPC_TIMEOUT).await.map_err(DriverRpcError::into_cdp_error)?;
        Ok(crate::guardrails::scope_result(method, result, &|| self.page_urls()))
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.upgrade().map_or_else(|| broadcast::channel(1).1, |sender| sender.subscribe())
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
                id: DRIVER_ID.into(),
                name: DRIVER_NAME.into(),
                protocol: DRIVER_PROTOCOL.into(),
                transport: DRIVER_TRANSPORT.into(),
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
        let caller = crate::serve::caller();
        let Some(session_id) = caller.session_id() else {
            return Err(DriverError::Refused(
                "browse blocked opening an in-app tab: an OpenCode session (OpenCode-Browser-Session) is required".into(),
            ));
        };
        let allowed = {
            let state = self.transport.sessions.read().unwrap_or_else(|p| p.into_inner());
            !state.closed && state.sessions.contains_key(session_id)
        };
        if !allowed {
            return Err(DriverError::Refused(
                "browse blocked opening an in-app tab: this session is not open in OpenCode Desktop".into(),
            ));
        }
        let cmd = OutboundCommand::TabsOpen(TabsOpenParams { options: opts, session_id, url });
        let raw = self.transport.call(cmd, OPEN_TIMEOUT).await.map_err(DriverRpcError::into_driver_error)?;
        let opened: TabsOpenResult = serde_json::from_value(raw)
            .map_err(|_| DriverError::Protocol("tabs.open did not return a valid targetId".into()))?;
        if opened.target_id.as_str().is_empty() {
            return Err(DriverError::Protocol("tabs.open returned an empty targetId".into()));
        }
        let _ = self.transport.tab_channel(&opened.target_id);
        Ok(opened.target_id)
    }

    async fn close(&self, target: &TargetId) -> DriverResult<()> {
        let caller_session = require_caller_session(&crate::serve::caller()).map_err(|m| DriverError::Refused(m.into()))?;
        let cmd = OutboundCommand::TabsClose(TabTargetParams { target_id: target, caller_session_id: caller_session.as_ref() });
        match self.transport.call(cmd, RPC_TIMEOUT).await {
            Ok(_) => {
                self.transport.remove_tab_channel(target);
                Ok(())
            }
            Err(err) if err.code == ErrorCode::MissingTab => {
                self.transport.remove_tab_channel(target);
                Ok(())
            }
            // Keep the tab's CDP event channel intact if the host refused the close (e.g. wrong session).
            Err(err) => Err(err.into_driver_error()),
        }
    }

    async fn release(&self, target: &TargetId) -> DriverResult<()> {
        let caller_session = require_caller_session(&crate::serve::caller()).map_err(|m| DriverError::Refused(m.into()))?;
        let cmd = OutboundCommand::TabsRelease(TabTargetParams { target_id: target, caller_session_id: caller_session.as_ref() });
        match self.transport.call(cmd, RPC_TIMEOUT).await {
            Ok(_) => {
                self.transport.remove_tab_channel(target);
                Ok(())
            }
            Err(err) if matches!(err.code, ErrorCode::Unsupported | ErrorCode::MissingTab) => {
                self.transport.remove_tab_channel(target);
                Ok(())
            }
            Err(err) => Err(err.into_driver_error()),
        }
    }

    async fn focus(&self, target: &TargetId) -> DriverResult<()> {
        if !self.transport.capabilities.contains(&InAppCapability::TabsFocus) {
            return Err(DriverError::Unsupported("focus"));
        }
        let caller_session = require_caller_session(&crate::serve::caller()).map_err(|m| DriverError::Refused(m.into()))?;
        let cmd = OutboundCommand::TabsFocus(TabTargetParams { target_id: target, caller_session_id: caller_session.as_ref() });
        self.transport.call(cmd, FOCUS_TIMEOUT).await.map(|_| ()).map_err(DriverRpcError::into_driver_error)
    }

    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        if self.transport.rpc.is_closed() {
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }
        let sender = self.transport.tab_channel(target);
        let cdp: Arc<dyn Cdp> = Arc::new(InAppTabCdp {
            transport: self.transport.clone(),
            target: target.clone(),
            events: Arc::downgrade(&sender),
        });
        Ok(CdpTabDriver::new(cdp))
    }

    async fn shutdown(&self) {
        self.transport.close(1000, "Relay closed in-app driver");
    }
}

/// Closes only the transport bound to `entry` with close code 4007 under `in_app_lock`.
pub(crate) async fn close_for_user_disconnect(relay: &Relay, entry: &DriverEntry) {
    let _guard = relay.in_app_lock.lock().await;
    entry.close_embedded(CLOSE_USER_DISCONNECT, "Disconnected by user");
}

#[cfg(test)]
pub(crate) async fn send_cdp_for_test(
    entry: &DriverEntry,
    target: &TargetId,
    method: &str,
    params: Value,
    cdp_session_id: Option<&str>,
) -> Result<Value, CdpError> {
    let transport = entry.embedded_transport().ok_or(CdpError::Disconnected)?;
    let sender = transport.tab_channel(target);
    let cdp = InAppTabCdp { transport, target: target.clone(), events: Arc::downgrade(&sender) };
    cdp.send(method, params, cdp_session_id).await
}

// ---------------------------------------------------------------------------
// Handshake & registration
// ---------------------------------------------------------------------------

async fn close_raw<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, code: u16, reason: &str) {
    let _ = tokio::time::timeout(Duration::from_millis(500), ws.close(Some(WsHandle::close_frame(code, reason)))).await;
    let _ = tokio::time::timeout(Duration::from_millis(500), ws.flush()).await;
}

/// Runs the `/in-app` hello handshake and registers the driver on an already-authenticated loopback socket.
pub(crate) async fn run<S>(relay: Arc<Relay>, mut ws: WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let first = tokio::time::timeout(HELLO_TIMEOUT, async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(Message::Text(text)) => return Some(text),
                Ok(Message::Ping(_) | Message::Pong(_)) => continue,
                _ => return None,
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let Some(text) = first else {
        close_raw(&mut ws, CLOSE_HELLO_OR_LIVENESS, "Expected hello message").await;
        return;
    };
    let params = match serde_json::from_str::<HelloFrame>(&text) {
        Ok(HelloFrame::Hello(params)) if params.driver_version == DRIVER_VERSION => params,
        Ok(HelloFrame::Hello(_)) => {
            close_raw(&mut ws, CLOSE_INCOMPATIBLE, &format!("Incompatible driverVersion (relay speaks {DRIVER_VERSION})")).await;
            return;
        }
        Err(error) => {
            let is_hello = serde_json::from_str::<MethodProbe>(&text).is_ok_and(|p| p.method == "hello");
            if is_hello {
                rlog!("in_app.hello_rejected", error = error.to_string());
                close_raw(&mut ws, CLOSE_INCOMPATIBLE, &format!("Invalid or incompatible hello (relay speaks driverVersion {DRIVER_VERSION})")).await;
            } else {
                close_raw(&mut ws, CLOSE_HELLO_OR_LIVENESS, "Expected hello message").await;
            }
            return;
        }
    };

    let version = params
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= MAX_DRIVER_VERSION_LEN && !v.chars().any(char::is_control))
        .map(str::to_string);
    let sessions = Arc::new(RwLock::new(InAppSessions {
        closed: false,
        prefer_in_app: params.prefer_in_app,
        sessions: params.sessions.0,
    }));
    let (transport, events) = InAppTransport::from_ws(ws, params.capabilities, sessions, Arc::downgrade(&relay));
    if let Err(error) = register(&relay, transport.clone(), events, version, params.url_source).await {
        rlog!("in_app.register_failed", error = error.to_string());
        transport.close(1011, "Could not register in-app driver");
    }
}

async fn register(
    relay: &Arc<Relay>,
    transport: Arc<InAppTransport>,
    events: broadcast::Receiver<BrowserEvent>,
    version: Option<String>,
    url_source: UrlSource,
) -> anyhow::Result<Arc<DriverEntry>> {
    let _guard = relay.in_app_lock.lock().await;
    if relay.is_stopping() {
        anyhow::bail!("the relay is stopping");
    }
    if transport.rpc.is_closed() {
        anyhow::bail!("in-app socket closed before registration");
    }
    let existing = relay.st().drivers.iter().find(|d| d.is_embedded()).cloned();
    if let Some(existing) = existing {
        existing.close_embedded(CLOSE_REPLACED, "In-app driver replaced");
        relay.disconnect_driver_after_transport_close(&existing, false).await;
    }
    if transport.rpc.is_closed() {
        anyhow::bail!("in-app socket closed while replacing previous driver");
    }

    let driver: Arc<dyn BrowserDriver> = InAppBrowserDriver::new(transport.clone());
    let endpoint = Some(format!("ws://127.0.0.1:{}{DRIVER_ROUTE}", relay.port));
    let kind = DriverKind::Embedded {
        transport: Arc::downgrade(&transport),
        sessions: transport.sessions.clone(),
        url_source,
        allow_file_urls: true,
    };
    let relay_version = relay.version.clone();
    relay
        .register_driver_inner(
            driver,
            events,
            DRIVER_KEY.into(),
            DRIVER_NAME.into(),
            version,
            endpoint,
            true,
            kind,
            |entry| {
                if transport.rpc.is_closed() {
                    return Err("in-app socket closed before publish");
                }
                let ready = RelayReadyFrame {
                    kind: "event",
                    event: "relay.ready",
                    params: RelayReadyParams {
                        browser_id: &entry.id,
                        browser_name: &entry.name,
                        driver_version: DRIVER_VERSION,
                        relay_version: &relay_version,
                    },
                };
                transport.rpc.try_send_json(&ready).map_err(|_| "could not send relay.ready")
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use browse_core::driver_protocol_gen::{DRIVER_CAPABILITIES, DRIVER_ERROR_CODES, DRIVER_URL_SOURCES};

    fn names<T: Serialize>(items: &[T]) -> Vec<String> {
        items.iter().map(|i| serde_json::to_value(i).unwrap().as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn wire_enums_match_driver_protocol_json() {
        let errors = [
            ErrorCode::MissingTab,
            ErrorCode::Unattachable,
            ErrorCode::Detached,
            ErrorCode::Timeout,
            ErrorCode::Crashed,
            ErrorCode::Disconnected,
            ErrorCode::Overloaded,
            ErrorCode::Unsupported,
            ErrorCode::Refused,
            ErrorCode::Protocol,
        ];
        assert_eq!(names(&errors).iter().map(String::as_str).collect::<Vec<_>>(), DRIVER_ERROR_CODES);
        assert_eq!(names(&[InAppCapability::TabsFocus]).iter().map(String::as_str).collect::<Vec<_>>(), DRIVER_CAPABILITIES);
        assert_eq!(names(&[UrlSource::LocationHref, UrlSource::FrameTree]).iter().map(String::as_str).collect::<Vec<_>>(), DRIVER_URL_SOURCES);
    }
}
