//! Unit tests for `browse-ffext`: P0 eval privilege isolation, packaged helpers/InjectedScript/callHelper,
//! P0 network capture `bodies: false`, P1 lease cancellation & bounded queues, P1 `docToken` reload/reply-before-pump
//! & fail-closed lag, P1 honest synthetic input (scaled iframes, cross-frame drag, cancelled drag, undefined MAIN args),
//! screenshot rect/scale, and `network_quiet` disarm.

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use browse_core::image::{Rgba, decode_png, encode_png};
use browse_core::{
    Arg, BodyKind, BrowserDriver, BrowserEvent, CallOptions, CloseReason, DragOutcome, DriverError, Evaluated, FrameId,
    ImageFormat, Modifiers, MouseButton, NetQuietDisarm, NetworkEvent, NetworkOptions, PageEvent, PointerEvent, Realm,
    Receiver, Rect, RequestId, Returns, Screenshot, ScreenshotArea, TabOptions, TargetId, WindowPlacement, World,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::capture::normalize_resource_type;
use crate::quiet::NetActivity;
use crate::{EXPECTED_HELPERS_VERSION, FfExtBrowserDriver, FfExtTransport, HelloInfo, RpcError};

pub(crate) type ClientWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn firefox(transport: Arc<FfExtTransport>) -> Arc<FfExtBrowserDriver> {
    FfExtBrowserDriver::from_transport(transport, HelloInfo { browser: "Firefox".into(), version: "145.0".into() })
}

pub(crate) async fn ws_pair() -> (Arc<FfExtTransport>, ClientWs) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}")).await.unwrap();
    let server_ws = server.await.unwrap();
    (FfExtTransport::from_ws(server_ws), client)
}

pub(crate) async fn recv_json(ws: &mut ClientWs) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
    match msg {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text message, got {other:?}"),
    }
}

pub(crate) async fn send_json(ws: &mut ClientWs, value: Value) {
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
        is_syntax: false, interrupted: false, wire: None,
    };
    assert!(matches!(err.into_driver_error(), DriverError::Closed(CloseReason::Closed)));

    let forbidden = RpcError {
        code: "forbidden".into(),
        message: "tab 99 not authorized".into(),
        name: None,
        stack: None,
        is_syntax: false, interrupted: false, wire: None,
    };
    assert!(matches!(forbidden.into_driver_error(), DriverError::Refused(_)));

    let win_err = RpcError {
        code: "protocol".into(),
        message: "Invalid window ID: 7".into(),
        name: None,
        stack: None,
        is_syntax: false, interrupted: false, wire: None,
    };
    assert!(matches!(win_err.into_driver_error(), DriverError::Stale));

    // Unsupported payloads are noun phrases, so the driver suffix reads as one sentence.
    let unsupported = |message: &str| {
        RpcError { code: "unsupported".into(), message: message.into(), name: None, stack: None, is_syntax: false, interrupted: false, wire: None }
            .into_driver_error()
            .to_string()
    };
    assert_eq!(
        unsupported("Tab focus traversal requires native browser input"),
        "Tab focus traversal without native browser input is not supported by this browser driver"
    );
    assert_eq!(
        unsupported("focused element is not editable"),
        "text input into an element that is not editable is not supported by this browser driver"
    );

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

    let t_cancel = transport.clone();
    let cancelled = tokio::spawn(async move { t_cancel.send("tabs.windows", json!({})).await });
    let req = recv_json(&mut peer).await;
    cancelled.abort();
    let _ = cancelled.await;
    send_json(&mut peer, json!({ "id": req["id"], "result": {} })).await;

    let t_ok = transport.clone();
    let ok_task = tokio::spawn(async move { t_ok.send("tabs.windows", json!({})).await });
    let req2 = recv_json(&mut peer).await;
    send_json(&mut peer, json!({ "id": req2["id"], "result": { "1": "2" } })).await;
    assert_eq!(ok_task.await.unwrap().unwrap(), json!({ "1": "2" }));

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
    let driver = firefox(transport.clone());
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
        BrowserEvent::TabOpened { target, opener, url, .. } => {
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
async fn attach_rejects_closed_tab_mismatched_helpers_and_cleans_up_lease_on_cancel() {
    // 1. Tab closes while attach is in flight -> fails closed and detaches lease
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);
    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        assert_eq!(attach["method"], "tabs.attach");
        let lease_id = attach["params"]["leaseId"].as_str().unwrap().to_string();
        send_json(&mut peer, json!({ "type": "event", "event": "tab.removed", "params": { "tabId": 88 } })).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 88, "windowId": 1, "url": "https://example.com", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let detach = recv_json(&mut peer).await;
        assert_eq!(detach["method"], "tabs.detach");
        assert_eq!(detach["params"]["leaseId"], lease_id);
        send_json(&mut peer, json!({ "id": detach["id"], "result": { "ok": true } })).await;
        peer
    });
    let err = driver.attach(&TargetId::from("88")).await.err().expect("dead tab must fail attach");
    assert!(matches!(err, DriverError::Closed(CloseReason::Closed)));
    let _peer = peer_task.await.unwrap();

    // 2. Incompatible helpersVersion on attach is rejected with Unsupported and detaches lease
    let (transport2, mut peer2) = ws_pair().await;
    let driver2 = firefox(transport2);
    let peer_task2 = tokio::spawn(async move {
        let attach = recv_json(&mut peer2).await;
        let lease_id = attach["params"]["leaseId"].as_str().unwrap().to_string();
        send_json(&mut peer2, json!({
            "id": attach["id"],
            "result": { "tabId": 89, "windowId": 1, "url": "https://example.com", "helpersVersion": "stale-v0" }
        })).await;
        let detach = recv_json(&mut peer2).await;
        assert_eq!(detach["method"], "tabs.detach");
        assert_eq!(detach["params"]["leaseId"], lease_id);
        send_json(&mut peer2, json!({ "id": detach["id"], "result": { "ok": true } })).await;
        peer2
    });
    let err2 = driver2.attach(&TargetId::from("89")).await.err().expect("stale helpers must fail");
    assert!(matches!(err2, DriverError::Unsupported(_)));
    let _peer2 = peer_task2.await.unwrap();
}

#[tokio::test]
async fn p0_isolated_eval_is_refused_without_wire_send_while_packaged_ops_and_doctoken_work() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 9, "windowId": 1, "url": "https://example.com", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "name": "", "docToken": "doc-A", "helpersVersion": EXPECTED_HELPERS_VERSION },
                { "frameId": 10, "parentFrameId": 0, "url": "https://child.example", "name": "child", "docToken": "doc-C1", "helpersVersion": EXPECTED_HELPERS_VERSION }
            ]
        })).await;

        // 1. Packaged installHelpers sends ONLY named action "installHelpers"
        let req1 = recv_json(&mut peer).await;
        assert_eq!(req1["params"]["action"], "installHelpers");
        assert_eq!(req1["params"]["payload"]["expectedDocToken"], "doc-A");
        send_json(&mut peer, json!({ "id": req1["id"], "result": { "docToken": "doc-A", "result": { "kind": "object", "token": "doc-A:h1" } } })).await;

        // 2. Packaged installInjected(7) sends ONLY named action "installInjected" + frameSeq:7 (never 325KB JS source)
        let req2 = recv_json(&mut peer).await;
        assert_eq!(req2["params"]["action"], "installInjected");
        assert_eq!(req2["params"]["payload"]["frameSeq"], 7);
        send_json(&mut peer, json!({ "id": req2["id"], "result": { "docToken": "doc-A", "result": { "kind": "json", "value": true } } })).await;

        // 3. Packaged callHelper sends ONLY method name + structured specJson (never arbitrary functionDecl)
        let req3 = recv_json(&mut peer).await;
        assert_eq!(req3["params"]["action"], "callHelper");
        assert_eq!(req3["params"]["payload"]["method"], "frameInfo");
        send_json(&mut peer, json!({ "id": req3["id"], "result": { "docToken": "doc-A", "result": { "kind": "json", "value": { "title": "hi" } } } })).await;

        // 3b. A packaged relay script sends ONLY its name + JSON args (never its source)
        let req3b = recv_json(&mut peer).await;
        assert_eq!(req3b["params"]["action"], "packaged");
        assert_eq!(req3b["params"]["payload"], json!({ "name": "handoff-wait", "args": ["h1", 15000], "awaitPromise": true, "expectedDocToken": "doc-A" }));
        send_json(&mut peer, json!({ "id": req3b["id"], "result": { "docToken": "doc-A", "result": { "kind": "json", "value": "pending" } } })).await;

        // 4. Reply-before-pump race: probe returns a DIFFERENT docToken ("doc-B") BEFORE nav.committed is ever sent!
        let req4 = recv_json(&mut peer).await;
        assert_eq!(req4["params"]["action"], "probe");
        send_json(&mut peer, json!({ "id": req4["id"], "result": { "docToken": "doc-B", "result": { "kind": "json", "value": 0 } } })).await;

        // 5. Same-URL reload detected via changed docToken in tabs.frames -> new DocumentId!
        let frames2 = recv_json(&mut peer).await;
        assert_eq!(frames2["method"], "tabs.frames");
        send_json(&mut peer, json!({
            "id": frames2["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "name": "", "docToken": "doc-B", "helpersVersion": EXPECTED_HELPERS_VERSION }
            ]
        })).await;

        // 6. World::Main call preserves Arg::Undefined as tagged { kind: "undefined" }
        let main_call = recv_json(&mut peer).await;
        assert_eq!(main_call["method"], "frame.evalMain");
        assert_eq!(main_call["params"]["args"], json!([{ "kind": "undefined" }, { "kind": "json", "value": 42 }]));
        send_json(&mut peer, json!({ "id": main_call["id"], "result": { "docToken": "doc-B", "result": { "kind": "json", "value": "ok" } } })).await;

        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let mut evs = tab.events();
    let realm = Realm { frame: FrameId::from("9:0"), world: World::Isolated };

    // Arbitrary World::Isolated eval & call MUST be refused BEFORE touching the wire!
    let evil_eval = tab
        .evaluate(
            &realm,
            "browser.storage.local.get('bfxTokens')",
            CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
        )
        .await;
    assert!(matches!(evil_eval, Err(DriverError::Unsupported(msg)) if msg.contains("isolated eval")));

    let evil_call = tab
        .call(
            &Receiver::Global(realm.clone()),
            "async () => await browser.storage.local.get()",
            &[],
            CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
        )
        .await;
    assert!(matches!(evil_call, Err(DriverError::Unsupported(msg)) if msg.contains("isolated eval")));

    // Packaged installHelpers succeeds
    let Evaluated::Object(helpers_ref) = tab
        .evaluate(&realm, browse_page::helpers_source(), CallOptions { returns: Returns::Ref, await_promise: false, user_activation: false })
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected helpers object ref");
    };

    // Arbitrary call on helpers_ref is STILL refused before wire!
    let evil_ref_call = tab
        .call(
            &Receiver::Ref(helpers_ref.clone()),
            "function() { return browser.storage.local.get(); }",
            &[],
            CallOptions { returns: Returns::Json, await_promise: false, user_activation: false },
        )
        .await;
    assert!(matches!(evil_ref_call, Err(DriverError::Unsupported(_))));

    // Packaged installInjected(7) succeeds
    let inj = tab
        .call(
            &Receiver::Ref(helpers_ref.clone()),
            &browse_page::install_injected_source(7),
            &[],
            CallOptions { returns: Returns::Json, await_promise: false, user_activation: false },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(inj, Evaluated::Json(v) if v == json!(true)));

    // Packaged callHelper succeeds
    let call_decl = "function (spec, ...handles) { const args = JSON.parse(spec).map((a) => \"h\" in a ? handles[a.h] : \"u\" in a ? undefined : a.v); return this.frameInfo(...args) }";
    let info = tab
        .call(
            &Receiver::Ref(helpers_ref.clone()),
            call_decl,
            &[Arg::Json(json!("[]"))],
            CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(info, Evaluated::Json(v) if v == json!({ "title": "hi" })));

    // Packaged relay scripts run by name; the same script with extra code is refused before the wire
    let wait_opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
    let wait = browse_page::packaged::HANDOFF_WAIT.call(&[json!("h1"), json!(15000)]);
    let waited = tab.evaluate(&realm, &wait, wait_opts).await.unwrap().unwrap();
    assert!(matches!(waited, Evaluated::Json(v) if v == json!("pending")));
    let smuggled = format!("({})(browser.storage.local.get())", browse_page::packaged::HANDOFF_WAIT.source);
    let smuggled = tab.evaluate(&realm, &smuggled, wait_opts).await;
    assert!(matches!(smuggled, Err(DriverError::Unsupported(msg)) if msg.contains("isolated eval")));

    // Reply-before-pump race: changed docToken immediately returns Stale even without nav.committed!
    let raced = tab
        .evaluate(&realm, "0", CallOptions { returns: Returns::Json, await_promise: false, user_activation: false })
        .await;
    assert!(matches!(raced, Err(DriverError::Stale)));

    // Same-URL reload via refresh_frames mints a brand-new DocumentId and emits FrameDetached + Committed
    let frames_after = tab.frames().await.unwrap();
    assert_ne!(frames_after[0].document, helpers_ref.document);
    assert!(matches!(evs.recv().await.unwrap(), PageEvent::FrameDetached(f) if f.as_str() == "9:10"));
    assert!(matches!(evs.recv().await.unwrap(), PageEvent::Committed { frame, document, .. } if frame.as_str() == "9:0" && document == frames_after[0].document));

    // World::Main call preserves Arg::Undefined cleanly
    let main_realm = Realm { frame: FrameId::from("9:0"), world: World::Main };
    let main_res = tab
        .call(
            &Receiver::Global(main_realm),
            "function(a, b) { return a === undefined ? 'ok' : 'bad'; }",
            &[Arg::Undefined, Arg::Json(json!(42))],
            CallOptions { returns: Returns::Json, await_promise: true, user_activation: false },
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(main_res, Evaluated::Json(v) if v == json!("ok")));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn unsupported_network_never_arms_or_reconciles_an_absent_lease() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(transport, HelloInfo { browser: "Safari".into(), version: "27.2".into() });
    assert_eq!(driver.info().name, "Safari WebExtension");
    let task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "networkQuiet": false } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1 }] })).await;
        for bodies in [true, false] {
            let req = recv_json(&mut peer).await;
            assert_eq!(req["method"], "tabs.captureNetwork");
            assert_eq!(req["params"]["enabled"], true);
            assert_eq!(req["params"]["bodies"], bodies);
            let error = json!({ "code": "unsupported", "message": "network capture unavailable" });
            send_json(&mut peer, json!({ "id": req["id"], "error": error })).await;
        }
        peer
    });
    let tab = driver.attach(&TargetId::from("5")).await.unwrap();
    let quiet = tab.network_quiet(Duration::ZERO, Duration::from_secs(1), NetQuietDisarm::Always).await;
    assert!(matches!(quiet, Err(DriverError::Unsupported("network_quiet"))));
    for bodies in [true, false] {
        let result = tab.capture().network(NetworkOptions { bodies: Some(bodies) }).await;
        assert!(matches!(result, Err(DriverError::Unsupported("network capture"))));
    }
    let _peer = task.await.unwrap();
}

#[tokio::test]
async fn p0_capture_bodies_false_and_mid_flight_cancellation_cleanup_and_disarm() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);

    let enable_received = Arc::new(Notify::new());
    let enable_received_peer = enable_received.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 5, "windowId": 1, "url": "https://example.com", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "docToken": "d1" }]
        })).await;

        // 1. Mid-flight cancellation: peer receives enable, delays reply while caller aborts -> reconcile sends disable!
        let cap_cancel = recv_json(&mut peer).await;
        assert_eq!(cap_cancel["method"], "tabs.captureNetwork");
        assert_eq!(cap_cancel["params"]["enabled"], true);
        assert_eq!(cap_cancel["params"]["bodies"], false);
        let cancel_lease = cap_cancel["params"]["leaseId"].as_str().unwrap().to_string();
        enable_received_peer.notify_one();

        let cap_reconcile = recv_json(&mut peer).await;
        assert_eq!(cap_reconcile["method"], "tabs.captureNetwork");
        assert_eq!(cap_reconcile["params"]["enabled"], false);
        assert_eq!(cap_reconcile["params"]["leaseId"], cancel_lease);
        send_json(&mut peer, json!({ "id": cap_reconcile["id"], "result": { "ok": true } })).await;

        // 2. Active capture with bodies:false passes bodies:false and defensively strips any postData
        let cap_on = recv_json(&mut peer).await;
        assert_eq!(cap_on["params"]["enabled"], true);
        assert_eq!(cap_on["params"]["bodies"], false);
        let active_lease = cap_on["params"]["leaseId"].as_str().unwrap().to_string();
        send_json(&mut peer, json!({ "id": cap_on["id"], "result": { "ok": true } })).await;

        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.request",
            "params": {
                "tabId": 5, "frameId": 0, "requestId": "req-1",
                "url": "https://example.com/login", "method": "POST", "resourceType": "fetch",
                "postData": "should-never-survive-bodies-false"
            }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.sendHeaders",
            "params": { "tabId": 5, "requestId": "req-1", "headers": [["Authorization", "Bearer secret"]] }
        })).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "net.finished",
            "params": { "tabId": 5, "requestId": "req-1", "status": 200, "headers": [] }
        })).await;

        let cap_off = recv_json(&mut peer).await;
        assert_eq!(cap_off["params"]["enabled"], false);
        assert_eq!(cap_off["params"]["leaseId"], active_lease);
        send_json(&mut peer, json!({ "id": cap_off["id"], "result": { "ok": true } })).await;

        // 3. network_quiet first keeps the extension watching for its whole wait (plus slack), then with
        //    NetQuietDisarm::Always sends tabs.disarmNetQuiet
        let arm_req = recv_json(&mut peer).await;
        assert_eq!(arm_req["method"], "tabs.armNetQuiet");
        assert_eq!(arm_req["params"]["tabId"], 5);
        assert_eq!(arm_req["params"]["durationMs"], 600);
        let disarm_req = recv_json(&mut peer).await;
        assert_eq!(disarm_req["method"], "tabs.disarmNetQuiet");
        assert_eq!(disarm_req["params"]["tabId"], 5);
        peer
    });

    let tab = driver.attach(&TargetId::from("5")).await.unwrap();

    // Cancel capture enable mid-flight after peer received it
    let tab_cancel = tab.clone();
    let cancel_task = tokio::spawn(async move {
        let _ = tab_cancel.capture().network(NetworkOptions { bodies: Some(false) }).await;
    });
    enable_received.notified().await;
    cancel_task.abort();
    let _ = cancel_task.await;

    // Start real bodies:false capture and verify postData & request headers are suppressed
    let mut sub = tab.capture().network(NetworkOptions { bodies: None }).await.unwrap();
    match sub.recv().await {
        Some(NetworkEvent::Request(r)) => {
            assert_eq!(r.post_data, None);
            assert!(!r.has_body);
            assert_eq!(r.resource_type, "Fetch");
        }
        other => panic!("expected request, got {other:?}"),
    }
    match sub.recv().await {
        Some(NetworkEvent::Finished { request_headers, .. }) => {
            assert_eq!(request_headers, None);
        }
        other => panic!("expected finished, got {other:?}"),
    }
    sub.stop().await;

    // Verify network_quiet honors disarm
    let quiet = tab.network_quiet(Duration::from_millis(5), Duration::from_millis(100), NetQuietDisarm::Always).await.unwrap();
    assert!(quiet.quiet);

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn p1_honest_input_rejects_scaled_iframe_cross_frame_drag_and_cancelled_drag_and_screenshot_clip() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);

    let png_bytes = solid_png(120, 80);
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let png_b64_clone = png_b64.clone();

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 6, "windowId": 1, "url": "https://example.com", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "name": "", "docToken": "t0" },
                { "frameId": 10, "parentFrameId": 0, "url": "https://child.example", "name": "child", "docToken": "t10" }
            ]
        })).await;

        // 1. Transformed/scaled iframe hit -> pointer returns Unsupported
        let hit_scaled = recv_json(&mut peer).await;
        assert_eq!(hit_scaled["params"]["action"], "iframeHit");
        send_json(&mut peer, json!({
            "id": hit_scaled["id"],
            "result": { "docToken": "t0", "result": { "isIframe": true, "frameId": 10, "left": 50.0, "top": 20.0, "transformed": true } }
        })).await;

        // 2. Cross-frame drag: from hits frame 0, to hits frame 10 -> Unsupported("cross-frame drag")
        let drag_from = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": drag_from["id"], "result": { "docToken": "t0", "result": { "isIframe": false } } })).await;
        let drag_to = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": drag_to["id"],
            "result": { "docToken": "t0", "result": { "isIframe": true, "frameId": 10, "left": 50.0, "top": 20.0, "transformed": false } }
        })).await;
        let drag_to_child = recv_json(&mut peer).await;
        assert_eq!(drag_to_child["params"]["frameId"], 10);
        send_json(&mut peer, json!({ "id": drag_to_child["id"], "result": { "docToken": "t10", "result": { "isIframe": false } } })).await;

        // 3. Same-frame drag where drop is not accepted -> Unsupported
        let d2_from = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": d2_from["id"], "result": { "docToken": "t0", "result": { "isIframe": false } } })).await;
        let d2_to = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": d2_to["id"], "result": { "docToken": "t0", "result": { "isIframe": false } } })).await;
        let d2_exec = recv_json(&mut peer).await;
        assert_eq!(d2_exec["params"]["action"], "drag");
        send_json(&mut peer, json!({ "id": d2_exec["id"], "result": { "docToken": "t0", "result": { "outcome": "not_accepted" } } })).await;

        // 4. Same-frame drag accepted -> Dropped
        let d3_from = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": d3_from["id"], "result": { "docToken": "t0", "result": { "isIframe": false } } })).await;
        let d3_to = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": d3_to["id"], "result": { "docToken": "t0", "result": { "isIframe": false } } })).await;
        let d3_exec = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": d3_exec["id"], "result": { "docToken": "t0", "result": { "outcome": "dropped" } } })).await;

        // 5. Screenshot clip + scale
        let vp = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": vp["id"], "result": { "docToken": "t0", "result": [0, 0, 800, 600, 800, 600, 800, 1200, 2.0] } })).await;
        let shot = recv_json(&mut peer).await;
        assert_eq!(shot["params"]["scale"], json!(1.0));
        send_json(&mut peer, json!({ "id": shot["id"], "result": { "base64": png_b64_clone, "format": "png" } })).await;

        peer
    });

    let tab = driver.attach(&TargetId::from("6")).await.unwrap();

    let scaled = tab
        .pointer(PointerEvent::Down { x: 80.0, y: 40.0, button: MouseButton::Left, click_count: 1, modifiers: Modifiers::NONE })
        .await;
    assert!(matches!(scaled, Err(DriverError::Unsupported("transformed or scaled iframe input"))));

    let xframe = tab.drag((10.0, 10.0), (80.0, 40.0), &[], Modifiers::NONE).await;
    assert!(matches!(xframe, browse_core::DragDelivery::NotSent(DriverError::Unsupported("cross-frame drag"))));

    let unaccepted = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(
        unaccepted,
        browse_core::DragDelivery::Uncertain {
            err: DriverError::Unsupported("a drag the page cancelled or did not accept"),
            button_may_be_held: false,
        }
    ));

    let dropped = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await.into_result().unwrap();
    assert_eq!(dropped, DragOutcome::Dropped);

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

    // Unsupported capability checks
    assert!(matches!(tab.answer_dialog(true, None).await, Err(DriverError::Unsupported("dialog handling"))));
    assert!(matches!(tab.capture().console().await, Err(DriverError::Unsupported("console capture"))));
    assert!(matches!(tab.capture().body(&RequestId::from("r1"), BodyKind::Response).await, Err(DriverError::Unsupported("network response bodies"))));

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
async fn capture_burst_does_not_starve_tab_removed_control_events() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 77, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;

        // Flood 800 high-volume capture events (> 512 control channel capacity), then send tab.removed.
        // Because capture and control channels are isolated, tab.removed is NEVER dropped!
        for i in 0..800 {
            send_json(&mut peer, json!({
                "type": "event",
                "event": "net.request",
                "params": { "tabId": 77, "frameId": 0, "requestId": format!("r-{i}"), "url": "https://example.com/a", "method": "GET", "resourceType": "fetch" }
            })).await;
        }
        send_json(&mut peer, json!({ "type": "event", "event": "tab.removed", "params": { "tabId": 77 } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("77")).await.unwrap();
    let mut evs = tab.events();
    let closed = tokio::time::timeout(Duration::from_secs(3), evs.recv()).await.unwrap().unwrap();
    assert!(matches!(closed, PageEvent::Closed(CloseReason::Closed)));
    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn lifecycle_events_apply_synchronously_before_stale_rpc_reply_and_missing_tokens_fail_closed() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport);

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 88, "windowId": 1, "url": "https://a.test" } })).await;
        let frames1 = recv_json(&mut peer).await;
        assert_eq!(frames1["method"], "tabs.frames");
        send_json(&mut peer, json!({
            "id": frames1["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://a.test", "name": "", "docToken": "tok-1" }]
        })).await;

        // 1. Reply missing docToken MUST fail closed with Stale.
        let req_missing = recv_json(&mut peer).await;
        assert_eq!(req_missing["method"], "frame.rpc");
        send_json(&mut peer, json!({ "id": req_missing["id"], "result": { "result": { "kind": "json", "value": 0 } } })).await;

        // 2. Wire-order race: nav.committed arrives IMMEDIATELY before an RPC reply carrying old tok-1.
        // Because transport applies lifecycle transitions synchronously, the old-token reply MUST be rejected as Stale!
        let req_race = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "type": "event",
            "event": "nav.committed",
            "params": { "tabId": 88, "frameId": 0, "parentFrameId": -1, "url": "https://b.test" }
        })).await;
        send_json(&mut peer, json!({
            "id": req_race["id"],
            "result": { "docToken": "tok-1", "result": { "kind": "json", "value": 0 } }
        })).await;

        // 3. Refresh establishes tok-2, then a subsequent refresh returns docToken: null -> MUST mint a new DocumentId
        // and refuse to preserve tok-2 (so MAIN eval fails closed instead of running on uncertain identity).
        let frames2 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames2["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://b.test", "name": "", "docToken": "tok-2" }]
        })).await;

        let frames3 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames3["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://b.test", "name": "", "docToken": null }]
        })).await;

        // Refresh attempt triggered by MAIN eval when docToken is missing also returns null -> must fail closed.
        let frames4 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames4["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://b.test", "name": "", "docToken": null }]
        })).await;

        peer
    });

    let tab = driver.attach(&TargetId::from("88")).await.unwrap();
    assert!(!tab.capture().default_network_bodies());

    let iso = Realm { frame: browse_core::FrameId::from("88:0"), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };

    // 1. Missing docToken in reply -> Stale
    assert!(matches!(tab.evaluate(&iso, "0", opts).await, Err(DriverError::Stale)));

    // 2. Synchronous nav.committed before old-token reply -> Stale
    assert!(matches!(tab.evaluate(&iso, "0", opts).await, Err(DriverError::Stale)));

    // 3. Establish tok-2 then lose docToken on refresh -> new DocumentId and MAIN eval fails closed
    let f2 = tab.frames().await.unwrap();
    let f3 = tab.frames().await.unwrap();
    assert_ne!(f2[0].document, f3[0].document, "losing docToken must invalidate old DocumentId");
    let main_realm = Realm { frame: f3[0].id.clone(), world: World::Main };
    assert!(matches!(tab.evaluate(&main_realm, "1 + 1", opts).await, Err(DriverError::Stale)));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn capture_cleanup_closes_transport_when_disable_is_unacknowledged() {
    let (transport, mut peer) = ws_pair().await;
    let driver = firefox(transport.clone());

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 91, "windowId": 1, "url": "https://example.com" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com", "docToken": "d91" }]
        })).await;
        let cap_on = recv_json(&mut peer).await;
        assert_eq!(cap_on["params"]["bodies"], false, "omitted bodies defaults to false on Firefox");
        send_json(&mut peer, json!({ "id": cap_on["id"], "result": { "ok": true } })).await;

        // Fail all 3 disable attempts so reconciliation must terminate the transport to revoke browser-side leases.
        for _ in 0..3 {
            let dis = recv_json(&mut peer).await;
            assert_eq!(dis["method"], "tabs.captureNetwork");
            assert_eq!(dis["params"]["enabled"], false);
            send_json(&mut peer, json!({ "id": dis["id"], "error": { "code": "protocol", "message": "temporary failure" } })).await;
        }
        peer
    });

    let tab = driver.attach(&TargetId::from("91")).await.unwrap();
    let sub = tab.capture().network(NetworkOptions::default()).await.unwrap();
    // Even if caller cancels stop() after 1ms, detached cleanup still runs to completion and closes transport!
    let _ = tokio::time::timeout(Duration::from_millis(1), sub.stop()).await;

    tokio::time::timeout(Duration::from_secs(3), async {
        while !transport.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unacknowledged capture disable must close transport to revoke browser-side leases");

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn initial_about_blank_commit_does_not_consume_pending_navigation() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "162.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 95, "windowId": 1, "url": "about:blank" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "about:blank", "docToken": "d0" }]
        })).await;
        let nav = recv_json(&mut peer).await;
        assert_eq!(nav["method"], "tabs.navigate");
        assert_eq!(nav["params"]["url"], "https://example.com");
        send_json(&mut peer, json!({ "id": nav["id"], "result": { "ok": true } })).await;

        // Delayed initial about:blank commit from tabs.create must NOT steal nav_id from https://example.com/.
        send_json(&mut peer, json!({ "type": "event", "event": "nav.committed", "params": { "tabId": 95, "frameId": 0, "parentFrameId": -1, "url": "about:blank" } })).await;
        send_json(&mut peer, json!({ "type": "event", "event": "nav.committed", "params": { "tabId": 95, "frameId": 0, "parentFrameId": -1, "url": "https://example.com/" } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("95")).await.unwrap();
    let mut events = tab.events();
    let nav_id = tab.navigate("https://example.com", None).await.unwrap().expect("nav_id");

    let mut commits = Vec::new();
    while commits.len() < 2 {
        if let PageEvent::Committed { url, navigation, .. } =
            tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap()
        {
            commits.push((url, navigation));
        }
    }
    assert_eq!(commits[0], ("about:blank".to_string(), None));
    assert_eq!(commits[1], ("https://example.com/".to_string(), Some(nav_id)));
    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn late_about_blank_commit_is_ignored_after_target_commit() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "162.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 97, "windowId": 1, "url": "about:blank" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "about:blank", "docToken": "d0" }]
        })).await;
        let nav = recv_json(&mut peer).await;
        assert_eq!(nav["method"], "tabs.navigate");
        assert_eq!(nav["params"]["url"], "https://example.com/");
        send_json(&mut peer, json!({ "id": nav["id"], "result": { "ok": true } })).await;

        send_json(&mut peer, json!({ "type": "event", "event": "nav.committed", "params": { "tabId": 97, "frameId": 0, "parentFrameId": -1, "url": "https://example.com/" } })).await;
        // A stale/late about:blank commit must not replace the committed target document.
        send_json(&mut peer, json!({ "type": "event", "event": "nav.committed", "params": { "tabId": 97, "frameId": 0, "parentFrameId": -1, "url": "about:blank" } })).await;
        send_json(&mut peer, json!({ "type": "event", "event": "nav.completed", "params": { "tabId": 97, "frameId": 0, "url": "https://example.com/" } })).await;

        let frames = recv_json(&mut peer).await;
        assert_eq!(frames["method"], "tabs.frames");
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com/", "docToken": "d0" }]
        })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("97")).await.unwrap();
    let mut events = tab.events();
    let nav_id = tab.navigate("https://example.com/", None).await.unwrap().expect("nav_id");

    let mut commits = Vec::new();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        let loaded = matches!(ev, PageEvent::Loaded { state: browse_core::LoadState::Load, .. });
        if let PageEvent::Committed { url, navigation, .. } = ev {
            commits.push((url, navigation));
        }
        if loaded {
            break;
        }
    }
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
        if let PageEvent::Committed { url, navigation, .. } = ev {
            commits.push((url, navigation));
        }
    }
    assert_eq!(commits, vec![("https://example.com/".to_string(), Some(nav_id))]);
    let frames = tab.frames().await.unwrap();
    assert_eq!(frames[0].url, "https://example.com/");
    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn fission_binding_aborted_does_not_clear_pending_navigation() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "163.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": attach["id"], "result": { "tabId": 96, "windowId": 1, "url": "about:blank" } })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "about:blank", "docToken": "d0" }]
        })).await;
        let nav = recv_json(&mut peer).await;
        assert_eq!(nav["method"], "tabs.navigate");
        send_json(&mut peer, json!({ "id": nav["id"], "result": { "ok": true } })).await;

        // Real Firefox Fission process-swap sequence: nav.started -> nav.aborted (NS_BINDING_ABORTED / 2152398850) -> nav.started -> nav.committed.
        send_json(&mut peer, json!({ "type": "event", "event": "nav.started", "params": { "tabId": 96, "frameId": 0, "parentFrameId": -1, "url": "http://127.0.0.1:9999/simple" } })).await;
        send_json(&mut peer, json!({ "type": "event", "event": "nav.aborted", "params": { "tabId": 96, "frameId": 0, "url": "http://127.0.0.1:9999/simple", "error": "Error code 2152398850" } })).await;
        send_json(&mut peer, json!({ "type": "event", "event": "nav.started", "params": { "tabId": 96, "frameId": 0, "parentFrameId": -1, "url": "http://127.0.0.1:9999/simple" } })).await;
        send_json(&mut peer, json!({ "type": "event", "event": "nav.committed", "params": { "tabId": 96, "frameId": 0, "parentFrameId": -1, "url": "http://127.0.0.1:9999/simple" } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("96")).await.unwrap();
    let mut events = tab.events();
    let nav_id = tab.navigate("http://127.0.0.1:9999/simple", None).await.unwrap().expect("nav_id");

    loop {
        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.unwrap().unwrap();
        assert!(!matches!(ev, PageEvent::NavigationAborted { .. }), "Fission NS_BINDING_ABORTED must not emit NavigationAborted");
        if let PageEvent::Committed { url, navigation, .. } = ev {
            assert_eq!(url, "http://127.0.0.1:9999/simple");
            assert_eq!(navigation, Some(nav_id));
            break;
        }
    }
    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn iframe_pointer_forwards_distinct_screen_coords_from_top_origin() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "163.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 97, "windowId": 1, "url": "https://top.example", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://top.example", "name": "", "docToken": "t0" },
                { "frameId": 11, "parentFrameId": 0, "url": "https://a.example", "name": "a", "docToken": "t11" },
                { "frameId": 12, "parentFrameId": 0, "url": "https://b.example", "name": "b", "docToken": "t12" }
            ]
        })).await;

        // Frame A at (50, 40) with top viewport screen origin (108, 135): top (60, 60) -> local (10, 20), screen (168, 195)
        let hit_a0 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": hit_a0["id"],
            "result": { "docToken": "t0", "result": { "isIframe": true, "frameId": 11, "left": 50.0, "top": 40.0, "transformed": false, "screenOriginX": 108.0, "screenOriginY": 135.0 } }
        })).await;
        let hit_a1 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": hit_a1["id"], "result": { "docToken": "t11", "result": { "isIframe": false } } })).await;
        let ptr_a = recv_json(&mut peer).await;
        assert_eq!(ptr_a["params"]["frameId"], 11);
        assert_eq!(ptr_a["params"]["payload"]["x"], json!(10.0));
        assert_eq!(ptr_a["params"]["payload"]["y"], json!(20.0));
        assert_eq!(ptr_a["params"]["payload"]["screenX"], json!(168.0));
        assert_eq!(ptr_a["params"]["payload"]["screenY"], json!(195.0));
        send_json(&mut peer, json!({ "id": ptr_a["id"], "result": { "docToken": "t11", "result": { "ok": true } } })).await;

        // Frame B at (400, 300) with same local (10, 20): top (410, 320) -> screen (518, 455)
        let hit_b0 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": hit_b0["id"],
            "result": { "docToken": "t0", "result": { "isIframe": true, "frameId": 12, "left": 400.0, "top": 300.0, "transformed": false, "screenOriginX": 108.0, "screenOriginY": 135.0 } }
        })).await;
        let hit_b1 = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": hit_b1["id"], "result": { "docToken": "t12", "result": { "isIframe": false } } })).await;
        let ptr_b = recv_json(&mut peer).await;
        assert_eq!(ptr_b["params"]["frameId"], 12);
        assert_eq!(ptr_b["params"]["payload"]["x"], json!(10.0));
        assert_eq!(ptr_b["params"]["payload"]["y"], json!(20.0));
        assert_eq!(ptr_b["params"]["payload"]["screenX"], json!(518.0));
        assert_eq!(ptr_b["params"]["payload"]["screenY"], json!(455.0));
        send_json(&mut peer, json!({ "id": ptr_b["id"], "result": { "docToken": "t12", "result": { "ok": true } } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("97")).await.unwrap();
    tab.pointer(PointerEvent::Move { x: 60.0, y: 60.0, modifiers: Modifiers::NONE }).await.unwrap();
    tab.pointer(PointerEvent::Move { x: 410.0, y: 320.0, modifiers: Modifiers::NONE }).await.unwrap();
    let _peer = peer_task.await.unwrap();
}
