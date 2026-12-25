use browse_core::{BrowserDriver, DriverError, Modifiers, TargetId};
use serde_json::json;

use crate::tests::{recv_json, send_json, ws_pair};
use crate::{EXPECTED_HELPERS_VERSION, FfExtBrowserDriver, HelloInfo};

#[tokio::test]
async fn input_distinguishes_preflight_stale_from_post_send_stale_and_cancelled_drag() {
    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 98, "windowId": 1, "url": "https://a.test", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://a.test", "name": "", "docToken": "t0" }]
        })).await;

        // 1. Cancelled drag already fired `dragstart` -> Uncertain.
        let d_cancel = recv_json(&mut peer).await;
        assert_eq!(d_cancel["params"]["action"], "drag");
        send_json(&mut peer, json!({ "id": d_cancel["id"], "result": { "docToken": "t0", "result": { "outcome": "cancelled" } } })).await;

        // 2. Content-script preflight docToken guard -> NotSent(Stale).
        let d_pre = recv_json(&mut peer).await;
        assert_eq!(d_pre["params"]["action"], "drag");
        send_json(&mut peer, json!({
            "id": d_pre["id"],
            "error": { "code": "stale", "message": "document changed before action drag" }
        })).await;

        // 3. Post-send stale error from background (empty response) -> Uncertain(Interrupted).
        let d_empty = recv_json(&mut peer).await;
        assert_eq!(d_empty["params"]["action"], "drag");
        send_json(&mut peer, json!({
            "id": d_empty["id"],
            "error": { "code": "stale", "message": "empty response from content script" }
        })).await;

        // 4. Post-send docToken mismatch in reply -> Uncertain(Interrupted).
        let d_mismatch = recv_json(&mut peer).await;
        assert_eq!(d_mismatch["params"]["action"], "drag");
        send_json(&mut peer, json!({ "id": d_mismatch["id"], "result": { "docToken": "t1", "result": { "outcome": "dropped" } } })).await;

        // 5. Key preflight docToken guard -> Err(Stale).
        let k_pre = recv_json(&mut peer).await;
        assert_eq!(k_pre["params"]["action"], "key");
        send_json(&mut peer, json!({
            "id": k_pre["id"],
            "error": { "code": "stale", "message": "document changed before action key" }
        })).await;

        // 6. Navigation commits while key is in flight, before old-token reply -> Err(Interrupted { reattached: false }).
        let k_nav = recv_json(&mut peer).await;
        assert_eq!(k_nav["params"]["action"], "key");
        send_json(&mut peer, json!({
            "type": "event",
            "event": "nav.committed",
            "params": { "tabId": 98, "frameId": 0, "parentFrameId": -1, "url": "https://b.test" }
        })).await;
        send_json(&mut peer, json!({ "id": k_nav["id"], "result": { "docToken": "t0", "result": { "ok": true } } })).await;

        // 7. Missing docToken during Rust preflight refresh -> NotSent(Stale) without sending frame.rpc.
        let frames2 = recv_json(&mut peer).await;
        assert_eq!(frames2["method"], "tabs.frames");
        send_json(&mut peer, json!({
            "id": frames2["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://b.test", "name": "", "docToken": null }]
        })).await;

        peer
    });

    let tab = driver.attach(&TargetId::from("98")).await.unwrap();

    let cancelled = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(
        cancelled,
        browse_core::DragDelivery::Uncertain {
            err: DriverError::Unsupported("a drag the page cancelled or did not accept"),
            button_may_be_held: false,
        }
    ));

    let preflight_drag = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(preflight_drag, browse_core::DragDelivery::NotSent(DriverError::Stale)));

    let empty_drag = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(
        empty_drag,
        browse_core::DragDelivery::Uncertain {
            err: DriverError::Interrupted { reattached: false, .. },
            button_may_be_held: false,
        }
    ));

    let mismatch_drag = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(
        mismatch_drag,
        browse_core::DragDelivery::Uncertain {
            err: DriverError::Interrupted { reattached: false, .. },
            button_may_be_held: false,
        }
    ));

    let enter = || browse_core::KeyEvent {
        down: true,
        key: "Enter".into(),
        code: "Enter".into(),
        text: String::new(),
        modifiers: Modifiers::NONE,
        mac: false,
    };
    assert!(matches!(tab.key(enter()).await, Err(DriverError::Stale)));

    let nav_key = tab.key(enter()).await.unwrap_err();
    assert!(matches!(nav_key, DriverError::Interrupted { reattached: false, .. }), "{nav_key:?}");
    assert!(nav_key.is_uncertain_delivery() && !nav_key.is_reattached_interrupt());

    let missing_tok_drag = tab.drag((10.0, 10.0), (20.0, 20.0), &[], Modifiers::NONE).await;
    assert!(matches!(missing_tok_drag, browse_core::DragDelivery::NotSent(DriverError::Stale)));

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn rejected_html5_drags_emit_no_cleanup_pointer_rpcs() {
    use browse_core::DragOutcome;
    use browse_page::TabPage;
    use browse_page::human::Point;
    use browse_page::input::Input;

    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        assert_eq!(attach["method"], "tabs.attach");
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 99, "windowId": 1, "url": "https://a.test", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;

        let frame_list = json!([{ "frameId": 0, "parentFrameId": -1, "url": "https://a.test", "name": "", "docToken": "t0" }]);
        // One tabs.frames from driver.attach, one from TabPage::attach.
        for _ in 0..2 {
            let frames = recv_json(&mut peer).await;
            assert_eq!(frames["method"], "tabs.frames");
            send_json(&mut peer, json!({ "id": frames["id"], "result": frame_list })).await;
        }

        // Neither reset() nor the next Input::new() may insert a pointer move/up RPC between drags.
        for outcome in ["cancelled", "not_accepted", "dropped"] {
            let msg = recv_json(&mut peer).await;
            assert_eq!(msg["method"], "frame.rpc", "unexpected RPC before {outcome} drag: {msg}");
            assert_eq!(msg["params"]["action"], "drag", "unexpected cleanup RPC before {outcome} drag: {msg}");
            send_json(&mut peer, json!({
                "id": msg["id"],
                "result": { "docToken": "t0", "result": { "outcome": outcome } }
            })).await;
        }

        peer
    });

    let tab = driver.attach(&TargetId::from("99")).await.unwrap();
    let page = TabPage::attach(99, tab).await.unwrap();
    let (from, to) = (Point { x: 10.0, y: 20.0 }, Point { x: 80.0, y: 90.0 });

    for label in ["cancelled", "not_accepted"] {
        let mut input = Input::new(&page, false).await;
        let err = input.drag(from, to, 1).await.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<DriverError>(),
                Some(DriverError::Unsupported("a drag the page cancelled or did not accept"))
            ),
            "{label}: {err:?}"
        );
        assert!(input.dispatched(), "{label} drag already fired HTML5 drag events");
        input.reset().await;
    }

    // A subsequent Input::new() runs release_abandoned() and must go straight to the next drag RPC.
    let mut input = Input::new(&page, false).await;
    assert_eq!(input.drag(from, to, 1).await.unwrap(), DragOutcome::Dropped);
    drop(input);

    let _peer = peer_task.await.unwrap();
}
