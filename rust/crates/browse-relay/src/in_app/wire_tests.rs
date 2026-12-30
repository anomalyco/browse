//! The `/in-app` route, its handshake, how frames decode, and what each error code becomes.

use browse_cdp::{Cdp, CdpError};
use browse_core::ws::{SendError, WRITE_TIMEOUT, WsActor, WsEvents, WsHandle};
use browse_core::{BrowserDriver, CloseReason, DriverError, SessionId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::cdp::{InAppTabCdp, normalize};
use super::driver::InAppPane;
use super::testing::*;
use super::transport::{PaneLink, Transport};
use super::wire::{ErrorCode, Event, Features, Hello, HelloError, InboundFrame, MAX_SESSIONS, Rpc, RpcError, SessionSync, UrlSource};
use crate::relay::PaneDriver;
// ---- A bare transport ----

fn pane() -> PaneId {
    PaneId(std::num::NonZeroU32::MIN)
}

/// A live transport for one pane, without a relay.
struct Wire {
    t: Arc<Transport>,
    ws: WsHandle,
    peer: Socket,
    events: Option<WsEvents>,
}

impl Wire {
    async fn new() -> Self {
        let mut wire = Self::unread(1 << 20).await;
        wire.start();
        wire
    }

    /// Frames from the peer queue up until [Self::start].
    async fn unread(buffer: usize) -> Self {
        let (server, mut peer) = pair(buffer).await;
        let (ws, events) = WsActor::spawn(server, WRITE_TIMEOUT);
        let t = Transport::new(ws.clone(), SessionSync::default());
        t.go_live("{}".into()).unwrap();
        t.with_panes(|panes| panes.insert(pane(), PaneLink { events: tokio::sync::broadcast::channel(16).0, revoked: Default::default(), fallback: None }));
        next(&mut peer).await;
        Self { t, ws, peer, events: Some(events) }
    }

    fn start(&mut self) {
        let (t, events) = (self.t.clone(), self.events.take().unwrap());
        tokio::spawn(async move { t.read(events, |_| {}).await });
    }

    async fn reply(&mut self, id: &Value, result: Value) {
        send(&mut self.peer, json!({ "id": id, "result": result })).await;
    }

    async fn emit(&mut self, name: &str, params: Value) {
        send(&mut self.peer, event(name, params)).await;
    }

    /// Starts an open and returns it with its call's id.
    async fn opening(&mut self) -> (Opening, Value) {
        let mut open = Opening::start(&self.t);
        assert!(open.now_or_never().is_none());
        (open, next(&mut self.peer).await["id"].clone())
    }

    /// Opens `target` without attaching it.
    async fn open(&mut self, target: &str) -> TargetId {
        let (open, id) = self.opening().await;
        self.reply(&id, json!({ "targetId": target })).await;
        open.0.await.unwrap()
    }

    async fn cdp(&mut self, target: &str) -> InAppTabCdp {
        let target = self.open(target).await;
        let events = self.t.attach(pane(), &target).unwrap();
        InAppTabCdp { transport: self.t.clone(), relay: Default::default(), pane: pane(), target, revoked: Default::default(), events }
    }

    /// Fills the outbound queue; it drains only once the socket's writer runs.
    fn saturate(&self, filler: &str) {
        while let Ok(()) = self.ws.try_send_text(filler.to_string()) {}
        assert_eq!(self.ws.try_send_ping(), Err(SendError::Full));
    }

    /// The next frame past any filler.
    async fn after_filler(&mut self) -> Value {
        loop {
            let frame = next(&mut self.peer).await;
            if !frame.is_null() {
                return frame;
            }
        }
    }

    /// Returns once the transport has handled everything sent so far.
    async fn barrier(&mut self) {
        let target = self.open("barrier").await;
        self.t.forget(pane(), &target);
    }
}

type OpenFuture = std::pin::Pin<Box<dyn Future<Output = Result<TargetId, RpcError>> + Send>>;

/// An open the test polls, or drops, itself.
struct Opening(OpenFuture);

impl Opening {
    fn start(t: &Arc<Transport>) -> Self {
        let t = t.clone();
        Self(Box::pin(async move { t.open(pane(), &"s".parse::<SessionId>().unwrap(), &TabOptions::default(), Duration::from_secs(60)).await }))
    }

    fn now_or_never(&mut self) -> Option<Result<TargetId, RpcError>> {
        (&mut self.0).now_or_never()
    }
}

// ---- Route and handshake ----

#[tokio::test]
async fn only_a_local_get_with_the_token_and_no_origin_opens_the_route() {
    let rig = Rig::new().await;
    let auth = rig.auth();
    let with = |extra: &[u8]| [auth.as_slice(), extra].concat();
    assert_eq!(rig.exchange(rig.served_as("192.0.2.7:5000"), "GET", "/in-app", &auth, "").await.0, 404);
    for method in ["POST", "PUT", "DELETE"] {
        assert_eq!(rig.raw(method, "/in-app", &auth).await, 405, "{method}");
    }
    assert_eq!(rig.raw("GET", "/in-app", b"").await, 401);
    assert_eq!(rig.raw("GET", "/in-app", b"Authorization: Bearer wrong\r\n").await, 401);
    for name in ["token", "opencodeBrowserToken", "access_token"] {
        assert_eq!(rig.raw("GET", &format!("/in-app?{name}={}", rig.relay.token), b"").await, 401, "{name}");
    }
    for origin in [b"https://example.com".as_slice(), b"null", b"", b"\xff\xfe\xfd"] {
        assert_eq!(rig.raw("GET", "/in-app", &with(&[b"Origin: ".as_slice(), origin, b"\r\n"].concat())).await, 403, "{origin:?}");
    }
    assert_eq!(rig.raw("GET", "/in-app", &auth).await, 400, "a WebSocket upgrade is required");

    let mut ws = rig.websocket().await;
    send(&mut ws, hello_with(json!({ "a": "a" }), "unknownField", json!({ "x": 1 }))).await;
    let ready = json!({ "browserId": "in-app", "browserName": "OpenCode Desktop (in-app)", "driverVersion": 1, "relayVersion": "9.9.9" });
    assert_eq!(next(&mut ws).await, event("relay.ready", ready));
    let host = Host::serve(ws, rig.relay.clone());
    assert!(rig.pane("a").is_some());

    rig.relay.stop();
    assert_eq!(rig.exchange(rig.served_as("127.0.0.1:5000"), "GET", "/in-app", &auth, "").await.0, 503);
    assert_eq!(host.closed_with().await, 1000);
}

fn many(n: usize) -> Value {
    Value::Object((0..n).map(|i| (format!("s{i}"), json!("r"))).collect())
}

fn decode(params: Value) -> Result<Hello, HelloError> {
    Hello::decode(&json!({ "method": "hello", "params": params }).to_string())
}

#[tokio::test(start_paused = true)]
async fn a_missing_or_incompatible_hello_is_turned_away() {
    let rig = Rig::new().await;
    let (mut silent, _) = rig.dial().await;
    let began = Instant::now();
    assert_eq!(next(&mut silent).await["close"], 4002);
    assert!(began.elapsed() >= Duration::from_secs(10));

    let (mut quiet, _) = rig.dial().await;
    send(&mut quiet, hello(json!({}))).await;
    let began = Instant::now();
    sleep(Duration::from_millis(1600)).await; // Reading sooner would answer the ping.
    assert_eq!(next(&mut quiet).await["close"], 4002);
    assert!(began.elapsed() < Duration::from_secs(5));

    let (mut gone, served) = rig.dial().await;
    gone.close(None).await.unwrap();
    served.await.unwrap();

    let hello_of = |params: Value| json!({ "method": "hello", "params": params });
    for (first, code) in [
        (json!({}), 4002),
        (event("sessions.sync", json!({ "sessions": {} })), 4002),
        (json!({ "method": "hello" }), 4003),
        (hello_of(json!({})), 4003),
        (hello_of(json!({ "driverVersion": 2, "sessions": 5 })), 4003),
        (hello_of(json!({ "driverVersion": "1" })), 4003),
        (hello_of(json!({ "driverVersion": 1, "sessions": many(MAX_SESSIONS + 1) })), 4003),
        (hello_of(json!({ "driverVersion": 1, "sessions": { "bad id": "r" } })), 4003),
        (hello_of(json!({ "driverVersion": 1, "sessions": [] })), 4003),
        (hello_of(json!({ "driverVersion": 1, "sessions": null })), 4003),
        (hello_of(json!({ "driverVersion": 1, "version": 3 })), 4003),
    ] {
        let (mut ws, served) = rig.dial().await;
        send(&mut ws, first.clone()).await;
        assert_eq!(next(&mut ws).await["close"], code, "{}", &first.to_string()[..first.to_string().len().min(120)]);
        served.await.unwrap();
        assert!(rig.relay.st().pane_registry.host.is_none());
    }
}

#[test]
fn hello_defaults_limits_and_extras() {
    let bare = decode(json!({ "driverVersion": 1 })).unwrap();
    assert_eq!((bare.version, bare.features, bare.sync), (None, Features::default(), SessionSync::default()));
    assert_eq!(Features::default(), Features { focus: false, url_source: UrlSource::LocationHref });

    let full = Hello::decode(&hello_with(json!({ "a": "r" }), "roots", json!(7)).to_string()).unwrap();
    assert_eq!(full.version.as_deref(), Some("2.0"));
    assert_eq!(full.features, Features { focus: true, url_source: UrlSource::FrameTree });
    assert!(full.sync.prefer_in_app && full.sync.sessions["a"].as_str() == "r");

    let version = |v: Value| decode(json!({ "driverVersion": 1, "version": v })).unwrap().version;
    assert_eq!(version(json!("x".repeat(128))), Some("x".repeat(128)));
    for dropped in [json!("x".repeat(129)), json!("a\u{7}b"), json!("  "), json!(null)] {
        assert_eq!(version(dropped), None);
    }
    assert_eq!(decode(json!({ "driverVersion": 1, "sessions": many(MAX_SESSIONS) })).unwrap().sync.sessions.len(), MAX_SESSIONS);
    for bad in [json!({ "": "r" }), json!({ "a": "" }), json!({ "a": "b/c" }), json!({ "x".repeat(129): "r" }), json!({ "a": 1 }), json!([]), json!(["a"]), json!(null)] {
        assert!(matches!(decode(json!({ "driverVersion": 1, "sessions": bad })), Err(HelloError::Incompatible(_))), "{bad}");
    }
    for bad in [json!(3), json!(true), json!(["1"]), json!({})] {
        assert!(matches!(decode(json!({ "driverVersion": 1, "version": bad })), Err(HelloError::Incompatible(_))), "{bad}");
    }
    assert_eq!(Hello::decode("nonsense").unwrap_err(), HelloError::NotHello);

    // Only the one spelling of the capability counts; others are unknown like any other.
    let other = decode(json!({ "driverVersion": 1, "capabilities": ["tabs.focus"], "sessions": {}, "roots": { "b": "a" } })).unwrap();
    assert!(!other.features.focus && other.sync.sessions.is_empty());
    assert!(decode(json!({ "driverVersion": 1, "sessions": ["a", "b"], "roots": { "b": "a" } })).is_err());
}

#[tokio::test]
async fn a_rejected_update_leaves_the_panes_as_they_were() {
    let rig = Rig::new().await;
    let host = rig.host_with(hello_with(json!({ "a": "a" }), "capabilities", json!(["tabs.focus"]))).await;
    let pane = rig.pane("a");
    assert!(pane.is_some());
    for bad in [
        json!({ "preferInApp": false, "sessions": [] }),
        json!({ "preferInApp": false, "sessions": ["b"], "roots": { "b": "b" } }),
        json!({ "preferInApp": false, "sessions": null }),
        json!({ "sessions": { "b": "b" } }),
        json!({ "preferInApp": null, "sessions": {} }),
    ] {
        host.emit("sessions.sync", bad);
    }
    host.settle().await;
    assert_eq!((rig.pane("a"), rig.pane("b")), (pane, None));
    assert!(rig.relay.st().pane_registry.host.as_ref().unwrap().prefer_in_app);

    let tab = rig.client("a").open(json!({})).await;
    let driver = rig.relay.st().panes[&pane.unwrap()].driver.clone();
    assert!(matches!(driver.focus(&rig.target(tab).into()).await, Err(DriverError::Unsupported(_))));
    assert!(host.calls("tabs.focus").is_empty());
}

/// Writes one masked client frame beneath tungstenite, which would otherwise answer a ping first.
async fn raw_frame(stream: &mut tokio::io::DuplexStream, opcode: u8, payload: &[u8]) {
    assert!(payload.len() < 126);
    let mut bytes = vec![0x80 | opcode, 0x80 | payload.len() as u8, 0, 0, 0, 0];
    bytes.extend_from_slice(payload);
    stream.write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn sessions_synced_during_the_probe_are_kept_in_order() {
    let rig = Rig::new().await;
    let (mut ws, _) = rig.dial().await;
    send(&mut ws, hello(json!({ "first": "first" }))).await;
    let mut ping = [0u8; 2];
    ws.get_mut().read_exact(&mut ping).await.unwrap();
    assert_eq!(ping, [0x89, 0], "the relay probes with a ping");
    for sessions in [json!({ "second": "second" }), json!({ "third": "third" })] {
        let sync = event("sessions.sync", json!({ "preferInApp": true, "sessions": sessions })).to_string();
        raw_frame(ws.get_mut(), 1, sync.as_bytes()).await;
    }
    sleep(Duration::from_millis(30)).await;
    assert!(rig.relay.st().panes.is_empty(), "nothing applies before the pong");
    raw_frame(ws.get_mut(), 10, b"").await;
    assert_eq!(next(&mut ws).await["event"], "relay.ready");
    assert!(rig.pane("third").is_some() && rig.pane("first").is_none() && rig.pane("second").is_none());

    // And one sent right behind hello.
    let (mut ws, _) = rig.dial().await;
    send(&mut ws, hello(json!({ "x": "x" }))).await;
    send(&mut ws, event("sessions.sync", json!({ "preferInApp": true, "sessions": { "y": "y" } }))).await;
    assert_eq!(next(&mut ws).await["event"], "relay.ready");
    eventually("y", || rig.pane("y").is_some()).await;
    assert!(rig.pane("x").is_none());
}

// ---- Frames ----

fn parse(frame: Value) -> Result<InboundFrame, String> {
    InboundFrame::decode(&frame.to_string())
}

fn reply_to(mut frame: Value, id: &Value) -> Value {
    frame["id"] = id.clone();
    frame
}

fn malformed() -> Vec<Value> {
    vec![
        json!({}),
        json!({ "error": null }),
        json!({ "result": {}, "error": { "code": "timeout", "message": "m" } }),
        json!({ "result": {}, "event": "tabs.closed" }),
        json!({ "error": "boom" }),
        json!({ "error": ["timeout", "m"] }),
        json!({ "error": { "code": "timeout" } }),
        json!({ "error": { "code": "nope", "message": "m" } }),
        json!({ "error": { "code": "closed", "message": "m" } }),
    ]
}

#[tokio::test(start_paused = true)]
async fn a_malformed_reply_fails_its_call_at_once() {
    let mut w = Wire::new().await;
    let target = w.open("t").await;
    let began = Instant::now();
    for bad in malformed() {
        let call = w.t.call(pane(), &target, Rpc::Focus(&target), Duration::from_secs(30));
        tokio::pin!(call);
        assert!(call.as_mut().now_or_never().is_none());
        let id = next(&mut w.peer).await["id"].clone();
        send(&mut w.peer, reply_to(bad.clone(), &id)).await;
        assert_eq!(call.await.unwrap_err().code, ErrorCode::Protocol, "{bad}");
    }
    let bad_opens = [json!({ "targetId": "" }), json!({}), json!(null), json!(["t2"]), json!({ "targetId": "t" })].map(|r| json!({ "result": r }));
    for bad in malformed().into_iter().chain(bad_opens) {
        let (open, id) = w.opening().await;
        send(&mut w.peer, reply_to(bad.clone(), &id)).await;
        assert_eq!(open.0.await.unwrap_err().code, ErrorCode::Protocol, "{bad}");
    }
    assert!(began.elapsed() < Duration::from_millis(50));
    assert_eq!(w.t.targets(), 1);

    // Frames nobody waits on are dropped.
    for junk in ["nope", "[]", r#"{"id":-1,"result":1}"#, r#"{"id":9999,"result":1}"#, r#"{"event":"later.event"}"#] {
        w.peer.send(Message::Text(junk.into())).await.unwrap();
    }
    w.barrier().await;
    assert!(matches!(parse(json!({ "id": 1, "result": null, "error": null })), Ok(InboundFrame::Reply { id: 1, reply: Ok(Value::Null) })));
}

#[test]
fn closed_is_not_an_error_code() {
    let Ok(InboundFrame::Reply { id: 3, reply: Err(error) }) = parse(json!({ "id": 3, "error": { "code": "closed", "message": "m" } })) else { panic!() };
    assert_eq!(error.code, ErrorCode::Protocol);
    assert!(error.message.starts_with("Malformed reply") && error.message.contains("closed"), "{error:?}");
}

#[test]
fn events_decode_strictly() {
    let decode = |name: &str, params: Value| match parse(event(name, params)) {
        Ok(InboundFrame::Event(e)) => Some(e),
        _ => None,
    };
    let sync = decode("sessions.sync", json!({ "preferInApp": true, "sessions": { "a": "r" }, "remoteScopes": ["r"] }));
    assert!(matches!(sync, Some(Event::Sessions(s)) if s.prefer_in_app && s.sessions.len() == 1));
    assert!(matches!(parse(json!({ "event": "tabs.closed", "params": { "targetId": "t" } })), Ok(InboundFrame::Event(Event::Closed(_)))));
    assert!(matches!(decode("tabs.crashed", json!({ "targetId": "t" })), Some(Event::Crashed(_))));
    assert!(matches!(decode("tabs.detached", json!({ "targetId": "t" })), Some(Event::Detached(_))));
    assert!(matches!(decode("tabs.opened", json!({ "targetId": "p", "openerTargetId": "t", "url": "u" })), Some(Event::Opened { url, .. }) if url == "u"));
    let Some(Event::Cdp { event: e, .. }) = decode("cdp.event", json!({ "targetId": "t", "method": "X.y", "sessionId": "" })) else { panic!() };
    assert_eq!((e.params, e.session_id), (json!({}), None));

    for (name, params) in [
        ("sessions.sync", json!({ "preferInApp": true })),
        ("sessions.sync", json!({ "preferInApp": true, "sessions": many(MAX_SESSIONS + 1) })),
        ("sessions.sync", json!({ "preferInApp": true, "sessions": [] })),
        ("sessions.sync", json!({ "preferInApp": true, "sessions": null })),
        ("sessions.sync", json!({ "sessions": {} })),
        ("sessions.sync", json!({ "preferInApp": "yes", "sessions": {} })),
        ("tabs.opened", json!({ "targetId": "p" })),
        ("tabs.opened", json!({ "targetId": "p", "openerTargetId": "t", "lent": true })),
        ("tabs.closed", json!({ "targetId": "" })),
        ("tabs.closed", json!(["t"])),
        ("cdp.event", json!({ "targetId": "t", "method": "X.y", "params": 3 })),
        ("tabs.other", json!({})),
    ] {
        assert!(decode(name, params).is_none(), "{name}");
    }
    assert!(parse(json!({ "type": "call", "event": "tabs.closed", "params": { "targetId": "t" } })).is_err());
    assert!(parse(json!({ "type": "event" })).is_err());
}

#[test]
fn calls_carry_no_calling_session() {
    let (session, target): (SessionId, TargetId) = ("s".parse().unwrap(), "t".into());
    let options = TabOptions { keep_visible: true, initial_url: Some("https://example.com/".into()), ..Default::default() };
    let encoded = |rpc: Rpc| -> Value {
        let call: Value = serde_json::from_str(&rpc.encode(4)).unwrap();
        assert!(!call.to_string().contains("callerSessionId"));
        check_shape(&call);
        call["params"].clone()
    };
    assert_eq!(encoded(Rpc::Open { session: &session, options: &options }), json!({ "sessionId": "s", "options": { "keepVisible": true } }));
    for rpc in [Rpc::Close(target.clone()), Rpc::Release(target.clone()), Rpc::Focus(&target)] {
        assert_eq!(encoded(rpc), json!({ "targetId": "t" }));
    }
    assert_eq!(encoded(Rpc::Cdp { target: &target, method: "A.b", params: Value::Null, child: None }), json!({ "targetId": "t", "method": "A.b", "params": {} }));
    assert_eq!(encoded(Rpc::Cdp { target: &target, method: "A.b", params: json!({}), child: Some("c") })["sessionId"], "c");
}

// ---- Errors ----

/// Sends a CDP call and a driver call, answering both with `error`.
async fn fail_both(error: Value) -> (CdpError, DriverError) {
    let mut w = Wire::new().await;
    let cdp = w.cdp("t").await;
    let features = Features { focus: true, url_source: UrlSource::LocationHref };
    let driver = InAppPane::new(pane(), w.t.clone(), Default::default(), features);
    let answer = async |w: &mut Wire| {
        let id = next(&mut w.peer).await["id"].clone();
        send(&mut w.peer, json!({ "id": id, "error": error })).await;
    };
    let (sent, ()) = tokio::join!(cdp.send("Page.enable", json!({}), None), answer(&mut w));
    let (focused, ()) = tokio::join!(driver.focus(&cdp.target), answer(&mut w));
    (sent.unwrap_err(), focused.unwrap_err())
}

#[tokio::test]
async fn every_error_code_maps_to_its_kind() {
    let m = || "m".to_string();
    let ms = Duration::from_millis(70);
    let table = [
        ("missing_tab", CdpError::TargetClosed, DriverError::Closed(CloseReason::Closed)),
        ("unattachable", CdpError::Unattachable(m()), DriverError::Unattachable(m())),
        ("detached", CdpError::Detached(m()), DriverError::Closed(CloseReason::Detached(m()))),
        ("timeout", CdpError::Timeout(70), DriverError::Timeout(ms)),
        ("crashed", CdpError::TargetClosed, DriverError::Closed(CloseReason::Crashed)),
        ("disconnected", CdpError::Disconnected, DriverError::Closed(CloseReason::BrowserDisconnected)),
        ("overloaded", CdpError::Protocol(m()), DriverError::Protocol(m())),
        ("unsupported", CdpError::Protocol(m()), DriverError::Unsupported("tabs.focus")),
        ("refused", CdpError::Protocol(m()), DriverError::Refused(m())),
        ("protocol", CdpError::Protocol(m()), DriverError::Protocol(m())),
    ];
    for (code, cdp, driver) in table {
        let got = fail_both(json!({ "code": code, "message": "m", "ms": 70 })).await;
        assert_eq!(format!("{got:?}"), format!("{:?}", (cdp, driver)), "{code}");
    }
    let (cdp, driver) = fail_both(json!({ "code": "detached", "message": "m", "interrupted": true })).await;
    assert!(matches!(cdp, CdpError::Interrupted { reattached: false, .. }));
    assert!(matches!(driver, DriverError::Interrupted { reattached: false, .. }));
    let (cdp, driver) = fail_both(json!({ "code": "timeout", "message": "m", "interrupted": true })).await;
    assert_eq!(format!("{:?}", (cdp, driver)), format!("{:?}", (CdpError::Timeout(30_000), DriverError::Timeout(Duration::from_secs(5)))));
}

#[tokio::test(start_paused = true)]
async fn unanswered_calls_time_out_and_a_lost_connection_fails_them() {
    let mut w = Wire::new().await;
    let cdp = w.cdp("t").await;
    let driver = Arc::new(InAppPane::new(pane(), w.t.clone(), Default::default(), Features::default()));
    assert!(matches!(driver.focus(&cdp.target).await, Err(DriverError::Unsupported(_))));
    let mut events = driver.events();

    let began = Instant::now();
    let session: SessionId = "s".parse().unwrap();
    assert!(matches!(driver.open_for(&session, &TabOptions::default()).await, Err(DriverError::Timeout(d)) if d.as_secs() == 60));
    assert_eq!(began.elapsed().as_secs(), 60);
    assert!(matches!(cdp.send("Page.enable", json!({}), None).await, Err(CdpError::Timeout(30_000))));

    let pending = cdp.send("Page.enable", json!({}), None);
    tokio::pin!(pending);
    assert!(pending.as_mut().now_or_never().is_none());
    drop(w.peer);
    assert!(matches!(pending.await, Err(CdpError::Interrupted { .. })));
    assert!(matches!(events.recv().await.unwrap(), browse_core::BrowserEvent::Disconnected));
    assert!(!driver.is_target_live(&cdp.target));
}

// ---- Empty frame parents ----

#[tokio::test]
async fn empty_frame_parents_are_stripped() {
    let mut w = Wire::new().await;
    let cdp = w.cdp("t").await;
    let tree = json!({ "frameTree": { "frame": { "id": "a", "parentId": "" }, "childFrames": [{ "frame": { "id": "b", "parentId": "a", "parentFrameId": "" } }] } });
    let (got, ()) = tokio::join!(cdp.send("Page.getFrameTree", json!({}), None), async {
        let id = next(&mut w.peer).await["id"].clone();
        w.reply(&id, tree).await;
    });
    assert_eq!(got.unwrap(), json!({ "frameTree": { "frame": { "id": "a" }, "childFrames": [{ "frame": { "id": "b", "parentId": "a" } }] } }));

    let mut events = cdp.events();
    for (method, params, want) in [
        ("Page.frameNavigated", json!({ "frame": { "id": "a", "parentId": "" } }), json!({ "frame": { "id": "a" } })),
        ("Page.frameAttached", json!({ "frameId": "a", "parentFrameId": "" }), json!({ "frameId": "a" })),
        ("Target.attachedToTarget", json!({ "targetInfo": { "parentFrameId": "", "targetId": "c" } }), json!({ "targetInfo": { "targetId": "c" } })),
    ] {
        send(&mut w.peer, cdp_event("t", method, params)).await;
        assert_eq!(events.recv().await.unwrap().params, want, "{method}");
    }
    let other = browse_cdp::CdpEvent { method: "DOM.x".into(), params: json!({ "parentId": "" }), session_id: None };
    assert_eq!(normalize(other).params, json!({ "parentId": "" }));
}
// ---- Abandoned opens ----

async fn expect_close(w: &mut Wire, target: &str) {
    let call = w.after_filler().await;
    assert_eq!((&call["method"], &call["params"]), (&json!("tabs.close"), &json!({ "targetId": target })), "{call}");
}

#[tokio::test]
async fn an_abandoned_open_closes_its_target_exactly_once() {
    let mut w = Wire::new().await;
    // Dropped before the reply.
    let (open, id) = w.opening().await;
    drop(open);
    w.reply(&id, json!({ "targetId": "late" })).await;
    expect_close(&mut w, "late").await;

    // The reply landed but was never taken: the guard closes it.
    let (open, id) = w.opening().await;
    w.reply(&id, json!({ "targetId": "landed" })).await;
    eventually("the reply", || w.t.targets() == 1).await;
    drop(open);
    expect_close(&mut w, "landed").await;

    // The receiver closed first: the reader closes it.
    let (open, _) = w.opening().await;
    w.t.answer_closed_receiver("raced");
    expect_close(&mut w, "raced").await;
    drop(open);

    // Given up on by its own time limit.
    let (open, id) = w.opening().await;
    tokio::time::pause();
    assert_eq!(open.0.await.unwrap_err().code, ErrorCode::Timeout);
    tokio::time::resume();
    w.reply(&id, json!({ "targetId": "slow" })).await;
    expect_close(&mut w, "slow").await;

    assert_eq!(w.t.targets(), 0);
    w.barrier().await; // A second close would be read here instead.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn racing_replies_against_cancels_leaks_nothing() {
    let mut w = Wire::new().await;
    for i in 0..40 {
        let (mut open, id) = w.opening().await;
        let target = format!("r{i}");
        let cancel = tokio::spawn(async move {
            tokio::task::yield_now().await;
            open.now_or_never()
        });
        w.reply(&id, json!({ "targetId": target })).await;
        if let Some(taken) = cancel.await.unwrap() {
            w.t.discard(pane(), Some(&taken.unwrap()), Rpc::Close);
        }
        expect_close(&mut w, &target).await;
    }
    assert_eq!(w.t.targets(), 0);
}

#[tokio::test]
async fn targets_closed_before_they_attach_stay_closed() {
    use browse_core::BrowserEvent;
    let mut w = Wire::new().await;
    let mut pane_events = w.t.with_panes(|panes| panes[&pane()].events.subscribe());
    let (open, id) = w.opening().await;
    w.emit("tabs.closed", json!({ "targetId": "early" })).await;
    w.reply(&id, json!({ "targetId": "early" })).await;
    assert_eq!(open.0.await.unwrap_err().code, ErrorCode::MissingTab);

    let target = w.open("pending").await;
    w.emit("tabs.closed", json!({ "targetId": "pending" })).await;
    assert!(matches!(pane_events.recv().await.unwrap(), BrowserEvent::TabClosed { .. }));
    assert_eq!(w.t.attach(pane(), &target).unwrap_err().code, ErrorCode::MissingTab);

    let cdp = w.cdp("live").await;
    assert_eq!(w.t.attach(pane(), &cdp.target).unwrap_err().code, ErrorCode::Protocol, "attached once");
    let other = PaneId(std::num::NonZeroU32::new(2).unwrap());
    assert!(w.t.attach(other, &cdp.target).is_err());
    assert!(w.t.call(other, &cdp.target, Rpc::Close(cdp.target.clone()), Duration::from_secs(1)).await.is_err());

    w.emit("tabs.opened", json!({ "targetId": "stray", "openerTargetId": "unknown" })).await;
    w.emit("tabs.opened", json!({ "targetId": "live", "openerTargetId": "live" })).await;
    w.emit("tabs.opened", json!({ "targetId": "pop", "openerTargetId": "live" })).await;
    assert!(matches!(pane_events.recv().await.unwrap(), BrowserEvent::TabOpened { target, lent: false, .. } if target.as_str() == "pop"));
    w.t.discard(pane(), Some(&"pop".into()), Rpc::Release);
    assert_eq!(next(&mut w.peer).await["method"], "tabs.release");

    let mut events = cdp.events();
    w.emit("tabs.crashed", json!({ "targetId": "live" })).await;
    assert_eq!(events.recv().await.unwrap().method, "Inspector.targetCrashed");
    w.emit("tabs.detached", json!({ "targetId": "live" })).await;
    assert_eq!(events.recv().await.unwrap().method, "Inspector.detached");
    assert!(events.recv().await.is_err());
    assert_eq!(w.t.targets(), 0);
}

#[tokio::test]
async fn a_stale_close_leaves_a_reused_target_alone() {
    for (release, answer) in [(false, json!({ "result": {} })), (true, json!({ "result": {} })), (false, json!({ "error": { "code": "missing_tab", "message": "m" } }))] {
        let mut w = Wire::new().await;
        let a = InAppPane::new(pane(), w.t.clone(), Default::default(), Features::default());
        let b_id = PaneId(std::num::NonZeroU32::new(2).unwrap());
        let b = InAppPane::new(b_id, w.t.clone(), Default::default(), Features::default());
        let target = w.open("t").await;
        let mut b_events = b.events();
        let closing = async { if release { a.release(&target).await } else { a.close(&target).await } };
        let (closed, ()) = tokio::join!(closing, async {
            let id = next(&mut w.peer).await["id"].clone();
            // The target goes away and another pane gets its id before the close is answered.
            w.emit("tabs.closed", json!({ "targetId": "t" })).await;
            let (session, options) = ("s".parse::<SessionId>().unwrap(), TabOptions::default());
            let (reopened, ()) = tokio::join!(b.open_for(&session, &options), async {
                let id = next(&mut w.peer).await["id"].clone();
                w.reply(&id, json!({ "targetId": "t" })).await;
            });
            assert_eq!(reopened.unwrap(), target);
            send(&mut w.peer, reply_to(answer.clone(), &id)).await;
        });
        assert_eq!(closed.is_ok(), answer.get("result").is_some());
        // Also once the close finds nothing of its own to close, and after its pane ended.
        assert!(a.close(&target).await.is_err() && a.release(&target).await.is_err());
        w.t.forget(pane(), &target);
        a.revoke();
        a.close(&target).await.unwrap();
        a.release(&target).await.unwrap();
        assert!(b.is_target_live(&target) && b_events.try_recv().is_err());

        w.t.forget(b_id, &target);
        assert!(matches!(b_events.try_recv(), Ok(browse_core::BrowserEvent::TabClosed { .. })));
        assert_eq!(w.t.targets(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn opens_in_flight_are_capped_and_an_ignored_one_ends_the_connection() {
    let mut w = Wire::new().await;
    let mut held = Vec::new();
    for _ in 0..super::transport::MAX_INFLIGHT_OPENS {
        held.push(w.opening().await);
    }
    assert_eq!(Opening::start(&w.t).0.await.unwrap_err().code, ErrorCode::Overloaded);
    held.pop();
    assert_eq!(Opening::start(&w.t).0.await.unwrap_err().code, ErrorCode::Overloaded, "abandoned opens still count");
    let began = Instant::now();
    assert_eq!(next(&mut w.peer).await["close"], 1011);
    assert!((120..121).contains(&began.elapsed().as_secs()));
}

// ---- A full outbound queue ----

#[tokio::test(start_paused = true)]
async fn cleanup_waits_out_a_briefly_full_queue() {
    let mut w = Wire::new().await;
    let (open, id) = w.opening().await;
    w.reply(&id, json!({ "targetId": "t" })).await;
    eventually("the reply", || w.t.targets() == 1).await;
    w.saturate("null");
    assert_eq!(Opening::start(&w.t).0.await.unwrap_err().code, ErrorCode::Overloaded);
    drop(open);
    expect_close(&mut w, "t").await;
    assert_eq!(w.t.targets(), 0);
    assert!(!w.ws.is_closed());
}

/// Wedged behind a frame its narrow socket can't take while the peer doesn't read.
async fn wedge(w: &Wire) {
    w.ws.try_send_text(json!("x".repeat(4096)).to_string()).unwrap();
    sleep(Duration::from_millis(1)).await;
    w.saturate("null");
}

#[tokio::test(start_paused = true)]
async fn cleanup_that_cannot_be_queued_ends_the_connection() {
    let mut w = Wire::unread(256).await;
    w.start();
    let target = w.open("t").await;
    wedge(&w).await;
    w.t.discard(pane(), Some(&target), Rpc::Close);
    assert_eq!(w.t.targets(), 0);
    sleep(Duration::from_millis(290)).await;
    assert!(w.t.wait_closed().now_or_never().is_none(), "still retrying");
    timeout(Duration::from_millis(50), w.t.wait_closed()).await.expect("given up after the third retry");
    assert!(next(&mut w.peer).await.is_string());
    assert_eq!(w.after_filler().await["close"], 1011);
}

#[tokio::test(start_paused = true)]
async fn cleanup_retry_skips_a_closed_or_reused_target() {
    let mut w = Wire::new().await;
    let other = PaneId(std::num::NonZeroU32::new(2).unwrap());
    let (other_tx, _other_rx) = tokio::sync::broadcast::channel(8);
    w.t.with_panes(|panes| {
        panes.insert(other, PaneLink { events: other_tx, revoked: Default::default(), fallback: None });
    });
    let sid = SessionId::parse("b").unwrap();
    let opts = TabOptions::default();
    let t = w.t.clone();
    let (opener_res, ()) = tokio::join!(t.open(other, &sid, &opts, Duration::from_secs(1)), async {
        let req = next(&mut w.peer).await;
        w.reply(&req["id"], json!({ "targetId": "b-root" })).await;
    });
    assert_eq!(opener_res.unwrap().as_str(), "b-root");

    let target = w.open("t").await;
    w.saturate("null");
    assert_eq!(Opening::start(&w.t).0.await.unwrap_err().code, ErrorCode::Overloaded);
    let began = Instant::now();
    w.t.discard(pane(), Some(&target), Rpc::Close);
    assert!(!w.t.owns(pane(), &target));

    // Before the first 50 ms retry fires, the host closes `t` and reuses its ID in `other`.
    w.emit("tabs.closed", json!({ "targetId": "t" })).await;
    w.emit("tabs.opened", json!({ "targetId": "t", "openerTargetId": "b-root" })).await;
    eventually("reused popup", || w.t.owns(other, &target)).await;
    assert!(began.elapsed() < Duration::from_millis(50), "reuse must beat first retry: {:?}", began.elapsed());

    // Drain the filler and let all retry windows pass: no `tabs.close` may arrive.
    let drained = timeout(Duration::from_millis(400), w.after_filler()).await;
    assert!(drained.is_err(), "unexpected frame after reuse: {drained:?}");
    assert!(w.t.owns(other, &target));
    assert!(!w.ws.is_closed());
}

#[tokio::test(start_paused = true)]
async fn a_probe_behind_a_full_queue_retries_or_trusts_any_frame() {
    let mut w = Wire::new().await;
    w.saturate("null");
    let t = w.t.clone();
    let probe = t.probe(Duration::from_millis(1500));
    tokio::pin!(probe);
    assert!(probe.as_mut().now_or_never().is_none());
    let reads = async {
        while let Some(Ok(Message::Text(_))) = w.peer.next().await {}
        w.peer.flush().await.unwrap();
    };
    let (alive, ()) = tokio::join!(probe, reads);
    assert!(alive, "a later attempt gets through");

    // Wedged throughout, only something from the host shows it is alive.
    for speaks in [false, true] {
        let mut w = Wire::unread(256).await;
        if speaks {
            send(&mut w.peer, json!({})).await;
            sleep(Duration::from_millis(1)).await;
        }
        wedge(&w).await;
        let t = w.t.clone();
        let probe = t.probe(Duration::from_millis(1000));
        tokio::pin!(probe);
        assert!(probe.as_mut().now_or_never().is_none());
        w.start();
        assert_eq!(probe.await, speaks);
    }
}
