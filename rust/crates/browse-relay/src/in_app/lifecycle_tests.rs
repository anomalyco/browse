//! A fake in-app host on the other end of the connection.

use std::sync::Mutex;

use browse_core::{Browser, TabOptions, TargetId};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::transport::MAX_INFLIGHT_OPENS;
use super::wire::{ErrorCode, Event, InboundFrame, Rpc, SessionSync};
use super::*;
use crate::browser::ScopedBrowser;
use crate::relay::{PaneId, TabOwner};

type Socket = WebSocketStream<tokio::io::DuplexStream>;

async fn pair() -> (WebSocketStream<tokio::io::DuplexStream>, Socket) {
    let (a, b) = tokio::io::duplex(1 << 20);
    (WebSocketStream::from_raw_socket(a, Role::Server, None).await, WebSocketStream::from_raw_socket(b, Role::Client, None).await)
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, value: Value) {
    ws.send(Message::Text(value.to_string().into())).await.unwrap();
}

async fn next<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("an answer").expect("open").unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(frame) => return json!({ "close": frame.map(|f| u16::from(f.code)) }),
            _ => {}
        }
    }
}

fn event(name: &str, params: Value) -> Value {
    json!({ "type": "event", "event": name, "params": params })
}

fn hello(sessions: Value) -> Value {
    json!({ "method": "hello", "params": { "driverVersion": 1, "version": " 2.0 ", "capabilities": ["tabs-focus"], "urlSource": "frame-tree", "preferInApp": true, "sessions": sessions, "later": 1 } })
}

fn who(id: &str) -> Caller {
    Caller::OpenCode(id.parse().unwrap())
}

async fn relay() -> (crate::RelayHandle, std::path::PathBuf) {
    let paths = crate::paths::Paths::rooted(std::env::temp_dir().join(format!("browse-relay-test-{}", browse_core::rand::random_hex(6))));
    let data = paths.data.clone();
    (crate::start(crate::ServeOptions { port: Some(0), paths, version: "9.9.9".into(), ..Default::default() }, crate::tools()).await.unwrap(), data)
}

async fn eventually(check: impl Fn() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out");
}

#[test]
fn decoding() {
    let ok = Hello::decode(&hello(json!({ "a": "r" })).to_string()).unwrap();
    assert_eq!(ok.version.as_deref(), Some("2.0"));
    assert!(ok.features.focus && ok.sync.prefer_in_app);
    let h = |p: Value| Hello::decode(&json!({ "method": "hello", "params": p }).to_string());
    assert_eq!(Hello::decode("{}").unwrap_err(), HelloError::NotHello);
    assert!(matches!(h(json!({ "driverVersion": 2 })), Err(HelloError::Incompatible(_))));
    assert!(matches!(h(json!({ "driverVersion": 1, "sessions": { "a b": "r" } })), Err(HelloError::Incompatible(_))));
    assert_eq!(h(json!({ "driverVersion": 1, "version": "a\u{7}b" })).unwrap().version, None);
    let many: serde_json::Map<String, Value> = (0..=wire::MAX_SESSIONS).map(|i| (format!("s{i}"), json!("r"))).collect();
    assert!(matches!(h(json!({ "driverVersion": 1, "sessions": many })), Err(HelloError::Incompatible(_))));
    let listed = h(json!({ "driverVersion": 1, "capabilities": ["tabs.focus"], "sessions": ["a", "b"], "roots": { "a": "a", "b": "a" } })).unwrap();
    assert!(listed.features.focus && listed.sync.sessions["b"].as_str() == "a");
    for bad in [json!({ "id": 1 }), json!({ "id": 1, "result": {}, "error": { "code": "timeout", "message": "" } }), json!({ "id": 1, "event": "x", "result": 1 }),
        json!({ "id": 1, "error": ["timeout", "m"] }), json!({ "id": 1, "error": { "code": "nope", "message": "" } })] {
        assert!(matches!(InboundFrame::decode(&bad.to_string()), Ok(InboundFrame::Reply { id: 1, reply: Err(e) }) if e.code == ErrorCode::Protocol));
    }
    for code in ["missing_tab", "unattachable", "detached", "timeout", "crashed", "disconnected", "overloaded", "unsupported", "refused"] {
        let frame = json!({ "id": 1, "error": { "code": code, "message": "m", "interrupted": true, "ms": 7 } }).to_string();
        assert!(matches!(InboundFrame::decode(&frame), Ok(InboundFrame::Reply { reply: Err(e), .. }) if e.code != ErrorCode::Protocol && e.interrupted && e.ms == Some(7)));
    }
    let Ok(InboundFrame::Event(Event::Cdp { event: e, .. })) = InboundFrame::decode(r#"{"event":"cdp.event","params":{"targetId":"t","method":"Target.attachedToTarget","params":{"targetInfo":{"parentFrameId":""},"x":[{"parentId":"","y":{"parentId":"p"}}]}}}"#) else { panic!() };
    assert_eq!(cdp::normalize(e).params, json!({ "targetInfo": {}, "x": [{ "y": { "parentId": "p" } }] }));
    assert!(InboundFrame::decode(&event("tabs.opened", json!({ "targetId": "t", "openerTargetId": "o", "lent": true })).to_string()).is_err());
    assert!(InboundFrame::decode(r#"{"type":"x","event":"tabs.closed","params":{"targetId":"t"}}"#).is_err());
}

async fn live(pane: PaneId) -> (Arc<Transport>, Socket) {
    let (a, b) = pair().await;
    let (handle, events) = WsActor::spawn(a, WRITE_TIMEOUT);
    let transport = Transport::new(handle, SessionSync::default());
    let reader = transport.clone();
    tokio::spawn(async move { reader.read(events, |_| {}).await });
    transport.go_live("{}".into()).unwrap();
    transport.with_panes(|p| p.insert(pane, transport::PaneLink { events: tokio::sync::broadcast::channel(8).0, revoked: Default::default(), fallback: None }));
    let mut b = b;
    next(&mut b).await;
    (transport, b)
}

#[tokio::test]
async fn opens_and_closes() {
    let pane = PaneId(std::num::NonZeroU32::MIN);
    let (t, mut peer) = live(pane).await;
    let open = || {
        let t = t.clone();
        tokio::spawn(async move { t.open(pane, &"s".parse().unwrap(), &TabOptions::default(), Duration::from_secs(5)).await })
    };
    let opener = open();
    let id = next(&mut peer).await["id"].clone();
    opener.abort();
    let _ = opener.await;
    send(&mut peer, json!({ "id": id, "result": { "targetId": "late" } })).await;
    let close = next(&mut peer).await;
    assert_eq!((&close["method"], &close["params"]), (&json!("tabs.close"), &json!({ "targetId": "late" })));

    let opener = open();
    let id = next(&mut peer).await["id"].clone();
    send(&mut peer, event("tabs.closed", json!({ "targetId": "early" }))).await;
    send(&mut peer, json!({ "id": id, "result": { "targetId": "early" } })).await;
    assert_eq!(opener.await.unwrap().unwrap_err().code, ErrorCode::MissingTab);

    let opener = open();
    let id = next(&mut peer).await["id"].clone();
    send(&mut peer, json!({ "id": id, "result": { "targetId": "" } })).await;
    assert_eq!(opener.await.unwrap().unwrap_err().code, ErrorCode::Protocol);

    let opener = open();
    let id = next(&mut peer).await["id"].clone();
    send(&mut peer, json!({ "id": id, "result": { "targetId": "x" } })).await;
    let x = opener.await.unwrap().unwrap();
    let events = t.attach(pane, &x).unwrap();
    let mut rx = events.upgrade().unwrap().subscribe();
    assert!(t.attach(pane, &x).is_err());
    send(&mut peer, event("tabs.crashed", json!({ "targetId": "x" }))).await;
    assert_eq!(rx.recv().await.unwrap().method, "Inspector.targetCrashed");
    send(&mut peer, event("tabs.closed", json!({ "targetId": "x" }))).await;
    assert_eq!(rx.recv().await.unwrap().method, "Inspector.detached");
    assert!(t.call(pane, &x, Rpc::Focus(&x), Duration::from_secs(1)).await.is_err());

    let held: Vec<_> = (0..MAX_INFLIGHT_OPENS).map(|_| open()).collect();
    for _ in 0..MAX_INFLIGHT_OPENS {
        next(&mut peer).await;
    }
    assert_eq!(open().await.unwrap().unwrap_err().code, ErrorCode::Overloaded);
    held[0].abort();
    let _ = tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::time::resume();
    assert_eq!(next(&mut peer).await["close"], 1011);
}

/// Answers like a host whose every page loads at once.
fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut ws: WebSocketStream<S>) -> (mpsc::UnboundedSender<Value>, Arc<Mutex<Vec<Value>>>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let (mut n, mut urls) = (0, std::collections::HashMap::<String, String>::new());
        loop {
            let message = tokio::select! {
                Some(out) = rx.recv() => { send(&mut ws, out).await; continue }
                m = ws.next() => m,
            };
            let call: Value = match message {
                Some(Ok(Message::Text(text))) => serde_json::from_str(&text).unwrap(),
                Some(Ok(Message::Close(frame))) => { log.lock().unwrap().push(json!({ "close": frame.map(|f| u16::from(f.code)) })); return }
                Some(Ok(_)) => continue,
                _ => return,
            };
            assert!(!call.to_string().contains("callerSessionId"));
            log.lock().unwrap().push(call.clone());
            let p = &call["params"];
            let target = p["targetId"].as_str().unwrap_or_default().to_string();
            let frame = |url: &str| json!({ "id": "F", "parentId": "", "loaderId": url, "url": url });
            let result = match call["method"].as_str().unwrap() {
                "tabs.open" => { n += 1; json!({ "targetId": format!("t{n}") }) }
                "cdp.send" => match p["method"].as_str().unwrap() {
                    "Page.getFrameTree" => json!({ "frameTree": { "frame": frame(urls.get(&target).map_or("about:blank", |u| u)) } }),
                    "Page.navigate" => {
                        let url = p["params"]["url"].as_str().unwrap().to_string();
                        urls.insert(target.clone(), url.clone());
                        send(&mut ws, event("cdp.event", json!({ "targetId": target, "method": "Page.frameNavigated", "params": { "frame": frame(&url) } }))).await;
                        send(&mut ws, event("cdp.event", json!({ "targetId": target, "method": "Page.loadEventFired" }))).await;
                        json!({ "frameId": "F", "loaderId": url })
                    }
                    _ => json!({}),
                },
                _ => json!({}),
            };
            send(&mut ws, json!({ "id": call["id"], "result": result })).await;
        }
    });
    (tx, seen)
}

async fn http(h: &crate::RelayHandle, method: &str, path: &str, extra: &[(&str, &str)], body: Option<Value>) -> (u16, Value) {
    let auth = format!("Bearer {}", h.token());
    let mut headers = vec![("Authorization", auth.as_str())];
    headers.extend_from_slice(extra);
    let body = body.map(|b| b.to_string());
    let r = crate::client::request(h.port(), method, path, &headers, body.as_deref().map(str::as_bytes), Duration::from_secs(15)).await.unwrap();
    (r.status, r.json().unwrap_or(Value::Null))
}

#[tokio::test]
async fn hosts() {
    let (h, data) = relay().await;
    let relay = h.relay.clone();
    assert_eq!(http(&h, "POST", "/in-app", &[], None).await.0, 405);
    assert_eq!(http(&h, "GET", "/in-app", &[("Origin", "https://x.test")], None).await.0, 403);
    assert_eq!(http(&h, "GET", "/in-app", &[], None).await.0, 400);

    let mut request = format!("ws://127.0.0.1:{}/in-app", h.port()).into_client_request().unwrap();
    request.headers_mut().insert("Authorization", format!("Bearer {}", h.token()).parse().unwrap());
    let (mut first, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    send(&mut first, hello(json!({ "a": "a" }))).await;
    send(&mut first, event("sessions.sync", json!({ "preferInApp": true, "sessions": { "a": "a", "kid": "a" } }))).await;
    let ready = next(&mut first).await;
    assert_eq!(ready, event("relay.ready", json!({ "browserId": "in-app", "browserName": "OpenCode Desktop (in-app)", "driverVersion": 1, "relayVersion": "9.9.9" })));
    let (tx, seen) = serve(first);
    eventually(|| relay.st().pane_of(&who("kid")).is_some()).await;

    let mine = [("OpenCode-Browser-Client", "opencode"), ("OpenCode-Browser-Session", "kid")];
    let call = |name: &str, arguments: Value| Some(json!({ "name": name, "arguments": arguments }));
    let (_, out) = http(&h, "POST", "/tools/call", &mine, call("tabs", json!({ "action": "new", "id": "work", "url": "file:///tmp/x.html" }))).await;
    let opened: Value = serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap_or_else(|_| panic!("{out}"));
    let tab = opened["tab"].as_i64().unwrap();
    assert!(TabOwner::of(tab).is_pane());
    assert_eq!(seen.lock().unwrap()[0]["params"], json!({ "sessionId": "kid", "options": {} }));

    let (_, status) = http(&h, "GET", "/extension/status", &[("OpenCode-Browser-Client", "opencode-desktop"), mine[1]], None).await;
    assert_eq!((&status["connected"], &status["browserConnected"]), (&json!(false), &json!(true)));
    assert_eq!((&status["browsers"][0]["id"], &status["browsers"][0]["default"], &status["browsers"][0]["version"]), (&json!("in-app"), &json!(true), &json!("2.0")));
    let target = &status["targets"][0];
    assert_eq!((&target["tab"], &target["id"], &target["browser"], &target["url"]), (&json!(tab), &json!("work"), &json!("in-app"), &json!("file:///tmp/x.html")));
    for other in [[mine[1], ("x", "y")], [mine[1], ("OpenCode-Browser-Client", "claude-code")]] {
        assert_eq!(http(&h, "GET", "/extension/status", &other, None).await.1["targets"], json!([]));
    }

    relay.start_handoff(tab, "m", Duration::from_secs(30), None).await.unwrap();
    assert_eq!(http(&h, "POST", "/tabs/show", &mine, Some(json!({ "tab": tab }))).await.0, 200);

    tx.send(event("tabs.opened", json!({ "targetId": "pop", "openerTargetId": "t1" }))).unwrap();
    let view = ScopedBrowser::new(relay.clone(), who("a"));
    eventually(|| view.tab_summaries().len() == 2).await;

    // Turned-away candidates leave the incumbent alone.
    for (first, wait, code) in [(json!({}), 0, 4002), (json!({ "method": "hello", "params": { "driverVersion": 3 } }), 0, 4003), (hello(json!({})), 1700, 4002)] {
        let (a, mut b) = pair().await;
        tokio::spawn(run(relay.clone(), a));
        send(&mut b, first).await;
        // Not reading leaves the ping unanswered.
        tokio::time::sleep(Duration::from_millis(wait)).await;
        assert_eq!(next(&mut b).await["close"], code);
        assert_eq!(view.tab_summaries().len(), 2);
    }

    let late = who("late");
    let waiting = relay.await_pane(&late);
    tx.send(event("sessions.sync", json!({ "preferInApp": true, "sessions": { "a": "a", "late": "l" } }))).unwrap();
    assert!(waiting.await.is_some());
    assert!(view.tab_driver(tab).await.is_ok());

    let driver = relay.st().pane_entry(&who("a")).unwrap();
    let extra: TargetId = driver.driver.open(None, &TabOptions::default()).await.unwrap();
    tx.send(event("sessions.sync", json!({ "preferInApp": true, "sessions": { "late": "l" } }))).unwrap();
    let closed = || seen.lock().unwrap().iter().filter(|c| c["method"] == "tabs.close").map(|c| c["params"]["targetId"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    eventually(|| closed().len() == 3).await;
    assert!(closed().contains(&extra.to_string()));

    let (a, mut b) = pair().await;
    tokio::spawn(run(relay.clone(), a));
    send(&mut b, hello(json!({ "z": "z" }))).await;
    assert_eq!(next(&mut b).await["event"], "relay.ready");
    eventually(|| seen.lock().unwrap().last().unwrap()["close"] == 4001).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(relay.st().pane_of(&who("z")).is_some());
    relay.shutdown_drivers().await;
    assert_eq!(next(&mut b).await["close"], 1000);
    h.stop();
    let _ = std::fs::remove_dir_all(data);
}