//! Unit tests for `browse-ffext`: transport cancellation/shutdown, browser/tab lifecycle, attach races,
//! frame detachments, recursive iframe routing, screenshot rect/scale, helpers-bundle intercept,
//! delayed old-doc releases, network capture serialization/redirects/resource types, and `network_quiet`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use browse_core::image::{Rgba, decode_png, encode_png};
use browse_core::{
    BodyKind, BrowserDriver, BrowserEvent, CallOptions, CloseReason, DriverError, Evaluated, FrameId, ImageFormat,
    Modifiers, MouseButton, NetQuietDisarm, NetworkEvent, NetworkOptions, PageEvent, PointerEvent, Realm, Rect,
    RequestId, Returns, Screenshot, ScreenshotArea, TabOptions, TargetId, WindowPlacement, World,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::capture::normalize_resource_type;
use crate::quiet::NetActivity;
use crate::{FfExtBrowserDriver, FfExtTransport, HelloInfo, RpcError};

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

fn solid_png(width: u32, height: u32) -> Vec<u8> {
    let data = vec![128u8; (width * height * 4) as usize];
    encode_png(&Rgba { width, height, data }).unwrap()
}

#[test]
fn rpc_error_maps_missing_tab_and_window_and_resource_types() {
    let err = RpcError {
        code: "protocol".into(),
        message: "Invalid tab ID: 42".into(),
        name: None,
        stack: None,
        is_syntax: false,
    };
    assert!(matches!(err.into_driver_error(), DriverError::Closed(CloseReason::Closed)));

    let win_err = RpcError {
        code: "protocol".into(),
        message: "Invalid window ID: 7".into(),
        name: None,
        stack: None,
        is_syntax: false,
    };
    assert!(matches!(win_err.into_driver_error(), DriverError::Stale));

    assert_eq!(normalize_resource_type("main_frame"), "Document");
    assert_eq!(normalize_resource_type("sub_frame"), "Document");
    assert_eq!(normalize_resource_type("xmlhttprequest"), "XHR");
    assert_eq!(normalize_resource_type("fetch"), "Fetch");
    assert_eq!(normalize_resource_type("stylesheet"), "Stylesheet");
    assert_eq!(normalize_resource_type("script"), "Script");
    assert_eq!(normalize_resource_type("image"), "Image");
    assert_eq!(normalize_resource_type("imageset"), "Image");
    assert_eq!(normalize_resource_type("font"), "Font");
    assert_eq!(normalize_resource_type("media"), "Media");
    assert_eq!(normalize_resource_type("websocket"), "WebSocket");
    assert_eq!(normalize_resource_type("beacon"), "Ping");
    assert_eq!(normalize_resource_type("unknown_kind"), "Other");
}

#[tokio::test]
async fn transport_close_flushes_close_frame_even_on_immediate_drop_and_send_is_cancel_safe() {
    let (transport, mut peer) = ws_pair().await;

    // Cancel an in-flight send() mid-await and verify its pending entry is cleaned up and subsequent sends succeed
    let t_cancel = transport.clone();
    let cancelled = tokio::spawn(async move { t_cancel.send("tabs.list", json!({})).await });
    let req = recv_json(&mut peer).await;
    cancelled.abort();
    let _ = cancelled.await;
    // Reply to the cancelled request must be ignored without panicking
    send_json(&mut peer, json!({ "id": req["id"], "result": [] })).await;

    let t_ok = transport.clone();
    let ok_task = tokio::spawn(async move { t_ok.send("tabs.list", json!({})).await });
    let req2 = recv_json(&mut peer).await;
    send_json(&mut peer, json!({ "id": req2["id"], "result": [{ "id": 1 }] })).await;
    assert_eq!(ok_task.await.unwrap().unwrap(), json!([{ "id": 1 }]));

    // Close(4006) followed by immediate drop of the last Arc must still flush Close(4006)
    transport.close(4006, "Pairing revoked");
    drop(transport);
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
async fn browser_driver_lifecycle_and_events() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport.clone(),
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );
    assert_eq!(driver.info().protocol, "firefox-webext");
    assert_eq!(driver.info().transport, "ws");
    assert_eq!(driver.version(), Some("145.0"));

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
    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn attach_rejects_tab_closed_mid_attach_and_propagates_frame_refresh_errors() {
    // 1. Tab closes while attach is in flight
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );
    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        assert_eq!(attach["method"], "tabs.attach");
        send_json(&mut peer, json!({
            "type": "event",
            "event": "tab.removed",
            "params": { "tabId": 88 }
        })).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 88, "windowId": 1, "url": "https://example.com" } })).await;
        peer
    });
    let err = driver.attach(&TargetId::from("88")).await.err().expect("dead tab must fail attach");
    assert!(matches!(err, DriverError::Closed(CloseReason::Closed)));
    let _peer = peer_task.await.unwrap();

    // 2. Initial tabs.frames error is propagated
    let (transport2, mut peer2) = ws_pair().await;
    let driver2 = FfExtBrowserDriver::from_transport(
        transport2,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );
    let peer_task2 = tokio::spawn(async move {
        let attach = recv_json(&mut peer2).await;
        send_json(&mut peer2, json!({ "id": attach["id"], "result": { "tabId": 89, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer2).await;
        send_json(&mut peer2, json!({ "id": frames["id"], "error": { "code": "protocol", "message": "Invalid tab ID: 89" } })).await;
        peer2
    });
    let err2 = driver2.attach(&TargetId::from("89")).await.err().expect("frames failure must propagate");
    assert!(matches!(err2, DriverError::Closed(CloseReason::Closed)));
    let _peer2 = peer_task2.await.unwrap();
}

#[tokio::test]
async fn evaluate_helpers_stale_doc_frame_detachment_and_delayed_release() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );
    let nav_committed_seen = Arc::new(Notify::new());
    let nav_committed_seen_peer = nav_committed_seen.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 9, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "name": "" },
                { "frameId": 10, "parentFrameId": 0, "url": "https://child.example", "name": "child" },
                { "frameId": 11, "parentFrameId": 10, "url": "https://grandchild.example", "name": "grand" }
            ]
        })).await;

        // 1. evaluate(helpers()) intercepts and sends installHelpers
        let eval_helpers = recv_json(&mut peer).await;
        assert_eq!(eval_helpers["params"]["action"], "installHelpers");
        send_json(&mut peer, json!({ "id": eval_helpers["id"], "result": { "kind": "object", "token": "doc1:h1" } })).await;

        // 2. Stale doc detection + parent navigation detaches child subtrees
        let eval_stale = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "nav.committed",
            "params": { "tabId": 9, "frameId": 0, "parentFrameId": -1, "url": "https://example.com/next" }
        })).await;
        nav_committed_seen_peer.notified().await;
        send_json(&mut peer, json!({ "id": eval_stale["id"], "result": { "kind": "json", "value": 1 } })).await;

        // 3. Delayed release for old-doc ref must NOT be sent; next RPC is a normal evaluate on new doc
        let next_eval = recv_json(&mut peer).await;
        assert_eq!(next_eval["params"]["action"], "evaluate");
        send_json(&mut peer, json!({ "id": next_eval["id"], "result": { "kind": "json", "value": 2 } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let mut evs = tab.events();
    let realm = Realm { frame: FrameId::from("9:0"), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Ref, await_promise: false, user_activation: false };
    let Evaluated::Object(helpers_ref) = tab.evaluate(&realm, browse_page::helpers_source(), opts).await.unwrap().unwrap() else {
        panic!("expected object ref");
    };
    assert_eq!(helpers_ref.token(), "doc1:h1");

    // Start evaluate; meanwhile watch PageEvent stream for FrameDetached(9:10) followed by Committed(9:0)
    let eval_fut = tab.evaluate(&realm, "1", CallOptions { returns: Returns::Json, await_promise: false, user_activation: false });
    let ev_task = tokio::spawn(async move {
        let first = evs.recv().await.unwrap();
        let second = evs.recv().await.unwrap();
        nav_committed_seen.notify_one();
        (first, second)
    });
    let stale = eval_fut.await;
    assert!(matches!(stale, Err(DriverError::Stale)));
    let (first, second) = ev_task.await.unwrap();
    assert!(matches!(first, PageEvent::FrameDetached(fid) if fid.as_str() == "9:10"));
    assert!(matches!(second, PageEvent::Committed { frame, .. } if frame.as_str() == "9:0"));

    // Delayed release of old-document ref must be ignored (no release RPC sent over wire)
    tab.release(vec![helpers_ref.clone()]).await;
    let ok = tab.evaluate(&realm, "2", CallOptions { returns: Returns::Json, await_promise: false, user_activation: false }).await.unwrap().unwrap();
    assert!(matches!(ok, Evaluated::Json(v) if v == json!(2)));

    // Unsupported operations report honest typed errors
    assert!(matches!(tab.answer_dialog(true, None).await, Err(DriverError::Unsupported("dialog handling"))));
    assert!(matches!(tab.set_files(&helpers_ref, &[]).await, Err(DriverError::Unsupported("native file upload"))));
    assert!(matches!(tab.adopt(&helpers_ref, World::Main).await, Err(DriverError::Unsupported("cross-world handle adoption"))));
    assert!(matches!(tab.capture().console().await, Err(DriverError::Unsupported("console capture"))));
    assert!(matches!(tab.capture().body(&RequestId::from("r1"), BodyKind::Response).await, Err(DriverError::Unsupported("network response bodies"))));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn nested_iframe_routing_screenshot_clip_scale_and_network_redirects() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );

    let png_bytes = solid_png(120, 80);
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let png_b64_clone = png_b64.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 5, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "name": "" },
                { "frameId": 10, "parentFrameId": 0, "url": "https://outer.example", "name": "outer" },
                { "frameId": 20, "parentFrameId": 10, "url": "https://inner.example", "name": "inner" }
            ]
        })).await;

        // Recursive nested pointer descent: top(0) -> outer(10) -> inner(20)
        let hit0 = recv_json(&mut peer).await;
        assert_eq!(hit0["params"]["frameId"], 0);
        assert_eq!(hit0["params"]["action"], "iframeHit");
        send_json(&mut peer, json!({ "id": hit0["id"], "result": { "isIframe": true, "frameId": 10, "left": 50.0, "top": 20.0 } })).await;

        let hit1 = recv_json(&mut peer).await;
        assert_eq!(hit1["params"]["frameId"], 10);
        assert_eq!(hit1["params"]["payload"], json!({ "x": 150.0, "y": 100.0 }));
        send_json(&mut peer, json!({ "id": hit1["id"], "result": { "isIframe": true, "frameId": 20, "left": 10.0, "top": 5.0 } })).await;

        let hit2 = recv_json(&mut peer).await;
        assert_eq!(hit2["params"]["frameId"], 20);
        assert_eq!(hit2["params"]["payload"], json!({ "x": 140.0, "y": 95.0 }));
        send_json(&mut peer, json!({ "id": hit2["id"], "result": { "isIframe": false } })).await;

        let ptr = recv_json(&mut peer).await;
        assert_eq!(ptr["params"]["frameId"], 20);
        assert_eq!(ptr["params"]["action"], "pointer");
        assert_eq!(ptr["params"]["payload"]["x"], 140.0);
        assert_eq!(ptr["params"]["payload"]["y"], 95.0);
        send_json(&mut peer, json!({ "id": ptr["id"], "result": { "ok": true } })).await;

        // Screenshot with Clip + scale (0.5 at DPR 2.0 => ImageDetails.scale == 1.0)
        let vp = recv_json(&mut peer).await;
        assert_eq!(vp["params"]["action"], "viewport");
        send_json(&mut peer, json!({ "id": vp["id"], "result": [0, 0, 800, 600, 800, 600, 800, 1200, 2.0] })).await;

        let shot = recv_json(&mut peer).await;
        assert_eq!(shot["method"], "tabs.screenshot");
        assert_eq!(shot["params"]["rect"], json!({ "x": 10.0, "y": 20.0, "width": 120.0, "height": 80.0 }));
        assert_eq!(shot["params"]["scale"], json!(1.0));
        send_json(&mut peer, json!({ "id": shot["id"], "result": { "base64": png_b64_clone, "format": "png" } })).await;

        // Network capture enable error propagates without leaking refcount
        let cap_fail = recv_json(&mut peer).await;
        assert_eq!(cap_fail["method"], "tabs.captureNetwork");
        send_json(&mut peer, json!({ "id": cap_fail["id"], "error": { "code": "protocol", "message": "boom" } })).await;

        // Subsequent network capture enable succeeds, normalizes resource types, preserves redirect_of
        let cap_on = recv_json(&mut peer).await;
        assert_eq!(cap_on["params"]["enabled"], true);
        send_json(&mut peer, json!({ "id": cap_on["id"], "result": { "ok": true } })).await;

        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.request",
            "params": { "tabId": 5, "frameId": 0, "requestId": "req-1", "url": "https://example.com/old", "method": "GET", "resourceType": "main_frame" }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.response",
            "params": { "tabId": 5, "requestId": "req-1", "status": 302, "statusText": "302 Found", "headers": [] }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.finished",
            "params": { "tabId": 5, "requestId": "req-1", "status": 302, "headers": [] }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.request",
            "params": { "tabId": 5, "frameId": 0, "requestId": "req-1:r1", "redirectOf": "https://example.com/old", "url": "https://example.com/new", "method": "GET", "resourceType": "main_frame" }
        })).await;

        let cap_off = recv_json(&mut peer).await;
        assert_eq!(cap_off["params"]["enabled"], false);
        send_json(&mut peer, json!({ "id": cap_off["id"], "result": { "ok": true } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("5")).await.unwrap();
    tab.pointer(PointerEvent::Down { x: 200.0, y: 120.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE }).await.unwrap();

    let img = tab
        .screenshot(Screenshot {
            area: ScreenshotArea::Clip { rect: Rect { x: 10.0, y: 20.0, width: 120.0, height: 80.0 }, beyond_viewport: false },
            format: ImageFormat::Png,
            quality: None,
            scale: 0.5,
        })
        .await
        .unwrap();
    let decoded = decode_png(&img.bytes).unwrap();
    assert_eq!((decoded.width, decoded.height), (120, 80));
    assert!(img.note.is_none());

    assert!(tab.capture().network(NetworkOptions::default()).await.is_err());

    let mut sub = tab.capture().network(NetworkOptions::default()).await.unwrap();
    match sub.recv().await {
        Some(NetworkEvent::Request(r)) => {
            assert_eq!(r.id.as_str(), "req-1");
            assert_eq!(r.resource_type, "Document");
            assert_eq!(r.redirect_of, None);
        }
        other => panic!("expected first hop request, got {other:?}"),
    }
    assert!(matches!(sub.recv().await, Some(NetworkEvent::Response { head, .. }) if head.status == 302));
    assert!(matches!(sub.recv().await, Some(NetworkEvent::Finished { .. })));
    match sub.recv().await {
        Some(NetworkEvent::Request(r)) => {
            assert_eq!(r.id.as_str(), "req-1:r1");
            assert_eq!(r.resource_type, "Document");
            assert_eq!(r.redirect_of.as_deref(), Some("https://example.com/old"));
        }
        other => panic!("expected redirected hop request, got {other:?}"),
    }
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
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );
    let quiet_done = Arc::new(Notify::new());
    let quiet_done_peer = quiet_done.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 77, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;
        quiet_done_peer.notified().await;
        send_json(&mut peer, json!({ "type": "event", "event": "tab.removed", "params": { "tabId": 77 } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("77")).await.unwrap();
    let mut evs = tab.events();
    let quiet = tab.network_quiet(Duration::from_millis(10), Duration::from_millis(200), NetQuietDisarm::Never).await.unwrap();
    assert!(quiet.quiet);
    quiet_done.notify_one();

    assert!(matches!(evs.recv().await.unwrap(), PageEvent::Closed(CloseReason::Closed)));
    let _peer = peer_task.await.unwrap();
}