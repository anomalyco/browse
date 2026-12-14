//! Unit tests for `browse-ffext`: transport, browser/tab lifecycle, helpers-bundle intercept, input,
//! screenshot (`captureTab` + `Unsupported`), network metadata capture, and `network_quiet`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use browse_core::{
    Arg, BodyKind, BrowserDriver, BrowserEvent, CallOptions, CloseReason, DragOutcome, DriverError, Evaluated,
    FrameId, ImageFormat, KeyEvent, Modifiers, MouseButton, NetQuietDisarm, NetworkEvent, NetworkOptions, PageEvent,
    PointerEvent, PointerStep, Realm, Receiver, RequestId, Returns, Screenshot, ScreenshotArea, TabOptions, TargetId,
    WindowPlacement, World,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::quiet::NetActivity;
use crate::{FfExtBrowserDriver, FfExtTransport, HelloInfo};

type ClientWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_pair() -> (Arc<FfExtTransport>, ClientWs) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}")).await.unwrap();
    let server_ws = server.await.unwrap();
    (FfExtTransport::from_stream(server_ws), client)
}

async fn recv_json(ws: &mut ClientWs) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    match msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text message, got {other:?}"),
    }
}

async fn send_json(ws: &mut ClientWs, value: Value) {
    ws.send(Message::Text(value.to_string().into())).await.unwrap();
}

#[tokio::test]
async fn browser_driver_lifecycle_and_events() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport.clone(),
        HelloInfo { browser: "Firefox".into(), version: "136.0".into() },
    );
    assert_eq!(driver.info().protocol, "firefox-webext");
    assert_eq!(driver.info().transport, "ws");
    assert_eq!(driver.version(), Some("136.0"));

    let mut events = driver.events();
    let tab_opts = TabOptions::default();
    let open_fut = driver.open_placed(Some("https://example.com"), &tab_opts, &WindowPlacement::NewWindow);
    let peer_task = tokio::spawn(async move {
        let req = recv_json(&mut peer).await;
        assert_eq!(req["method"], "tabs.create");
        assert_eq!(req["params"]["newWindow"], true);
        send_json(&mut peer, json!({ "id": req["id"], "result": { "tabId": 42, "windowId": 7 } })).await;

        send_json(&mut peer, json!({
            "type": "event",
            "event": "tab.created",
            "params": { "tabId": 43, "openerTabId": 42, "url": "https://example.com/popup" }
        })).await;

        let win_req = recv_json(&mut peer).await;
        assert_eq!(win_req["method"], "tabs.windows");
        send_json(&mut peer, json!({ "id": win_req["id"], "result": { "42": "7" } })).await;

        let close_req = recv_json(&mut peer).await;
        assert_eq!(close_req["method"], "tabs.close");
        assert_eq!(close_req["params"]["tabId"], 42);
        send_json(&mut peer, json!({ "id": close_req["id"], "result": { "ok": true } })).await;
        peer
    });

    let target = open_fut.await.unwrap();
    assert_eq!(target.as_str(), "42");
    match events.recv().await.unwrap() {
        BrowserEvent::TabOpened { target, opener, url } => {
            assert_eq!(target.as_str(), "43");
            assert_eq!(opener.as_ref().map(TargetId::as_str), Some("42"));
            assert_eq!(url, "https://example.com/popup");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let windows = driver.target_windows(std::slice::from_ref(&target)).await.unwrap();
    assert_eq!(windows.get(&target).map(String::as_str), Some("7"));
    driver.close(&target).await.unwrap();

    let mut peer = peer_task.await.unwrap();
    transport.close(4006, "Pairing revoked");
    let frame = tokio::time::timeout(Duration::from_secs(3), peer.next()).await.unwrap().unwrap().unwrap();
    match frame {
        Message::Close(Some(cf)) => {
            assert_eq!(u16::from(cf.code), 4006);
            assert_eq!(cf.reason.as_str(), "Pairing revoked");
        }
        other => panic!("expected close 4006, got {other:?}"),
    }
}

#[tokio::test]
async fn evaluate_intercepts_helpers_bundle_and_detects_stale_doc() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "136.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        // tabs.attach + initial tabs.frames
        let attach = recv_json(&mut peer).await;
        assert_eq!(attach["method"], "tabs.attach");
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 9, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        assert_eq!(frames["method"], "tabs.frames");
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;

        // 1. evaluate(helpers()) must send action "installHelpers" with empty payload (no helpers source over wire)
        let eval_helpers = recv_json(&mut peer).await;
        assert_eq!(eval_helpers["method"], "frame.rpc");
        assert_eq!(eval_helpers["params"]["action"], "installHelpers");
        assert_eq!(eval_helpers["params"]["payload"], json!({}));
        send_json(&mut peer, json!({ "id": eval_helpers["id"], "result": { "kind": "object", "token": "h1" } })).await;

        // 2. call() on helpers ref
        let call_req = recv_json(&mut peer).await;
        assert_eq!(call_req["params"]["action"], "call");
        assert_eq!(call_req["params"]["payload"]["receiverToken"], "h1");
        send_json(&mut peer, json!({ "id": call_req["id"], "result": { "kind": "json", "value": { "ok": true } } })).await;

        // 3. Stale doc detection: emit nav.committed while evaluate is in flight
        let eval_stale = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "nav.committed",
            "params": { "tabId": 9, "frameId": 0, "parentFrameId": -1, "url": "https://example.com/next" }
        })).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        send_json(&mut peer, json!({ "id": eval_stale["id"], "result": { "kind": "json", "value": 1 } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let realm = Realm { frame: FrameId::from("9:0"), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Ref, await_promise: false, user_activation: false };
    let Evaluated::Object(helpers_ref) = tab.evaluate(&realm, browse_page::helpers_source(), opts).await.unwrap().unwrap() else {
        panic!("expected object ref");
    };
    assert_eq!(helpers_ref.token(), "h1");

    let call_opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
    let called = tab.call(&Receiver::Ref(helpers_ref.clone()), "function(x){return x}", &[Arg::Json(json!(1))], call_opts).await.unwrap().unwrap();
    assert!(matches!(called, Evaluated::Json(v) if v == json!({ "ok": true })));

    let stale = tab.evaluate(&realm, "1", call_opts).await;
    assert!(matches!(stale, Err(DriverError::Stale)));

    // Unsupported operations report honest typed errors
    assert!(matches!(tab.answer_dialog(true, None).await, Err(DriverError::Unsupported("dialog handling"))));
    assert!(matches!(tab.set_files(&helpers_ref, &[]).await, Err(DriverError::Unsupported("native file upload"))));
    assert!(matches!(tab.adopt(&helpers_ref, World::Main).await, Err(DriverError::Unsupported("cross-world handle adoption"))));
    assert!(matches!(tab.capture().console().await, Err(DriverError::Unsupported("console capture"))));
    assert!(matches!(tab.capture().body(&RequestId::from("r1"), BodyKind::Response).await, Err(DriverError::Unsupported("network response bodies"))));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn input_screenshot_and_network_capture() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "136.0".into() },
    );

    let png_bytes = b"\x89PNG\r\n\x1a\nfake";
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let png_b64_clone = png_b64.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 5, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;

        // pointer down
        let ptr = recv_json(&mut peer).await;
        assert_eq!(ptr["params"]["action"], "pointer");
        assert_eq!(ptr["params"]["payload"]["kind"], "down");
        send_json(&mut peer, json!({ "id": ptr["id"], "result": { "ok": true } })).await;

        // key + insert_text + drag
        let key = recv_json(&mut peer).await;
        assert_eq!(key["params"]["action"], "key");
        send_json(&mut peer, json!({ "id": key["id"], "result": { "ok": true } })).await;
        let text = recv_json(&mut peer).await;
        assert_eq!(text["params"]["action"], "insertText");
        send_json(&mut peer, json!({ "id": text["id"], "result": { "ok": true } })).await;
        let drag = recv_json(&mut peer).await;
        assert_eq!(drag["params"]["action"], "drag");
        send_json(&mut peer, json!({ "id": drag["id"], "result": { "outcome": "dropped" } })).await;

        // screenshot success (captureTab)
        let shot1 = recv_json(&mut peer).await;
        assert_eq!(shot1["method"], "tabs.screenshot");
        send_json(&mut peer, json!({ "id": shot1["id"], "result": { "base64": png_b64_clone, "format": "png" } })).await;

        // screenshot unsupported (background tab fallback when captureTab unavailable)
        let shot2 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": shot2["id"],
            "error": { "code": "unsupported", "message": "background tab screenshot (captureTab unavailable)" }
        })).await;

        // network capture enable + events + disable
        let cap_on = recv_json(&mut peer).await;
        assert_eq!(cap_on["method"], "tabs.captureNetwork");
        assert_eq!(cap_on["params"]["enabled"], true);
        send_json(&mut peer, json!({ "id": cap_on["id"], "result": { "ok": true } })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.request",
            "params": { "tabId": 5, "frameId": 0, "requestId": "req-1", "url": "https://example.com/api", "method": "POST", "resourceType": "xmlhttprequest", "postData": "{\"a\":1}" }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.response",
            "params": { "tabId": 5, "requestId": "req-1", "status": 200, "statusText": "200 OK", "headers": [["Content-Type", "application/json; charset=utf-8"]] }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.finished",
            "params": { "tabId": 5, "requestId": "req-1", "status": 200, "headers": [["Content-Type", "application/json"]] }
        })).await;

        let cap_off = recv_json(&mut peer).await;
        assert_eq!(cap_off["method"], "tabs.captureNetwork");
        assert_eq!(cap_off["params"]["enabled"], false);
        send_json(&mut peer, json!({ "id": cap_off["id"], "result": { "ok": true } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("5")).await.unwrap();
    tab.pointer(PointerEvent::Down { x: 10.0, y: 20.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE }).await.unwrap();
    tab.key(KeyEvent { down: true, key: "a".into(), code: "KeyA".into(), text: "a".into(), modifiers: Modifiers::NONE, mac: false }).await.unwrap();
    tab.insert_text("hello").await.unwrap();
    let outcome = tab.drag((0.0, 0.0), (50.0, 50.0), &[PointerStep { x: 25.0, y: 25.0, delay_ms: 0.0 }], Modifiers::NONE).await.unwrap();
    assert_eq!(outcome, DragOutcome::Dropped);

    let img = tab.screenshot(Screenshot { area: ScreenshotArea::Viewport, format: ImageFormat::Png, quality: None, scale: 1.0 }).await.unwrap();
    assert_eq!(img.bytes, png_bytes);
    assert_eq!(img.format, ImageFormat::Png);

    let err = tab.screenshot(Screenshot { area: ScreenshotArea::Viewport, format: ImageFormat::Png, quality: None, scale: 1.0 }).await.unwrap_err();
    assert!(matches!(err, DriverError::Unsupported("background tab screenshot")));

    let mut sub = tab.capture().network(NetworkOptions::default()).await.unwrap();
    assert!(matches!(sub.recv().await, Some(NetworkEvent::Request(r)) if r.url == "https://example.com/api" && r.post_data.as_deref() == Some("{\"a\":1}")));
    assert!(matches!(sub.recv().await, Some(NetworkEvent::Response { head, .. }) if head.status == 200 && head.mime_type.as_deref() == Some("application/json")));
    assert!(matches!(sub.recv().await, Some(NetworkEvent::Finished { .. })));
    sub.stop().await;

    let _peer = peer_task.await.unwrap();
}

#[test]
fn net_activity_ignores_static_assets_and_tracks_inflight() {
    let mut net = NetActivity::default();
    let t0 = Instant::now();
    net.committed(t0);
    net.started("img-1", "image", t0);
    let (s, _) = net.status(t0 + Duration::from_millis(300), Duration::from_millis(200));
    assert!(s.quiet);
    assert_eq!(s.inflight, 0);

    net.started("xhr-1", "xmlhttprequest", t0 + Duration::from_millis(300));
    let (s, _) = net.status(t0 + Duration::from_millis(350), Duration::from_millis(200));
    assert!(!s.quiet);
    assert_eq!(s.inflight, 1);

    assert!(net.finished("xhr-1", t0 + Duration::from_millis(400)));
    let (s, _) = net.status(t0 + Duration::from_millis(700), Duration::from_millis(200));
    assert!(s.quiet);
    assert_eq!(s.inflight, 0);
}

#[tokio::test]
async fn network_quiet_and_tab_close_events() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "136.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 77, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        send_json(&mut peer, json!({ "type": "event", "event": "tab.removed", "params": { "tabId": 77 } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("77")).await.unwrap();
    let mut evs = tab.events();
    let quiet = tab.network_quiet(Duration::from_millis(10), Duration::from_millis(200), NetQuietDisarm::Never).await.unwrap();
    assert!(quiet.quiet);

    assert!(matches!(evs.recv().await.unwrap(), PageEvent::Closed(CloseReason::Closed)));
    let _peer = peer_task.await.unwrap();
}