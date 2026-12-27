use browse_core::{BrowserDriver, DriverError, Modifiers, TargetId};
use serde_json::json;

use crate::tests::{ClientWs, recv_json, send_json, ws_pair};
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

#[tokio::test]
async fn cancelling_release_routes_to_pressed_iframe_with_suppress_click() {
    use browse_core::{MouseButton, PointerEvent};

    let (transport, mut peer) = ws_pair().await;
    let driver = FfExtBrowserDriver::from_transport(
        transport,
        HelloInfo { browser: "Firefox".into(), version: "145.0".into() },
    );

    let peer_task = tokio::spawn(async move {
        async fn expect_iframe_down(peer: &mut ClientWs, navigate_before_reply: bool) {
            let hit0 = recv_json(peer).await;
            assert_eq!(hit0["params"]["frameId"], 0);
            assert_eq!(hit0["params"]["action"], "iframeHit");
            send_json(peer, json!({
                "id": hit0["id"],
                "result": {
                    "docToken": "t0",
                    "result": { "isIframe": true, "frameId": 11, "left": 50.0, "top": 40.0, "transformed": false }
                }
            })).await;

            let hit11 = recv_json(peer).await;
            assert_eq!(hit11["params"]["frameId"], 11);
            assert_eq!(hit11["params"]["action"], "iframeHit");
            send_json(peer, json!({
                "id": hit11["id"],
                "result": { "docToken": "t11", "result": { "isIframe": false } }
            })).await;

            let down = recv_json(peer).await;
            assert_eq!(down["params"]["frameId"], 11);
            assert_eq!(down["params"]["action"], "pointer");
            assert_eq!(down["params"]["payload"]["kind"], "down");
            assert_eq!(down["params"]["payload"]["x"], json!(10.0));
            assert_eq!(down["params"]["payload"]["y"], json!(20.0));
            if navigate_before_reply {
                send_json(peer, json!({
                    "type": "event",
                    "event": "nav.committed",
                    "params": { "tabId": 100, "frameId": 11, "parentFrameId": 0, "url": "https://child2.test" }
                })).await;
            }
            send_json(peer, json!({
                "id": down["id"],
                "result": { "docToken": "t11", "result": { "ok": true } }
            })).await;
        }

        async fn expect_top_cancel_up(peer: &mut ClientWs) {
            let hit0 = recv_json(peer).await;
            assert_eq!(hit0["params"]["frameId"], 0);
            assert_eq!(hit0["params"]["action"], "iframeHit");
            send_json(peer, json!({
                "id": hit0["id"],
                "result": { "docToken": "t0", "result": { "isIframe": false } }
            })).await;

            let up = recv_json(peer).await;
            assert_eq!(up["params"]["frameId"], 0);
            assert_eq!(up["params"]["action"], "pointer");
            assert_eq!(up["params"]["payload"]["kind"], "up");
            assert_eq!(up["params"]["payload"]["suppressClick"], json!(true));
            send_json(peer, json!({
                "id": up["id"],
                "result": { "docToken": "t0", "result": { "ok": true } }
            })).await;
        }

        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 100, "windowId": 1, "url": "https://top.test", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [
                { "frameId": 0, "parentFrameId": -1, "url": "https://top.test", "name": "", "docToken": "t0" },
                { "frameId": 11, "parentFrameId": 0, "url": "https://child.test", "name": "child", "docToken": "t11" }
            ]
        })).await;

        // 1. Press in iframe 11, then cancelling Up fails transiently and retries straight to iframe 11
        //    without re-hit-testing (-1, -1) to frame 0.
        expect_iframe_down(&mut peer, false).await;

        let up_fail = recv_json(&mut peer).await;
        assert_eq!(up_fail["params"]["frameId"], 11);
        assert_eq!(up_fail["params"]["action"], "pointer");
        assert_eq!(up_fail["params"]["payload"]["kind"], "up");
        assert_eq!(up_fail["params"]["payload"]["x"], json!(-1.0));
        assert_eq!(up_fail["params"]["payload"]["y"], json!(-1.0));
        assert_eq!(up_fail["params"]["payload"]["button"], "left");
        assert_eq!(up_fail["params"]["payload"]["clickCount"], json!(0));
        assert_eq!(up_fail["params"]["payload"]["suppressClick"], json!(true));
        assert_eq!(up_fail["params"]["payload"]["expectedDocToken"], "t11");
        send_json(&mut peer, json!({
            "id": up_fail["id"],
            "error": { "code": "refused", "message": "transient" }
        })).await;

        let up_retry = recv_json(&mut peer).await;
        assert_eq!(up_retry["params"]["frameId"], 11);
        assert_eq!(up_retry["params"]["action"], "pointer");
        assert_eq!(up_retry["params"]["payload"]["kind"], "up");
        assert_eq!(up_retry["params"]["payload"]["x"], json!(-1.0));
        assert_eq!(up_retry["params"]["payload"]["y"], json!(-1.0));
        assert_eq!(up_retry["params"]["payload"]["clickCount"], json!(0));
        assert_eq!(up_retry["params"]["payload"]["suppressClick"], json!(true));
        send_json(&mut peer, json!({
            "id": up_retry["id"],
            "result": { "docToken": "t11", "result": { "ok": true } }
        })).await;

        // 2. Once released, a later cancelling Up is no longer pinned to iframe 11.
        expect_top_cancel_up(&mut peer).await;

        // 3. A preflight Stale (detached iframe) clears the remembered frame for later cancelling releases.
        expect_iframe_down(&mut peer, false).await;
        let up_stale = recv_json(&mut peer).await;
        assert_eq!(up_stale["params"]["frameId"], 11);
        assert_eq!(up_stale["params"]["action"], "pointer");
        assert_eq!(up_stale["params"]["payload"]["suppressClick"], json!(true));
        send_json(&mut peer, json!({
            "id": up_stale["id"],
            "error": { "code": "stale", "message": "content script unavailable in frame: 11" }
        })).await;
        expect_top_cancel_up(&mut peer).await;

        // 4. Replacing the iframe's document drops the old press so cancelling Up does not target the new document.
        expect_iframe_down(&mut peer, true).await;
        expect_top_cancel_up(&mut peer).await;

        peer
    });

    let tab = driver.attach(&TargetId::from("100")).await.unwrap();
    let down = PointerEvent::Down {
        x: 60.0,
        y: 60.0,
        button: MouseButton::Left,
        click_count: 1,
        modifiers: Modifiers::NONE,
    };
    let cancel_up = PointerEvent::Up {
        x: -1.0,
        y: -1.0,
        button: MouseButton::Left,
        click_count: 0,
        modifiers: Modifiers::NONE,
    };

    tab.pointer(down).await.unwrap();
    assert!(matches!(tab.pointer(cancel_up).await, Err(DriverError::Refused(_))));
    tab.pointer(cancel_up).await.unwrap();

    tab.pointer(cancel_up).await.unwrap();

    tab.pointer(down).await.unwrap();
    assert!(matches!(tab.pointer(cancel_up).await, Err(DriverError::Stale)));
    tab.pointer(cancel_up).await.unwrap();

    assert!(matches!(tab.pointer(down).await, Err(DriverError::Interrupted { reattached: false, .. })));
    tab.pointer(cancel_up).await.unwrap();

    let _peer = peer_task.await.unwrap();
}

#[tokio::test]
async fn send_input_rpc_rejects_mismatched_expected_doc_before_sending() {
    use browse_core::{Delivery, DocumentId, SideEffect};

    let (transport, mut peer) = ws_pair().await;
    let peer_task = tokio::spawn(async move {
        let attach = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": attach["id"],
            "result": { "tabId": 101, "windowId": 1, "url": "https://a.test", "helpersVersion": EXPECTED_HELPERS_VERSION }
        })).await;
        let frames = recv_json(&mut peer).await;
        send_json(&mut peer, json!({
            "id": frames["id"],
            "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://a.test", "name": "", "docToken": "t0" }]
        })).await;

        // Only the RPC bound to the replacement document may reach the peer.
        let rpc = recv_json(&mut peer).await;
        assert_eq!(rpc["method"], "frame.rpc");
        assert_eq!(rpc["params"]["action"], "pointer");
        assert_eq!(rpc["params"]["payload"]["kind"], "up");
        assert_eq!(rpc["params"]["payload"]["expectedDocToken"], "t1");
        send_json(&mut peer, json!({
            "id": rpc["id"],
            "result": { "docToken": "t1", "result": { "ok": true } }
        })).await;

        peer
    });

    let tab = crate::FfExtTabDriver::attach(transport, 101).await.unwrap();
    let top = tab.shared.top.clone();
    let old_doc = tab.shared.current_doc(&top).unwrap();
    let new_doc = DocumentId::next();
    {
        let mut st = tab.shared.state.lock().unwrap();
        st.frames.get_mut(&top).unwrap().document = new_doc;
        st.doc_tokens.insert(top, "t1".into());
    }

    let stale = tab.send_input_rpc(0, Some(old_doc), "pointer", json!({ "kind": "down" }), SideEffect::Click).await;
    assert!(matches!(stale, Delivery::NotSent(DriverError::Stale)));

    let ok = tab.send_input_rpc(0, Some(new_doc), "pointer", json!({ "kind": "up" }), SideEffect::Click).await;
    assert!(matches!(ok, Delivery::Acked(_)));

    let _peer = peer_task.await.unwrap();
}
