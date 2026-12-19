//! Console capture over the Firefox WebExtension: lease enable/disable, entry parsing, the Labs-off refusal and
//! extensions that predate console capture.

use std::sync::Arc;
use std::time::Duration;

use browse_core::{BrowserDriver, CloseReason, ConsoleEvent, DriverError, TargetId};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::console::console_entry;
use crate::{EXPECTED_HELPERS_VERSION, FfExtBrowserDriver, FfExtTransport, HelloInfo};

type ClientWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_pair() -> (Arc<FfExtTransport>, ClientWs) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(stream).await.unwrap()
    });
    let (client, _) = tokio_tungstenite::connect_async(format!("ws://{addr}")).await.unwrap();
    (FfExtTransport::from_stream(server.await.unwrap()), client)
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

/// Answers the attach and frame listing for tab 9.
async fn answer_attach(peer: &mut ClientWs) {
    let attach = recv_json(peer).await;
    send_json(peer, json!({
        "id": attach["id"],
        "result": { "tabId": 9, "windowId": 1, "url": "https://example.com", "helpersVersion": EXPECTED_HELPERS_VERSION }
    }))
    .await;
    let frames = recv_json(peer).await;
    send_json(peer, json!({ "id": frames["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://example.com" }] })).await;
}

fn driver(transport: Arc<FfExtTransport>) -> Arc<FfExtBrowserDriver> {
    FfExtBrowserDriver::from_transport(transport, HelloInfo { browser: "Firefox".into(), version: "145.0".into() })
}

#[test]
fn console_entry_keeps_only_known_kinds_for_its_tab() {
    let entry = console_entry(
        9,
        &json!({ "tabId": 9, "frameId": 3, "kind": "warning", "text": "careful", "url": "https://example.com/a.js", "line": 12 }),
    )
    .unwrap();
    assert_eq!(entry.kind, "warning");
    assert_eq!(entry.text, "careful");
    assert_eq!(entry.target.as_deref(), Some("iframe"));
    assert_eq!(entry.url.as_deref(), Some("https://example.com/a.js"));
    assert_eq!(entry.line, Some(12));

    assert!(console_entry(9, &json!({ "tabId": 8, "kind": "log", "text": "other tab" })).is_none());
    assert!(console_entry(9, &json!({ "tabId": 9, "kind": "trace", "text": "unknown kind" })).is_none());
    let top = console_entry(9, &json!({ "tabId": 9, "frameId": 0, "kind": "pageerror", "text": "Error: boom" })).unwrap();
    assert_eq!(top.target, None);
    assert_eq!(top.url, None);
}

#[tokio::test]
async fn console_capture_streams_entries_and_disables_its_lease() {
    let (transport, mut peer) = ws_pair().await;
    let driver = driver(transport);

    let peer_task = tokio::spawn(async move {
        answer_attach(&mut peer).await;
        let on = recv_json(&mut peer).await;
        assert_eq!(on["method"], "tabs.captureConsole");
        assert_eq!(on["params"]["tabId"], 9);
        assert_eq!(on["params"]["enabled"], true);
        let lease = on["params"]["leaseId"].as_str().unwrap().to_string();
        send_json(&mut peer, json!({ "id": on["id"], "result": { "ok": true } })).await;
        for params in [
            json!({ "tabId": 4, "frameId": 0, "kind": "log", "text": "not this tab" }),
            json!({ "tabId": 9, "frameId": 0, "kind": "log", "text": "hello 1", "url": "https://example.com/", "line": 3 }),
            json!({ "tabId": 9, "frameId": 0, "kind": "pageerror", "text": "Error: boom" }),
        ] {
            send_json(&mut peer, json!({ "type": "event", "event": "console.entry", "params": params })).await;
        }
        let off = recv_json(&mut peer).await;
        assert_eq!(off["method"], "tabs.captureConsole");
        assert_eq!(off["params"]["enabled"], false);
        assert_eq!(off["params"]["leaseId"], lease);
        send_json(&mut peer, json!({ "id": off["id"], "result": { "ok": true } })).await;
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let mut sub = tab.capture().console().await.unwrap();
    let next = |ev: Option<ConsoleEvent>| match ev {
        Some(ConsoleEvent::Entry(entry)) => entry,
        other => panic!("expected an entry, got {other:?}"),
    };
    let first = next(tokio::time::timeout(Duration::from_secs(3), sub.recv()).await.unwrap());
    assert_eq!((first.kind.as_str(), first.text.as_str(), first.line), ("log", "hello 1", Some(3)));
    let second = next(tokio::time::timeout(Duration::from_secs(3), sub.recv()).await.unwrap());
    assert_eq!((second.kind.as_str(), second.text.as_str()), ("pageerror", "Error: boom"));
    sub.stop().await;

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn console_capture_reports_labs_off_and_old_extensions() {
    let (transport, mut peer) = ws_pair().await;
    let driver = driver(transport);

    let peer_task = tokio::spawn(async move {
        answer_attach(&mut peer).await;
        let off = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": off["id"],
            "error": { "code": "refused", "message": "console capture is off: turn on labs › console capture" }
        }))
        .await;
        let old = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": old["id"],
            "error": { "code": "unsupported", "message": "unknown method: tabs.captureConsole" }
        }))
        .await;
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    match tab.capture().console().await {
        Err(DriverError::Refused(message)) => assert!(message.contains("labs › console capture")),
        Err(other) => panic!("expected refused, got {other:?}"),
        Ok(_) => panic!("expected refused, got a subscription"),
    }
    assert!(matches!(tab.capture().console().await, Err(DriverError::Unsupported("console capture"))));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn console_stop_closes_transport_when_disable_is_unacknowledged() {
    let (transport, mut peer) = ws_pair().await;
    let driver = driver(transport.clone());

    let peer_task = tokio::spawn(async move {
        answer_attach(&mut peer).await;
        let on = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": on["id"], "result": { "ok": true } })).await;
        // Every disable fails, so the only way left to unhook the page is closing the connection.
        for _ in 0..3 {
            let off = recv_json(&mut peer).await;
            assert_eq!(off["method"], "tabs.captureConsole");
            assert_eq!(off["params"]["enabled"], false);
            send_json(&mut peer, json!({ "id": off["id"], "error": { "code": "protocol", "message": "temporary failure" } })).await;
        }
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let sub = tab.capture().console().await.unwrap();
    // Cancelling stop() doesn't cancel the detached disable.
    let _ = tokio::time::timeout(Duration::from_millis(1), sub.stop()).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !transport.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an unacknowledged console disable must close the connection");

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn console_capture_ends_when_the_extension_closes_it() {
    let (transport, mut peer) = ws_pair().await;
    let driver = driver(transport);

    let peer_task = tokio::spawn(async move {
        answer_attach(&mut peer).await;
        let on = recv_json(&mut peer).await;
        send_json(&mut peer, json!({ "id": on["id"], "result": { "ok": true } })).await;
        // Another tab's close is ignored; this tab's ends the capture.
        for tab in [4, 9] {
            send_json(&mut peer, json!({
                "type": "event",
                "event": "console.closed",
                "params": { "tabId": tab, "reason": "labs › console capture was turned off in the Firefox add-on" }
            }))
            .await;
        }
        peer
    });

    let tab = driver.attach(&TargetId::from("9")).await.unwrap();
    let mut sub = tab.capture().console().await.unwrap();
    match tokio::time::timeout(Duration::from_secs(3), sub.recv()).await.unwrap() {
        Some(ConsoleEvent::Closed(CloseReason::Detached(reason))) => assert!(reason.contains("turned off")),
        other => panic!("expected a detached close, got {other:?}"),
    }

    let _peer = peer_task.await.unwrap();
}
