//! Lifecycle, fail-closed `Caller`, `GoneTab` / `/events/handoff` scoping, orphan-tab cleanup,
//! `sessions.sync` validation, and main-frame/URL guard tests for `/in-app`.

use super::*;
use crate::relay::{KnownBrowser, TabScope};
use crate::serve::{CALLER, Caller, as_internal};

#[tokio::test]
async fn sessions_sync_fails_closed_isolates_sessions_and_toggles_prefer_in_app() {
    let (h, _seen, _ext_events) = connected("profile-sync", 400).await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    let chrome_id = relay.st().links[0].id.clone();

    let default_id = |session: &str| -> Option<String> {
        CALLER.sync_scope(ext_caller(Some("opencode"), Some(session)), || {
            relay.st().default_browser().map(|b| match b {
                BrowserRef::Extension(l) => l.id.clone(),
                BrowserRef::Direct(d) => d.id.clone(),
            })
        })
    };
    let visible = |session: &str| -> bool {
        CALLER.sync_scope(ext_caller(Some("opencode"), Some(session)), || relay.st().in_app_visible_to_caller())
    };
    let browser_default = |status: &Value, id: &str| -> Option<bool> {
        status["browsers"].as_array()?.iter().find(|b| b["id"] == id).and_then(|b| b["default"].as_bool())
    };

    // Connect with no sessions and no protocolVersion (driverVersion-only): fails closed.
    let mut raw = connect_in_app(port, Some(&token), None).await.unwrap();
    send(&mut raw, json!({ "method": "hello", "params": { "driverVersion": IN_APP_DRIVER_VERSION } })).await;
    let ready = next(&mut raw).await;
    assert_eq!(ready["event"], "relay.ready");
    assert!(ready["params"].get("protocolVersion").is_none());
    assert!(!visible("ses_a"));
    assert_eq!(default_id("ses_a").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(browser_default(&get_extension_status(port, &token, Some("opencode"), Some("ses_a")).await, IN_APP_ID), None);

    let (_desktop, events) = spawn_fake_desktop(raw);

    // Malformed sessions.sync is rejected as a whole (no partial truncation/acceptance).
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_a", "bad session!"] }
        }))
        .unwrap();
    // Over-cap sessions.sync is also rejected as a whole.
    let over_cap: Vec<String> = (0..=crate::in_app::MAX_IN_APP_SESSIONS).map(|i| format!("ses_{i}")).collect();
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": over_cap }
        }))
        .unwrap();
    // Valid sync follows; assert previous malformed/over-cap ones did not take effect.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": false, "sessions": ["ses_a"] }
        }))
        .unwrap();
    eventually("ses_a sees in-app", || visible("ses_a")).await;
    {
        let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
        let state = entry.in_app_sessions.as_ref().unwrap().read().unwrap();
        assert_eq!(state.sessions.len(), 1);
        assert!(!state.prefer_in_app);
    }

    // A subsequent malformed roots map leaves the prior valid state intact.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_b"], "roots": { "ses_b": "bad root!" } }
        }))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(visible("ses_a") && !visible("ses_b"));

    // Session A opens an in-app tab; Chrome stays default while preferInApp is false.
    let opened = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    );
    assert_eq!(opened["browser"], IN_APP_ID);
    let st_a = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(browser_default(&st_a["extension"], IN_APP_ID), Some(false));
    assert_eq!(browser_default(&st_a["extension"], &chrome_id), Some(true));
    assert_eq!(st_a["tabs"].as_array().unwrap().len(), 1);

    // Session B (same opencode client, not in sessions) never sees in-app or its tab.
    let st_b = call_json(&call_as(port, &token, Some("opencode"), Some("ses_b"), "status", json!({})).await);
    assert_eq!(browser_default(&st_b["extension"], IN_APP_ID), None);
    assert_eq!(browser_default(&st_b["extension"], &chrome_id), Some(true));
    assert_eq!(st_b["tabs"], json!([]));
    let ext_b = get_extension_status(port, &token, Some("opencode"), Some("ses_b")).await;
    assert_eq!(browser_default(&ext_b, IN_APP_ID), None);
    assert_eq!(ext_b["targets"], json!([]));
    let refused_b = call_as(port, &token, Some("opencode"), Some("ses_b"), "tabs", json!({ "action": "new", "browser": "in-app" })).await;
    assert_eq!(refused_b["isError"], true);
    let msg_b_connected = call_text(&refused_b);
    assert!(msg_b_connected.contains("Check the browser id or open that browser."), "{msg_b_connected}");
    assert!(!msg_b_connected.contains("OpenCode Desktop"), "{msg_b_connected}");

    // Flip preferInApp = true: Session A defaults to in-app; Session B still defaults to Chrome.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_a"] }
        }))
        .unwrap();
    eventually("ses_a defaults to in-app", || default_id("ses_a").as_deref() == Some(IN_APP_ID)).await;
    let st_a = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(browser_default(&st_a["extension"], IN_APP_ID), Some(true));
    assert_eq!(browser_default(&st_a["extension"], &chrome_id), Some(false));
    assert!(st_a["extension"].get("preferredBrowser").is_none());
    assert_eq!(default_id("ses_b").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(relay.preferred_browser(), None);
    assert!(!h.paths.relay_config().exists());

    // Dynamically remove ses_a and add ses_b.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_b"] }
        }))
        .unwrap();
    eventually("ses_b replaces ses_a", || !visible("ses_a") && visible("ses_b")).await;
    assert_eq!(default_id("ses_a").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(default_id("ses_b").as_deref(), Some(IN_APP_ID));

    // Disconnecting /in-app clears and closes sessions without touching config.json.
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
    relay.disconnect_driver(&entry, false).await;
    assert!(relay.st().drivers.is_empty());
    {
        let state = entry.in_app_sessions.as_ref().unwrap().read().unwrap();
        assert!(state.closed && state.sessions.is_empty() && !state.prefer_in_app);
    }
    assert_eq!(default_id("ses_b").as_deref(), Some(chrome_id.as_str()));
    assert!(!h.paths.relay_config().exists());

    // No presence oracle: same error text whether Desktop is connected or disconnected.
    let refused_offline = call_as(port, &token, Some("opencode"), Some("ses_b"), "tabs", json!({ "action": "new", "browser": "in-app" })).await;
    assert_eq!(call_text(&refused_offline), msg_b_connected);

    // Reconnecting without sessions starts fresh (fail closed, preferInApp = false).
    let (_fresh, _) = register_in_app(port, &token, "134.0.1", &[]).await;
    assert!(!visible("ses_b"));
    assert!(!relay.st().driver_by_name(IN_APP_ID).unwrap().prefer_in_app());
}

#[tokio::test]
async fn gone_tab_handoff_events_and_idle_minutes_are_scoped_to_root() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    let (socket, _) = isolation::register_with_roots(
        port,
        &token,
        &["ses_a", "ses_a_sub", "ses_c"],
        json!({ "ses_a_sub": "ses_a" }),
    )
    .await;
    let (_desktop, _events) = spawn_fake_desktop(socket);

    let tab = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_a"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "id": "secret-gone" }),
        )
        .await,
    )["tab"]
        .as_i64()
        .unwrap();

    // idleMinutes must not leak whether another session's tab is idle vs busy (identical to nonexistent tab).
    let idle_c = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_c"),
            "tabs",
            json!({ "action": "close", "tabs": [tab], "idleMinutes": 0 }),
        )
        .await,
    );
    assert_eq!(idle_c, json!({ "closed": [] }));
    assert!(relay.st().tabs.contains_key(&tab));

    // Record a handoff completion on Session A's in-app tab.
    let ev = relay.record_handoff_event("h-in-app-1".into(), tab, "continued");
    assert_eq!(ev.scope, TabScope::Scoped("ses_a".into()));

    let poll = |client: Option<&str>, session: Option<&str>| {
        let auth = format!("Bearer {token}");
        let client = client.map(str::to_string);
        let session = session.map(str::to_string);
        async move {
            let mut headers = vec![("Authorization", auth.as_str())];
            if let Some(c) = client.as_deref() {
                headers.push((browse_core::CLIENT_HEADER, c));
            }
            if let Some(s) = session.as_deref() {
                headers.push((browse_core::SESSION_HEADER, s));
            }
            crate::client::request(port, "GET", "/events/handoff?handoffId=h-in-app-1&waitMs=0", &headers, None, Duration::from_secs(5))
                .await
                .unwrap()
                .json()
                .unwrap()
        }
    };

    assert_eq!(poll(Some("opencode"), Some("ses_a_sub")).await["events"].as_array().unwrap().len(), 1);
    assert_eq!(poll(Some("opencode"), Some("ses_c")).await["events"], json!([]));
    assert_eq!(poll(Some("claude-code"), Some("ses_a")).await["events"], json!([]));
    assert_eq!(poll(None, None).await["events"], json!([]));

    // Close the tab so it moves into GoneTab history.
    let _ = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "close", "tab": tab })).await);
    assert!(relay.st().tabs.gone_tab(tab).is_some());

    // Owning subagent can still read GoneTab state and gone reason.
    let sub_state = CALLER.scope(ext_caller(Some("opencode"), Some("ses_a_sub")), browser.state(tab)).await;
    assert!(sub_state.is_ok());
    let sub_err = CALLER.sync_scope(ext_caller(Some("opencode"), Some("ses_a_sub")), || relay.usable_tab(tab).unwrap_err().to_string());
    assert!(sub_err.contains("is gone"), "{sub_err}");

    // Session C cannot read GoneTab state, gone.why, or chosen-id gone.why.
    let c_state = CALLER.scope(ext_caller(Some("opencode"), Some("ses_c")), browser.state(tab)).await;
    assert!(c_state.err().expect("hidden gone tab must fail").to_string().contains("isn't a browse tab"));
    let c_chosen = CALLER.sync_scope(ext_caller(Some("opencode"), Some("ses_c")), || {
        relay.resolve_chosen_tab("secret-gone").unwrap_err().to_string()
    });
    assert!(c_chosen.contains("No tab has the id `secret-gone`"), "{c_chosen}");
    let c_call = call_as(port, &token, Some("opencode"), Some("ses_c"), "tabs", json!({ "action": "close", "tab": tab })).await;
    assert!(call_text(&c_call).contains("isn't a browse tab"), "{c_call}");

    // Once Desktop disconnects, Scoped GoneTab and HandoffEvent fail closed for everyone.
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
    relay.disconnect_driver(&entry, false).await;
    assert!(CALLER.scope(ext_caller(Some("opencode"), Some("ses_a")), browser.state(tab)).await.is_err());
    assert_eq!(poll(Some("opencode"), Some("ses_a")).await["events"], json!([]));
}

#[tokio::test]
async fn unscoped_caller_fails_closed_and_guards_reject_spoofs() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    // is_opencode matches exact "opencode" or "opencode-*" only.
    assert!(crate::surface::is_opencode("opencode"));
    assert!(crate::surface::is_opencode("OpenCode-desktop"));
    assert!(!crate::surface::is_opencode("not-opencode"));
    assert!(!crate::surface::is_opencode("myopencode"));

    // Pre-existing browsers.json entry claiming "in-app" for another key is reassigned.
    relay.st().known.insert("driver:bidi:legacy".into(), KnownBrowser { id: IN_APP_ID.into(), name: "In App".into() });
    let (reassigned, _) = relay.st().identify(&h.paths, "driver:bidi:legacy", "In App", false);
    assert_eq!(reassigned, "in-app-2");

    // Non-ASCII Origin header is rejected with 403 (even though HeaderValue::to_str() returns Err).
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut req = format!(
            "GET {IN_APP_ROUTE} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: "
        )
        .into_bytes();
        req.extend_from_slice(b"\xff\xfe\r\n\r\n");
        stream.write_all(&req).await.unwrap();
        let mut buf = [0u8; 256];
        let n = stream.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    }

    let (socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;
    let (_desktop, _events) = spawn_fake_desktop(socket);
    let tab = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();

    // "not-opencode" cannot see in-app even with a valid open session ID.
    let spoof = call_json(&call_as(port, &token, Some("not-opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(spoof["connected"], false);

    // Unscoped tokio::spawn (no CALLER, no run_internal) MUST fail closed.
    let r = relay.clone();
    let e = entry.clone();
    let b = h.handle.browser();
    let (cdp_res, input_res, close_res) = tokio::spawn(async move {
        let cdp_res = crate::in_app::send_cdp_for_test(&r, &e, "cef-target-1", "Page.enable", json!({}), None).await;
        let input_res = b.check_input(tab, "click").await;
        let close_res = r.close_or_release_why(tab, "unscoped").await;
        (cdp_res, input_res, close_res)
    })
    .await
    .unwrap();
    assert!(cdp_res.is_err(), "unscoped cdp.send must fail closed");
    assert!(input_res.is_err(), "unscoped check_input must fail closed");
    assert!(close_res.is_err(), "unscoped close must fail closed");
    assert!(relay.st().tabs.contains_key(&tab));

    // POST /drivers/disconnect refuses in-app even for an OpenCode caller with a valid session.
    let auth = format!("Bearer {token}");
    let body = serde_json::to_vec(&json!({ "browser": "in-app" })).unwrap();
    let resp = crate::client::request(
        port,
        "POST",
        "/drivers/disconnect",
        &[
            ("Authorization", auth.as_str()),
            (browse_core::CLIENT_HEADER, "opencode"),
            (browse_core::SESSION_HEADER, "ses_a"),
        ],
        Some(&body),
        Duration::from_secs(5),
    )
    .await
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(resp["disconnected"], false);
    assert!(entry.connected());

    // Explicit Caller::Internal closes cleanly.
    as_internal(relay.close_or_release_why(tab, "idle")).await.unwrap();
    assert!(!relay.st().tabs.contains_key(&tab));
}

#[tokio::test]
async fn orphan_opens_are_closed_lent_ignored_and_https_not_pinned() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    let (mut socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();

    // keeps_display_url only preserves file://, workspace://, artifact:// — never http(s)://.
    assert!(entry.keeps_display_url("file:///ws/a.html", "oc-preview://u/a.html"));
    assert!(entry.keeps_display_url("workspace://ses/a.html", "oc-preview://u/a.html"));
    assert!(entry.keeps_display_url("artifact://x/a.html", "oc-preview://u/a.html"));
    assert!(!entry.keeps_display_url("https://example.com/old", "oc-preview://u/a.html"));
    assert!(!entry.keeps_display_url("http://127.0.0.1:3000/", "oc-preview://u/a.html"));

    // lent: true on tabs.opened is ignored (never creates an invisible tab).
    send(&mut socket, json!({ "type": "event", "event": "tabs.opened", "params": { "targetId": "lent-1", "lent": true } })).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(relay.st().tabs.active_count(), 0);

    // 1. Cancelled tabs.open: late targetId reply triggers an internal tabs.close.
    let r = relay.clone();
    let open_task = tokio::spawn(CALLER.scope(
        Caller::External { client: Some("opencode".into()), session: Some("ses_a".into()) },
        async move { r.create_tab(None, &TabOptions { browser: Some(IN_APP_ID.into()), ..Default::default() }, None, None).await },
    ));
    let open_req = next(&mut socket).await;
    assert_eq!(open_req["method"], "tabs.open");
    let open_id = open_req["id"].as_u64().unwrap();
    open_task.abort();
    let _ = open_task.await;
    // Late reply arrives after cancellation.
    send(&mut socket, json!({ "id": open_id, "result": { "targetId": "orphan-1" } })).await;
    let close_req = next(&mut socket).await;
    assert_eq!(close_req["method"], "tabs.close");
    assert_eq!(close_req["params"]["targetId"], "orphan-1");
    assert!(close_req["params"].get("callerSessionId").is_none());

    // 2. Session closed in Desktop while tabs.open is in flight: target is closed and not published.
    let r = relay.clone();
    let open_task2 = tokio::spawn(CALLER.scope(
        Caller::External { client: Some("opencode".into()), session: Some("ses_a".into()) },
        async move { r.create_tab(None, &TabOptions { browser: Some(IN_APP_ID.into()), ..Default::default() }, None, None).await },
    ));
    let open_req2 = next(&mut socket).await;
    assert_eq!(open_req2["method"], "tabs.open");
    let open_id2 = open_req2["id"].as_u64().unwrap();
    // Desktop closes ses_a before replying to tabs.open.
    send(&mut socket, json!({ "type": "event", "event": "sessions.sync", "params": { "preferInApp": false, "sessions": [] } })).await;
    eventually("ses_a removed", || entry.in_app_sessions.as_ref().unwrap().read().unwrap().sessions.is_empty()).await;
    send(&mut socket, json!({ "id": open_id2, "result": { "targetId": "orphan-2" } })).await;
    // Answer initial CDP attach/frames calls until tabs.close arrives.
    let mut saw_close = false;
    for _ in 0..8 {
        let msg = next(&mut socket).await;
        let id = msg["id"].as_u64().unwrap();
        if msg["method"] == "tabs.close" {
            assert_eq!(msg["params"]["targetId"], "orphan-2");
            assert!(msg["params"].get("callerSessionId").is_none());
            send(&mut socket, json!({ "id": id, "result": {} })).await;
            saw_close = true;
            break;
        }
        let result = if msg["params"]["method"] == "Page.getFrameTree" {
            json!({ "frameTree": { "frame": { "id": "f-2", "loaderId": "l-2", "url": "about:blank", "securityOrigin": "", "mimeType": "text/html" } } })
        } else {
            json!({})
        };
        send(&mut socket, json!({ "id": id, "result": result })).await;
    }
    assert!(saw_close, "expected orphan-2 to be closed");
    assert!(open_task2.await.unwrap().is_err());
    assert_eq!(relay.st().tabs.active_count(), 0);
}
