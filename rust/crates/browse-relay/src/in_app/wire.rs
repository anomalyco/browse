//! Version 1 of the in-app wire protocol: what a host sends, decoded in two stages so a broken reply still fails the
//! call it answers, and what the relay sends back.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use browse_cdp::CdpEvent;
use browse_core::wire_error::{NextStep, replace_retry_clauses};
use browse_core::{ScopeId, SessionId, TabOptions, TargetId};
use serde::de::{DeserializeOwned, Error as _, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use crate::config::{IN_APP, IN_APP_NAME};

pub(super) const DRIVER_VERSION: u32 = 1;
pub(super) const MAX_SESSIONS: usize = 16_384;
const MAX_VERSION: usize = 128;

// ---- Sessions and hello ----

type Sessions = HashMap<SessionId, ScopeId>;

fn capped<E: serde::de::Error>(seen: &mut usize) -> Result<(), E> {
    *seen += 1;
    if *seen > MAX_SESSIONS { Err(E::custom(format_args!("more than {MAX_SESSIONS} sessions"))) } else { Ok(()) }
}

/// The host's open sessions: a map from each to its scope, or a list whose scopes come separately in `roots`.
/// Read entry by entry, stopping past the cap.
enum SessionMap {
    Scoped(Sessions),
    Listed(Vec<SessionId>),
}

impl<'de> Deserialize<'de> for SessionMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Capped;
        impl<'de> Visitor<'de> for Capped {
            type Value = SessionMap;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a map of session ids to scope ids")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<SessionMap, A::Error> {
                let (mut sessions, mut seen) = (Sessions::new(), 0);
                while let Some((session, scope)) = map.next_entry()? {
                    capped(&mut seen)?;
                    sessions.insert(session, scope);
                }
                Ok(SessionMap::Scoped(sessions))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut list: A) -> Result<SessionMap, A::Error> {
                let (mut sessions, mut seen) = (Vec::new(), 0);
                while let Some(session) = list.next_element()? {
                    capped(&mut seen)?;
                    sessions.push(session);
                }
                Ok(SessionMap::Listed(sessions))
            }
        }
        deserializer.deserialize_any(Capped)
    }
}

/// Only consulted beside a list of sessions; otherwise it is an unknown field like any other.
fn sessions(map: Option<SessionMap>, roots: Option<Value>) -> Result<Sessions, String> {
    match map {
        None => Ok(Sessions::new()),
        Some(SessionMap::Scoped(sessions)) => Ok(sessions),
        Some(SessionMap::Listed(list)) => {
            let mut roots = match roots.filter(|roots| !roots.is_null()).map(serde_json::from_value) {
                None => Sessions::new(),
                Some(Ok(SessionMap::Scoped(roots))) => roots,
                Some(Ok(SessionMap::Listed(_))) => return Err("roots must map session ids to scope ids".into()),
                Some(Err(error)) => return Err(error.to_string()),
            };
            // A listed session without a root is a scope of its own.
            list.into_iter()
                .map(|session| {
                    let scope = match roots.remove(&session) {
                        Some(scope) => scope,
                        None => ScopeId::parse(session.as_str()).map_err(|error| error.to_string())?,
                    };
                    Ok((session, scope))
                })
                .collect()
        }
    }
}

/// Every session the host has open, and whether it wants new tabs by default.
#[derive(Debug, Default, PartialEq)]
pub(super) struct SessionSync {
    pub prefer_in_app: bool,
    pub sessions: Sessions,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct SyncParams {
    prefer_in_app: bool,
    sessions: Option<SessionMap>,
    roots: Option<Value>,
}

impl SyncParams {
    fn parse(self) -> Result<SessionSync, String> {
        Ok(SessionSync { prefer_in_app: self.prefer_in_app, sessions: sessions(self.sessions, self.roots)? })
    }

    /// Unlike in hello, an update must list its sessions: taking its absence for none would close every pane.
    fn update(self) -> Result<SessionSync, String> {
        if self.sessions.is_none() { Err("missing field `sessions`".into()) } else { self.parse() }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum UrlSource {
    #[default]
    LocationHref,
    FrameTree,
}

/// What this host offers, fixed for its connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Features {
    pub focus: bool,
    pub url_source: UrlSource,
}

#[derive(Debug)]
pub(super) struct Hello {
    pub version: Option<String>,
    pub features: Features,
    pub sync: SessionSync,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HelloError {
    NotHello,
    Incompatible(String),
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct HelloParams {
    version: Option<Value>,
    capabilities: Vec<String>,
    url_source: UrlSource,
    #[serde(flatten)]
    sync: SyncParams,
}

fn sanitize_version(raw: &str) -> Option<String> {
    let version = raw.trim();
    (!version.is_empty() && version.len() <= MAX_VERSION && !version.chars().any(char::is_control)).then(|| version.to_string())
}

impl Hello {
    pub(super) fn decode(text: &str) -> Result<Self, HelloError> {
        let mut frame = object(text).map_err(|_| HelloError::NotHello)?;
        if frame.get("method").and_then(Value::as_str) != Some("hello") {
            return Err(HelloError::NotHello);
        }
        let params = frame.remove("params").filter(Value::is_object).ok_or_else(|| HelloError::Incompatible("hello needs params".into()))?;
        // The version first: a newer host's other fields may not read as ours.
        match params.get("driverVersion").map(u32::deserialize) {
            Some(Ok(DRIVER_VERSION)) => {}
            Some(Ok(other)) => return Err(HelloError::Incompatible(format!("driverVersion {other} is not supported; this relay speaks {DRIVER_VERSION}"))),
            _ => return Err(HelloError::Incompatible("hello needs a numeric driverVersion".into())),
        }
        let params: HelloParams = parse(params).map_err(HelloError::Incompatible)?;
        Ok(Self {
            version: params.version.as_ref().and_then(Value::as_str).and_then(sanitize_version),
            features: Features {
                // Some hosts spell the capability like the call it enables.
                focus: params.capabilities.iter().any(|c| matches!(c.as_str(), "tabs-focus" | "tabs.focus")),
                url_source: params.url_source,
            },
            sync: params.sync.parse().map_err(HelloError::Incompatible)?,
        })
    }
}

// ---- Errors ----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ErrorCode {
    /// Some hosts answer `closed` for a tab that went away mid-call.
    #[serde(alias = "closed")]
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(super) struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    /// The command was cut off midway and may have run.
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub ms: Option<u64>,
}

impl RpcError {
    pub(super) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), interrupted: false, ms: None }
    }

    pub(super) fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Protocol, message)
    }

    pub(super) fn closed() -> Self {
        Self::new(ErrorCode::MissingTab, "The in-app tab is closed")
    }

    pub(super) fn disconnected(interrupted: bool) -> Self {
        Self { interrupted, ..Self::new(ErrorCode::Disconnected, "The in-app browser disconnected") }
    }

    pub(super) fn timeout(method: &str, after: Duration) -> Self {
        let ms = u64::try_from(after.as_millis()).unwrap_or(u64::MAX);
        Self { ms: Some(ms), ..Self::new(ErrorCode::Timeout, format!("{method} did not answer within {ms} ms")) }
    }

    pub(super) fn waited(&self, default: Duration) -> Duration {
        self.ms.filter(|ms| *ms > 0).map_or(default, Duration::from_millis)
    }

    /// A timeout already says the outcome is unknown; every other command cut off midway says so here.
    pub(super) fn cut_off(&self) -> Option<String> {
        (self.interrupted && self.code != ErrorCode::Timeout).then(|| {
            let cause = replace_retry_clauses(&self.message, NextStep::CheckFirst.clause());
            format!("Command was cut off ({cause}) and may already have run. Check the page before sending it again.")
        })
    }

    pub(super) fn overloaded(message: &str) -> Self {
        Self::new(ErrorCode::Overloaded, message)
    }
}

// ---- Inbound ----

pub(super) type Reply = Result<Value, RpcError>;

#[derive(Debug)]
pub(super) enum InboundFrame {
    Reply { id: u64, reply: Reply },
    Event(Event),
}

#[derive(Debug)]
pub(super) enum Event {
    Sessions(SessionSync),
    Cdp { target: TargetId, event: CdpEvent },
    Opened { target: TargetId, opener: TargetId, url: String },
    Closed(TargetId),
    Crashed(TargetId),
    Detached(TargetId),
}

fn object(text: &str) -> Result<Map<String, Value>, String> {
    serde_json::from_str(text).map_err(|error| error.to_string())
}

/// Structs also deserialize from arrays; on the wire they are objects only.
fn parse<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    if !value.is_object() {
        return Err("expected an object".into());
    }
    serde_json::from_value(value).map_err(|error| error.to_string())
}

fn target<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TargetId, D::Error> {
    let id = String::deserialize(deserializer)?;
    if id.is_empty() { Err(D::Error::custom("empty target id")) } else { Ok(id.into()) }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetParams {
    #[serde(deserialize_with = "target")]
    target_id: TargetId,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenedParams {
    #[serde(deserialize_with = "target")]
    target_id: TargetId,
    #[serde(deserialize_with = "target")]
    opener_target_id: TargetId,
    url: Option<String>,
    #[serde(default)]
    lent: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CdpParams {
    #[serde(deserialize_with = "target")]
    target_id: TargetId,
    method: String,
    params: Option<Map<String, Value>>,
    session_id: Option<String>,
}

/// The target a `tabs.open` reply names.
pub(super) fn opened(reply: Reply) -> Result<TargetId, RpcError> {
    parse::<TargetParams>(reply?).map(|params| params.target_id).map_err(|error| RpcError::protocol(format!("Malformed tabs.open reply: {error}")))
}

impl InboundFrame {
    /// `Err` for a frame nobody waits on that can't be used. A reply with an id always decodes.
    pub(super) fn decode(text: &str) -> Result<Self, String> {
        let mut frame = object(text)?;
        if let Some(id) = frame.get("id") {
            let id = id.as_u64().ok_or("id is not an unsigned integer")?;
            return Ok(Self::Reply { id, reply: decode_reply(frame) });
        }
        if frame.get("type").is_some_and(|kind| kind != "event") {
            return Err("unknown frame type".into());
        }
        let Some(Value::String(name)) = frame.remove("event") else { return Err("neither a reply nor an event".into()) };
        let params = frame.remove("params").unwrap_or(Value::Null);
        let one = |params| parse::<TargetParams>(params).map(|params| params.target_id);
        Ok(Self::Event(match name.as_str() {
            "sessions.sync" => Event::Sessions(parse::<SyncParams>(params)?.update()?),
            "cdp.event" => {
                let p: CdpParams = parse(params)?;
                let event = CdpEvent { method: p.method, params: Value::Object(p.params.unwrap_or_default()), session_id: p.session_id.filter(|s| !s.is_empty()) };
                Event::Cdp { target: p.target_id, event }
            }
            "tabs.opened" => {
                let p: OpenedParams = parse(params)?;
                if p.lent {
                    return Err("in-app tabs can't be lent".into());
                }
                Event::Opened { target: p.target_id, opener: p.opener_target_id, url: p.url.unwrap_or_default() }
            }
            "tabs.closed" => Event::Closed(one(params)?),
            "tabs.crashed" => Event::Crashed(one(params)?),
            "tabs.detached" => Event::Detached(one(params)?),
            other => return Err(format!("unknown event {}", other.chars().take(64).collect::<String>())),
        }))
    }
}

fn decode_reply(mut frame: Map<String, Value>) -> Reply {
    let malformed = |why: &str| Err(RpcError::protocol(format!("Malformed reply from the in-app browser: {why}")));
    if frame.contains_key("event") {
        return malformed("it is also an event");
    }
    match (frame.remove("result"), frame.remove("error").filter(|error| !error.is_null())) {
        (Some(result), None) => Ok(result),
        (None, Some(error)) => match parse(error) {
            Ok(error) => Err(error),
            Err(why) => malformed(&why),
        },
        (Some(_), Some(_)) => malformed("it has both result and error"),
        (None, None) => malformed("it has neither result nor error"),
    }
}

// ---- Outbound ----

pub(super) fn ready(relay_version: &str) -> String {
    let params = json!({ "browserId": IN_APP, "browserName": IN_APP_NAME, "driverVersion": DRIVER_VERSION, "relayVersion": relay_version });
    json!({ "type": "event", "event": "relay.ready", "params": params }).to_string()
}

/// A call to the host. The relay has already checked who may make it, so none names a calling session for a tab.
#[derive(Debug, Clone)]
pub(super) enum Rpc<'a> {
    Open { session: &'a SessionId, options: &'a TabOptions },
    Close(TargetId),
    Release(TargetId),
    Focus(&'a TargetId),
    Cdp { target: &'a TargetId, method: &'a str, params: Value, child: Option<&'a str> },
}

impl Rpc<'_> {
    pub(super) fn method(&self) -> &'static str {
        match self {
            Self::Open { .. } => "tabs.open",
            Self::Close(_) => "tabs.close",
            Self::Release(_) => "tabs.release",
            Self::Focus(_) => "tabs.focus",
            Self::Cdp { .. } => "cdp.send",
        }
    }

    pub(super) fn encode(&self, id: u64) -> String {
        let params = match self {
            Self::Open { session, options } => json!({ "sessionId": session, "options": options }),
            Self::Close(target) | Self::Release(target) => json!({ "targetId": target }),
            Self::Focus(target) => json!({ "targetId": target }),
            Self::Cdp { target, method, params, child } => {
                let mut call = json!({ "targetId": target, "method": method, "params": if params.is_null() { json!({}) } else { params.clone() } });
                if let Some(child) = child {
                    call["sessionId"] = (*child).into();
                }
                call
            }
        };
        json!({ "id": id, "method": self.method(), "params": params }).to_string()
    }
}
