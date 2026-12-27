//! Reconnect-wait tests for chosen-id calls, `tabs new --id`, and `tabs list`.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chosen_id_calls_and_tabs_list_wait_after_relay_restart() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-wait-restart-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, "profile-restart-wait").await;
    let (_seen, events) = fake_extension(socket, 300);
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = first.handle.relay.clone();
    eventually("the browser", || relay.st().connected()).await;

    let order_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "order-tab", "group": "orders" })).await).unwrap())["tab"].as_i64().unwrap();
    let close_one = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "close-one" })).await).unwrap())["tab"].as_i64().unwrap();
    let close_two = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "close-two" })).await).unwrap())["tab"].as_i64().unwrap();
    relay.persist_now();
    first.handle.stop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::mem::forget(first);

    let second = harness_at(paths.clone()).await;
    let relay = second.handle.relay.clone();

    // `status` stays instant while the paired browser is reconnecting.
    let status = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "status", json!({})))
        .await
        .expect("status must not wait for reconnect");
    let status = text(&serde_json::to_value(status).unwrap());
    assert_eq!(status["extension"]["reconnecting"], true, "{status}");

    let list_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list", "group": "orders" })).await })
    };
    let new_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "new", "id": "order-tab", "url": "https://example.com/dup" })).await })
    };
    let close_one_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "close", "tab": "close-one" })).await })
    };
    let close_two_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "close", "tabs": ["close-two"] })).await })
    };

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!list_call.is_finished(), "tabs list must wait for the reconnecting browser");
    assert!(!new_call.is_finished(), "tabs new with an away chosen id must wait");
    assert!(!close_one_call.is_finished(), "tabs close --tab <chosen> must wait");
    assert!(!close_two_call.is_finished(), "tabs close --tabs [<chosen>] must wait");

    let socket = pair_with_token(second.handle.port(), &paths, "profile-restart-wait").await;
    let (seen, events) = fake_extension(socket, 300);
    for tab in [order_tab, close_one, close_two] {
        events.send(json!({ "method": "debugger.attached", "params": { "tabId": tab, "agent": true } })).unwrap();
    }
    events.send(json!({ "method": "ready" })).unwrap();

    let listed = tokio::time::timeout(Duration::from_secs(5), list_call).await.unwrap().unwrap();
    assert!(!listed.is_error, "{}", tool_text(&listed));
    let listed = text(&serde_json::to_value(listed).unwrap());
    let entry = listed["tabs"].as_array().unwrap().iter().find(|t| t["id"] == "order-tab").cloned();
    assert_eq!(entry.as_ref().and_then(|t| t["tab"].as_i64()), Some(order_tab), "{listed}");

    let reopened = tokio::time::timeout(Duration::from_secs(5), new_call).await.unwrap().unwrap();
    assert!(!reopened.is_error, "{}", tool_text(&reopened));
    let reopened = text(&serde_json::to_value(reopened).unwrap());
    assert_eq!(reopened["tab"], order_tab, "{reopened}");
    assert_eq!(reopened["existed"], true, "{reopened}");
    assert!(seen.commands("tabs.create").is_empty(), "must not open a duplicate tab during reconnect");

    let closed_one = tokio::time::timeout(Duration::from_secs(5), close_one_call).await.unwrap().unwrap();
    assert!(!closed_one.is_error, "{}", tool_text(&closed_one));
    assert_eq!(text(&serde_json::to_value(closed_one).unwrap())["closed"], json!([close_one]));

    let closed_two = tokio::time::timeout(Duration::from_secs(5), close_two_call).await.unwrap().unwrap();
    assert!(!closed_two.is_error, "{}", tool_text(&closed_two));
    assert_eq!(text(&serde_json::to_value(closed_two).unwrap())["closed"], json!([close_two]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chosen_id_and_tabs_list_wait_for_lost_tab_reattach_after_worker_restart() {
    let (h, _seen, _events) = connected("profile-sw-wait", 500).await;
    let relay = h.handle.relay.clone();
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "order-tab" })).await).unwrap())["tab"].as_i64().unwrap();

    relay.set_age_for_test(Duration::from_secs(60));
    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker-stopped");
    eventually("the tab to be away", || {
        let st = relay.st();
        !st.tabs.contains_key(&tab) && st.tabs.away_tab_by_chosen("order-tab") == Some(tab)
    })
    .await;

    // Hold Target.getTargetInfo so `link_ready` marks the link ready while the unannounced tab is still reattaching.
    let answers = TargetUrls::default();
    let hold = Arc::new(Notify::new());
    {
        let mut guard = answers.lock().unwrap();
        guard.queued.insert(tab, VecDeque::from(["!hold:about:blank".to_string()]));
        guard.held.insert(tab, hold.clone());
    }
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-sw-wait").await;
    let (seen, events) = fake_extension_with_urls(socket, 500, answers);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("link marked ready", || relay.st().links.iter().any(|l| l.is_ready())).await;

    let list_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list" })).await })
    };
    let new_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "new", "id": "order-tab" })).await })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!list_call.is_finished(), "tabs list must wait for in-flight lost-tab reattach");
    assert!(!new_call.is_finished(), "tabs new --id must wait for in-flight lost-tab reattach");

    hold.notify_one();

    let listed = tokio::time::timeout(Duration::from_secs(5), list_call).await.unwrap().unwrap();
    assert!(!listed.is_error, "{}", tool_text(&listed));
    let listed = text(&serde_json::to_value(listed).unwrap());
    assert_eq!(listed["tabs"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["tabs"][0]["id"], "order-tab", "{listed}");

    let reopened = tokio::time::timeout(Duration::from_secs(5), new_call).await.unwrap().unwrap();
    assert!(!reopened.is_error, "{}", tool_text(&reopened));
    let reopened = text(&serde_json::to_value(reopened).unwrap());
    assert_eq!(reopened["tab"], tab, "{reopened}");
    assert_eq!(reopened["existed"], true, "{reopened}");
    assert!(seen.commands("tabs.create").is_empty(), "must not open a duplicate tab mid-reattach");
}

#[tokio::test]
async fn tabs_list_and_chosen_id_do_not_wait_when_unpaired_or_past_grace() {
    let h = harness().await;
    let relay = h.handle.relay.clone();

    let listed = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "list" })))
        .await
        .expect("unpaired tabs list must return immediately");
    assert_eq!(text(&serde_json::to_value(listed).unwrap()), json!({ "tabs": [] }));

    let missing = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "close", "tab": "missing" })))
        .await
        .expect("unknown chosen id must fail immediately");
    assert!(missing.is_error && tool_text(&missing).contains("No tab has the id"), "{}", tool_text(&missing));

    pairing::issue_browser_token(&h.paths, "profile-old-offline", None, None).unwrap();
    assert!(relay.st().tabs.insert_restorable(crate::registry::PersistedTab {
        tab: 77,
        local_tab: Some(77),
        target_id: "T77".into(),
        browser_key: "profile-old-offline".into(),
        opener: None,
        options: TabOptions::default(),
        created_at: String::new(),
        chosen: Some("order-tab".into()),
        lent: false,
    }));
    relay.set_age_for_test(Duration::from_secs(60));

    let listed = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "list" })))
        .await
        .expect("paired-offline tabs list past grace must return immediately");
    assert_eq!(text(&serde_json::to_value(listed).unwrap()), json!({ "tabs": [] }));

    for args in [
        json!({ "action": "close", "tab": "order-tab" }),
        json!({ "action": "new", "id": "order-tab" }),
    ] {
        let out = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", args))
            .await
            .expect("chosen-id call past grace must fail immediately");
        assert!(out.is_error && tool_text(&out).contains("isn't connected"), "{}", tool_text(&out));
    }
}

#[tokio::test]
async fn tabs_list_is_instant_when_connected_with_zero_tabs_and_idle_second_profile() {
    let (h, _seen, _events) = connected("profile-a-empty", 600).await;
    pairing::issue_browser_token(&h.paths, "profile-b-closed", None, None).unwrap();
    let listed = tokio::time::timeout(Duration::from_secs(1), tool(&h.handle.relay, "tabs", json!({ "action": "list" })))
        .await
        .expect("connected browser with 0 tabs must not wait on a closed profile with no away tabs");
    assert_eq!(text(&serde_json::to_value(listed).unwrap()), json!({ "tabs": [] }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chosen_id_and_tabs_list_wait_for_reconnecting_second_browser() {
    let (h, _seen_a, _events_a) = connected("profile-a-live", 610).await;
    let relay = h.handle.relay.clone();
    let socket_b = pair_with_token(h.handle.port(), &h.paths, "profile-b-drop").await;
    let (_seen_b, events_b) = fake_extension(socket_b, 650);
    events_b.send(json!({ "method": "ready" })).unwrap();
    eventually("second browser connected", || {
        let st = relay.st();
        st.links.len() == 2 && st.links.iter().all(|l| l.connected())
    })
    .await;

    let b_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "b-tab", "browser": "test-chrome-2" })).await).unwrap())["tab"].as_i64().unwrap();
    relay.set_age_for_test(Duration::from_secs(60));
    let link_b = relay.st().links.iter().find(|l| l.key == "profile-b-drop").unwrap().clone();
    relay.link_closed(&link_b, "worker-stopped");
    eventually("b-tab to be away", || relay.st().tabs.away_tab_by_chosen("b-tab") == Some(b_tab)).await;

    let new_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "new", "id": "b-tab" })).await })
    };
    let list_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list" })).await })
    };

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!new_call.is_finished(), "b-tab must wait for its own browser even while profile-a is connected");
    assert!(!list_call.is_finished(), "tabs list must wait for profile-b's away tab to reconnect");

    let socket_b = pair_with_token(h.handle.port(), &h.paths, "profile-b-drop").await;
    let (seen_b, events_b) = fake_extension(socket_b, 650);
    events_b.send(json!({ "method": "debugger.attached", "params": { "tabId": b_tab, "agent": true } })).unwrap();
    events_b.send(json!({ "method": "ready" })).unwrap();

    let reopened = tokio::time::timeout(Duration::from_secs(5), new_call).await.unwrap().unwrap();
    assert!(!reopened.is_error, "{}", tool_text(&reopened));
    let reopened = text(&serde_json::to_value(reopened).unwrap());
    assert_eq!(reopened["tab"], b_tab, "{reopened}");
    assert_eq!(reopened["existed"], true, "{reopened}");
    assert!(seen_b.commands("tabs.create").is_empty());

    let listed = tokio::time::timeout(Duration::from_secs(5), list_call).await.unwrap().unwrap();
    assert!(!listed.is_error, "{}", tool_text(&listed));
    let listed = text(&serde_json::to_value(listed).unwrap());
    assert!(listed["tabs"].as_array().unwrap().iter().any(|t| t["id"] == "b-tab"), "{listed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tabs_list_browser_filter_scopes_wait_refresh_and_results() {
    let (h, seen_a, _events_a) = connected("profile-a-filter", 700).await;
    let relay = h.handle.relay.clone();
    let socket_b = pair_with_token(h.handle.port(), &h.paths, "profile-b-filter").await;
    let (seen_b, events_b) = fake_extension(socket_b, 750);
    events_b.send(json!({ "method": "ready" })).unwrap();
    eventually("second browser connected", || {
        let st = relay.st();
        st.links.len() == 2 && st.links.iter().all(|l| l.connected())
    })
    .await;

    let a_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "a-tab", "browser": "test-chrome" })).await).unwrap())["tab"].as_i64().unwrap();
    let b_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "b-tab", "browser": "test-chrome-2" })).await).unwrap())["tab"].as_i64().unwrap();

    let a_before = seen_a.cdp("Target.getTargetInfo").len();
    let b_before = seen_b.cdp("Target.getTargetInfo").len();
    let listed_a = tool(&relay, "tabs", json!({ "action": "list", "browser": "test-chrome" })).await;
    assert!(!listed_a.is_error, "{}", tool_text(&listed_a));
    let listed_a = text(&serde_json::to_value(listed_a).unwrap());
    assert_eq!(listed_a["tabs"].as_array().unwrap().len(), 1, "{listed_a}");
    assert_eq!(listed_a["tabs"][0]["tab"], a_tab, "{listed_a}");
    assert!(seen_a.cdp("Target.getTargetInfo").len() > a_before, "requested browser tab should be refreshed");
    assert_eq!(seen_b.cdp("Target.getTargetInfo").len(), b_before, "unrelated browser tab must not be refreshed");

    let unknown = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "list", "browser": "no-such-browser" })))
        .await
        .expect("unknown browser filter must return immediately");
    assert_eq!(text(&serde_json::to_value(unknown).unwrap()), json!({ "tabs": [] }));

    // Age past cold start so B's reconnect wait exercises `last_disconnected`.
    relay.set_age_for_test(Duration::from_secs(60));
    let link_b = relay.st().links.iter().find(|l| l.key == "profile-b-filter").unwrap().clone();
    relay.link_closed(&link_b, "worker-stopped");
    eventually("b-tab to be away", || relay.st().tabs.away_tab_by_chosen("b-tab") == Some(b_tab)).await;

    let listed_a = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "list", "browser": "test-chrome" })))
        .await
        .expect("settled browser A must not wait for disconnected browser B");
    let listed_a = text(&serde_json::to_value(listed_a).unwrap());
    assert_eq!(listed_a["tabs"].as_array().unwrap().len(), 1, "{listed_a}");
    assert_eq!(listed_a["tabs"][0]["id"], "a-tab", "{listed_a}");

    let list_b = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list", "browser": "test-chrome-2" })).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!list_b.is_finished(), "tabs list for disconnected B must wait for B to reconnect");

    let socket_b = pair_with_token(h.handle.port(), &h.paths, "profile-b-filter").await;
    let (_seen_b2, events_b) = fake_extension(socket_b, 750);
    events_b.send(json!({ "method": "debugger.attached", "params": { "tabId": b_tab, "agent": true } })).unwrap();
    eventually("b link unsettled", || relay.st().links.iter().any(|l| l.key == "profile-b-filter" && !l.is_ready())).await;

    let listed_a = tokio::time::timeout(Duration::from_secs(1), tool(&relay, "tabs", json!({ "action": "list", "browser": "test-chrome" })))
        .await
        .expect("settled browser A must not wait for unsettled browser B");
    let listed_a = text(&serde_json::to_value(listed_a).unwrap());
    assert_eq!(listed_a["tabs"].as_array().unwrap().len(), 1, "{listed_a}");
    assert_eq!(listed_a["tabs"][0]["id"], "a-tab", "{listed_a}");
    assert!(!list_b.is_finished(), "tabs list for B must wait until B is ready");

    events_b.send(json!({ "method": "ready" })).unwrap();
    let listed_b = tokio::time::timeout(Duration::from_secs(5), list_b).await.unwrap().unwrap();
    assert!(!listed_b.is_error, "{}", tool_text(&listed_b));
    let listed_b = text(&serde_json::to_value(listed_b).unwrap());
    assert_eq!(listed_b["tabs"].as_array().unwrap().len(), 1, "{listed_b}");
    assert_eq!(listed_b["tabs"][0]["id"], "b-tab", "{listed_b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chosen_id_wait_is_cancelled_by_tools_cancel() {
    let (h, _seen, _events) = connected("profile-cancel-wait", 800).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "order-tab" })).await).unwrap())["tab"].as_i64().unwrap();

    relay.set_age_for_test(Duration::from_secs(60));
    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker-stopped");
    eventually("order-tab to be away", || relay.st().tabs.away_tab_by_chosen("order-tab") == Some(tab)).await;

    let waiting = {
        let relay = relay.clone();
        let req = browse_core::ToolCallRequest { name: "tabs".into(), arguments: json!({ "action": "close", "tab": "order-tab" }) };
        tokio::spawn(async move { crate::serve::call_tool_keyed(&relay, req, None, Some("cancel-chosen-1".into())).await })
    };
    eventually("call registered", || relay.st().calls.running.values().any(|c| c.key.as_deref() == Some("cancel-chosen-1"))).await;
    assert!(!waiting.is_finished(), "chosen-id call must be waiting for reconnect");

    let (status, cancelled) = http(port, "POST", "/tools/cancel", Some(&token), Some(json!({ "call": "cancel-chosen-1" }))).await;
    assert_eq!((status, &cancelled["stopped"]), (200, &json!(true)), "{cancelled}");

    let out = tokio::time::timeout(Duration::from_secs(2), waiting).await.expect("cancel must interrupt chosen-id wait").unwrap().unwrap();
    assert!(out.is_error && tool_text(&out).contains("cancelled"), "{}", tool_text(&out));
    assert!(!tool_text(&out).contains("isn't connected"), "{}", tool_text(&out));
    assert!(relay.st().calls.running.is_empty());
    assert!(relay.st().calls.chosen.is_empty());
    assert!(relay.inflight.lock().unwrap().is_empty());

    // A cancel that wins the race also stops the call without waiting for reconnect.
    let (_, early) = http(port, "POST", "/tools/cancel", Some(&token), Some(json!({ "call": "cancel-chosen-2" }))).await;
    assert_eq!(early["stopped"], false);
    let req = browse_core::ToolCallRequest { name: "tabs".into(), arguments: json!({ "action": "close", "tab": "order-tab" }) };
    let out = tokio::time::timeout(Duration::from_secs(2), crate::serve::call_tool_keyed(&relay, req, None, Some("cancel-chosen-2".into())))
        .await
        .expect("early cancel must not wait for reconnect")
        .unwrap();
    assert!(out.is_error && tool_text(&out).contains("cancelled"), "{}", tool_text(&out));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_close_wakes_concurrent_reconnect_waiters() {
    let (h, _seen, _events) = connected("profile-group-wake", 820).await;
    let relay = h.handle.relay.clone();
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "grp-tab", "group": "cleanup" })).await).unwrap())["tab"].as_i64().unwrap();

    relay.set_age_for_test(Duration::from_secs(60));
    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker-stopped");
    eventually("grp-tab to be away", || relay.st().tabs.away_tab_by_chosen("grp-tab") == Some(tab)).await;

    let close_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "close", "tab": "grp-tab" })).await })
    };
    let list_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list" })).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!close_call.is_finished());
    assert!(!list_call.is_finished());

    let group_closed = tool(&relay, "tabs", json!({ "action": "close", "group": "cleanup" })).await;
    assert!(!group_closed.is_error, "{}", tool_text(&group_closed));
    assert_eq!(text(&serde_json::to_value(group_closed).unwrap())["closed"], json!([tab]));

    let closed = tokio::time::timeout(Duration::from_secs(2), close_call).await.expect("group close must wake chosen-id waiter").unwrap();
    assert!(closed.is_error && tool_text(&closed).contains("No tab has the id"), "{}", tool_text(&closed));

    let listed = tokio::time::timeout(Duration::from_secs(2), list_call).await.expect("group close must wake tabs list waiter").unwrap();
    assert!(!listed.is_error, "{}", tool_text(&listed));
    assert_eq!(text(&serde_json::to_value(listed).unwrap()), json!({ "tabs": [] }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_waits_return_on_shutdown() {
    let (h, _seen, _events) = connected("profile-stop-wait", 840).await;
    let relay = h.handle.relay.clone();
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "stay-tab" })).await).unwrap())["tab"].as_i64().unwrap();

    relay.set_age_for_test(Duration::from_secs(60));
    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker-stopped");
    eventually("stay-tab to be away", || relay.st().tabs.away_tab_by_chosen("stay-tab") == Some(tab)).await;

    let close_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "close", "tab": "stay-tab" })).await })
    };
    let list_call = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "list" })).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!close_call.is_finished());
    assert!(!list_call.is_finished());

    h.handle.stop();

    let closed = tokio::time::timeout(Duration::from_secs(2), close_call).await.expect("shutdown must wake chosen-id waiter").unwrap();
    assert!(closed.is_error, "{}", tool_text(&closed));
    let listed = tokio::time::timeout(Duration::from_secs(2), list_call).await.expect("shutdown must wake tabs list waiter").unwrap();
    assert!(!listed.is_error, "{}", tool_text(&listed));
    assert_eq!(text(&serde_json::to_value(listed).unwrap()), json!({ "tabs": [] }));

    let after = tokio::time::timeout(Duration::from_secs(1), relay.wait_until(Duration::from_secs(10), |_| false))
        .await
        .expect("wait_until after stop must return immediately");
    assert!(!after);
}
