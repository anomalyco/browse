//! Tests for `handoff({ tab, action: "cancel", handoffId? })` and `handoffId` exposure in `tabs` / `status`.

use super::*;

fn tab_entry(listed: &Value, tab: i64) -> Value {
    listed["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == tab).cloned().unwrap()
}

fn events_for(relay: &crate::relay::Relay, handoff_id: &str) -> Vec<crate::relay::HandoffEvent> {
    relay.st().handoffs.events.iter().filter(|e| e.handoff_id == handoff_id).cloned().collect()
}

#[tokio::test]
async fn cancel_matching_id_clears_card_emits_once_and_unlocks_input() {
    let (h, seen, _events) = connected("profile-handoff-cancel-match", 710).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let started = tool(
        &relay,
        "handoff",
        json!({ "tab": tab, "message": "Sign in, then click Continue", "wait": false, "timeoutSeconds": 30 }),
    )
    .await;
    assert!(!started.is_error, "{started:?}");
    let started_body = text(&serde_json::to_value(&started).unwrap());
    let handoff_id = started_body["handoffId"].as_str().expect("handoffId").to_string();

    // Both `tabs` and `status` expose `handoffId` on the waiting handoff.
    let listed = text(&serde_json::to_value(tool(&relay, "tabs", json!({})).await).unwrap());
    let listed_handoff = tab_entry(&listed, tab)["handoff"].clone();
    assert_eq!(listed_handoff["handoffId"], handoff_id, "{listed}");
    assert_eq!(listed_handoff["message"], "Sign in, then click Continue", "{listed}");
    let status = text(&serde_json::to_value(tool(&relay, "status", json!({})).await).unwrap());
    assert_eq!(tab_entry(&status, tab)["handoff"], listed_handoff, "{status}");

    // Input is blocked with the exact prefix and the cancel hint while waiting.
    let blocked = browser.check_input(tab, "click").await.unwrap_err();
    assert!(blocked.starts_with("browse blocked click: a handoff is waiting on the user in this tab"), "{blocked}");
    assert!(blocked.contains("action \"cancel\""), "{blocked}");

    // Mismatched handoffId errors and leaves the active handoff untouched.
    let wrong = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": "not-this-one" })).await;
    assert!(wrong.is_error, "{wrong:?}");
    let wrong_msg = tool_text(&wrong);
    assert!(wrong_msg.contains(&handoff_id) && wrong_msg.contains("not-this-one"), "{wrong_msg}");
    assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.as_str()), Some(handoff_id.as_str()));
    assert!(browser.check_input(tab, "click").await.is_err());

    let statuses_before = seen.commands("pageStatus.set").len();
    let cancelled = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": handoff_id })).await;
    assert!(!cancelled.is_error, "{cancelled:?}");
    let expected = json!({ "outcome": "cancelled", "tab": tab, "handoffId": handoff_id });
    assert_eq!(text(&serde_json::to_value(&cancelled).unwrap()), expected);
    assert_eq!(cancelled.structured_content, Some(expected));

    assert!(!relay.st().tabs.has_handoff(tab));
    browser.check_input(tab, "click").await.expect("input unlocked after cancel");
    eventually("waiting card cleared", || {
        seen.commands("pageStatus.set")
            .into_iter()
            .skip(statuses_before)
            .any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] != "waiting")
    })
    .await;

    // Give the woken lifecycle task a turn and confirm only a single terminal event was recorded.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let recorded = events_for(&relay, &handoff_id);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].outcome, "cancelled");
    assert_eq!(recorded[0].tab, tab);

    let after_list = text(&serde_json::to_value(tool(&relay, "tabs", json!({})).await).unwrap());
    assert!(tab_entry(&after_list, tab).get("handoff").is_none(), "{after_list}");
}

#[tokio::test]
async fn cancel_without_id_after_continue_when_none_waiting_and_on_closed_or_unknown_tab() {
    let (h, _seen, events) = connected("profile-handoff-cancel-outcomes", 720).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    // Nothing waiting -> { outcome: "none", tab }, is_error: false.
    let none = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel" })).await;
    assert!(!none.is_error, "{none:?}");
    assert_eq!(text(&serde_json::to_value(&none).unwrap()), json!({ "outcome": "none", "tab": tab }));

    // Cancel without handoffId withdraws whichever handoff is waiting on the tab.
    let s1 = relay.start_handoff(tab, "First", Duration::from_secs(30), None).await.unwrap();
    let c1 = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel" })).await;
    assert!(!c1.is_error, "{c1:?}");
    assert_eq!(text(&serde_json::to_value(&c1).unwrap()), json!({ "outcome": "cancelled", "tab": tab, "handoffId": s1.id }));
    assert!(!relay.st().tabs.has_handoff(tab));
    assert_eq!(events_for(&relay, &s1.id).len(), 1);

    // Cancel after the user already clicked Continue reports the winning "continued" outcome without error.
    let s2 = relay.start_handoff(tab, "Second", Duration::from_secs(30), None).await.unwrap();
    events
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": s2.id } }))
        .unwrap();
    eventually("continued event recorded", || events_for(&relay, &s2.id).iter().any(|e| e.outcome == "continued")).await;
    let c2 = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": s2.id })).await;
    assert!(!c2.is_error, "{c2:?}");
    assert_eq!(text(&serde_json::to_value(&c2).unwrap()), json!({ "outcome": "continued", "tab": tab, "handoffId": s2.id }));
    assert_eq!(events_for(&relay, &s2.id).len(), 1);

    // Cancel without handoffId after completion returns "none".
    let after = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel" })).await;
    assert!(!after.is_error, "{after:?}");
    assert_eq!(text(&serde_json::to_value(&after).unwrap()), json!({ "outcome": "none", "tab": tab }));

    // Closed tab with matching finished handoffId returns "closed"; without it (or unknown tab) errors.
    let s3 = relay.start_handoff(tab, "Close me", Duration::from_secs(30), None).await.unwrap();
    let closed = tool(&relay, "tabs", json!({ "action": "close", "tab": tab })).await;
    assert!(!closed.is_error, "{closed:?}");
    eventually("closed event recorded", || events_for(&relay, &s3.id).iter().any(|e| e.outcome == "closed")).await;
    let c3 = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": s3.id })).await;
    assert!(!c3.is_error, "{c3:?}");
    assert_eq!(text(&serde_json::to_value(&c3).unwrap()), json!({ "outcome": "closed", "tab": tab, "handoffId": s3.id }));

    let gone = tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel" })).await;
    assert!(gone.is_error, "{gone:?}");
    let unknown = tool(&relay, "handoff", json!({ "tab": 999_999, "action": "cancel" })).await;
    assert!(unknown.is_error, "{unknown:?}");
}

#[tokio::test]
async fn cancel_on_chosen_id_tab_works_for_async_and_blocking_handoffs() {
    let (h, seen, _events) = connected("profile-handoff-cancel-chosen", 730).await;
    let relay = h.handle.relay.clone();
    let chosen = "work-mail";
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": chosen })).await).unwrap())["tab"]
        .as_i64()
        .unwrap();

    // 1. Non-blocking (wait: false) handoff on a chosen-id tab.
    let async_out = tool(&relay, "handoff", json!({ "tab": chosen, "message": "Approve", "wait": false })).await;
    assert!(!async_out.is_error, "{async_out:?}");
    let async_id = text(&serde_json::to_value(&async_out).unwrap())["handoffId"].as_str().unwrap().to_string();
    let cancel_async = tool(&relay, "handoff", json!({ "tab": chosen, "action": "cancel", "handoffId": async_id })).await;
    assert!(!cancel_async.is_error, "{}", tool_text(&cancel_async));
    assert_eq!(
        text(&serde_json::to_value(&cancel_async).unwrap()),
        json!({ "outcome": "cancelled", "tab": tab, "handoffId": async_id })
    );

    // 2. Blocking (wait: true) handoff on a chosen-id tab.
    let statuses_before = seen.commands("pageStatus.set").len();
    let blocking = {
        let relay = relay.clone();
        tokio::spawn(async move {
            tool(&relay, "handoff", json!({ "tab": chosen, "message": "Enter code", "timeoutSeconds": 30 })).await
        })
    };
    eventually("blocking handoff card shown", || {
        relay.st().tabs.has_handoff(tab)
            && seen
                .commands("pageStatus.set")
                .into_iter()
                .skip(statuses_before)
                .any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
    })
    .await;
    let blocking_id = relay.st().tabs.handoff(tab).unwrap().id.clone();

    let cancel_blocking = tool(&relay, "handoff", json!({ "tab": chosen, "action": "cancel" })).await;
    assert!(!cancel_blocking.is_error, "{}", tool_text(&cancel_blocking));
    assert_eq!(
        text(&serde_json::to_value(&cancel_blocking).unwrap()),
        json!({ "outcome": "cancelled", "tab": tab, "handoffId": blocking_id })
    );

    let blocking_out = tokio::time::timeout(Duration::from_secs(3), blocking).await.unwrap().unwrap();
    assert!(blocking_out.is_error, "start call still marks non-continued outcome as is_error: {blocking_out:?}");
    assert_eq!(text(&serde_json::to_value(&blocking_out).unwrap()), json!({ "outcome": "cancelled", "tab": tab }));
    assert_eq!(events_for(&relay, &blocking_id).len(), 1);
}

#[tokio::test]
async fn cancel_on_away_tab_does_not_stall() {
    let (h, _seen, _events) = connected("profile-handoff-cancel-away", 740).await;
    let relay = h.handle.relay.clone();
    let tab_num = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let tab_chosen = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "away-login" })).await).unwrap())["tab"]
        .as_i64()
        .unwrap();

    let s_num = relay.start_handoff(tab_num, "Wait", Duration::from_secs(30), None).await.unwrap();
    let s_chosen = relay.start_handoff(tab_chosen, "Wait", Duration::from_secs(30), None).await.unwrap();

    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker stopped");
    eventually("tabs moved to Away", || relay.st().tabs.is_away(tab_num) && relay.st().tabs.is_away(tab_chosen)).await;

    let c_num = tokio::time::timeout(
        Duration::from_secs(1),
        tool(&relay, "handoff", json!({ "tab": tab_num, "action": "cancel", "handoffId": s_num.id })),
    )
    .await
    .expect("cancel on Away numeric tab must not stall in await_tab");
    assert!(!c_num.is_error, "{c_num:?}");
    assert_eq!(text(&serde_json::to_value(&c_num).unwrap()), json!({ "outcome": "cancelled", "tab": tab_num, "handoffId": s_num.id }));
    assert!(!relay.st().tabs.has_handoff(tab_num));
    assert_eq!(events_for(&relay, &s_num.id).len(), 1);

    let c_chosen = tokio::time::timeout(
        Duration::from_secs(1),
        tool(&relay, "handoff", json!({ "tab": "away-login", "action": "cancel" })),
    )
    .await
    .expect("cancel on Away chosen-id tab must not stall in await_chosen_tab");
    assert!(!c_chosen.is_error, "{c_chosen:?}");
    assert_eq!(
        text(&serde_json::to_value(&c_chosen).unwrap()),
        json!({ "outcome": "cancelled", "tab": tab_chosen, "handoffId": s_chosen.id })
    );
    assert!(!relay.st().tabs.has_handoff(tab_chosen));

    let again = tokio::time::timeout(
        Duration::from_secs(1),
        tool(&relay, "handoff", json!({ "tab": tab_num, "action": "cancel" })),
    )
    .await
    .expect("cancel with nothing waiting on Away tab must not stall");
    assert!(!again.is_error, "{again:?}");
    assert_eq!(text(&serde_json::to_value(&again).unwrap()), json!({ "outcome": "none", "tab": tab_num }));

    let missing = tokio::time::timeout(
        Duration::from_secs(1),
        tool(&relay, "handoff", json!({ "tab": "missing-away", "action": "cancel" })),
    )
    .await
    .expect("cancel on unknown chosen id while disconnected must not stall");
    assert!(missing.is_error, "{missing:?}");
}

#[tokio::test]
async fn cancel_while_detached_awaits_reattach_after_handoff() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-handoff-cancel-reattach", 750, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let started = relay.start_handoff(tab, "Passkey sign-in", Duration::from_secs(30), None).await.unwrap();

    events
        .send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } }))
        .unwrap();
    eventually("tab records deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.is_detached())
    })
    .await;

    let release = Arc::new(Notify::new());
    {
        let mut answers = urls.lock().unwrap();
        answers.queued.insert(tab, VecDeque::from(["!hold:https://example.com/after-cancel".to_string()]));
        answers.held.insert(tab, release.clone());
    }
    let attaches_before = seen.commands("debugger.attach").len();
    let auto_attaches_before = seen.cdp("Target.setAutoAttach").len();

    let cancel_task = {
        let relay = relay.clone();
        let id = started.id.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": id })).await })
    };

    eventually("reattach starts", || seen.commands("debugger.attach").len() > attaches_before).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!cancel_task.is_finished(), "cancel must wait for reattach_after_handoff");
    assert!(events_for(&relay, &started.id).is_empty(), "handoff.finished must wait for reattach_after_handoff");
    assert_eq!(seen.cdp("Target.setAutoAttach").len(), auto_attaches_before);

    release.notify_one();
    let out = tokio::time::timeout(Duration::from_secs(3), cancel_task).await.unwrap().unwrap();
    assert!(!out.is_error, "{out:?}");
    assert_eq!(text(&serde_json::to_value(&out).unwrap()), json!({ "outcome": "cancelled", "tab": tab, "handoffId": started.id }));
    assert!(seen.cdp("Target.setAutoAttach").len() > auto_attaches_before);
    assert_eq!(relay.st().tabs.get(&tab).map(|t| t.url.as_str()), Some("https://example.com/after-cancel"));
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.attach.is_detached()));

    let recorded = events_for(&relay, &started.id);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].outcome, "cancelled");
}

#[tokio::test]
async fn cancel_during_start_handoff_and_argument_schemas() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = connected_with_urls("profile-handoff-cancel-start", 760, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    // Hold `pageStatus.set` while `start_handoff` is in flight; `cancel` must not deadlock and must emit once.
    let release = Arc::new(Notify::new());
    urls.lock().unwrap().hold_command.insert(("pageStatus.set".to_string(), tab), release.clone());
    let start_task = {
        let relay = relay.clone();
        tokio::spawn(async move { relay.start_handoff(tab, "Sign in", Duration::from_secs(30), None).await })
    };
    eventually("waiting pageStatus.set in flight", || {
        relay.st().tabs.has_handoff(tab)
            && seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
    })
    .await;
    let id = relay.st().tabs.handoff(tab).unwrap().id.clone();

    let cancelled = tokio::time::timeout(
        Duration::from_secs(2),
        tool(&relay, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": id })),
    )
    .await
    .expect("cancel during start_handoff must not hang");
    assert!(!cancelled.is_error, "{cancelled:?}");
    assert_eq!(text(&serde_json::to_value(&cancelled).unwrap()), json!({ "outcome": "cancelled", "tab": tab, "handoffId": id }));

    release.notify_one();
    let started = tokio::time::timeout(Duration::from_secs(3), start_task).await.unwrap().unwrap().unwrap();
    let waited = tokio::time::timeout(Duration::from_secs(3), started.wait()).await.unwrap().unwrap();
    assert_eq!(waited.outcome, "cancelled");
    assert!(!relay.st().tabs.has_handoff(tab));
    let recorded = events_for(&relay, &id);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].outcome, "cancelled");

    // Boundary parsing: `message` is required on start; explicit null/invalid action and handoffId (and handoffId on
    // start) are rejected without disturbing an active waiting handoff.
    let waiting = relay.start_handoff(tab, "Stay waiting", Duration::from_secs(30), None).await.unwrap();
    for bad in [
        json!({ "tab": tab }),
        json!({ "tab": tab, "action": "start" }),
        json!({ "tab": tab, "action": "start", "message": "   " }),
        json!({ "tab": tab, "action": null }),
        json!({ "tab": tab, "action": null, "message": "Replace?" }),
        json!({ "tab": tab, "action": "stop" }),
        json!({ "tab": tab, "action": 42 }),
        json!({ "tab": tab, "action": "cancel", "handoffId": null }),
        json!({ "tab": tab, "action": "cancel", "handoffId": "" }),
        json!({ "tab": tab, "action": "cancel", "handoffId": "   " }),
        json!({ "tab": tab, "action": "cancel", "handoffId": 123 }),
        json!({ "tab": tab, "action": "start", "message": "Replace?", "handoffId": "" }),
        json!({ "tab": tab, "action": "start", "message": "Replace?", "handoffId": null }),
        json!({ "tab": tab, "action": "start", "message": "Replace?", "handoffId": waiting.id }),
        json!({ "tab": tab, "message": "Replace?", "handoffId": waiting.id }),
    ] {
        let out = tool(&relay, "handoff", bad.clone()).await;
        assert!(out.is_error, "expected error for {bad}: {out:?}");
        assert_eq!(
            relay.st().tabs.handoff(tab).map(|h| h.id.as_str()),
            Some(waiting.id.as_str()),
            "waiting handoff must remain intact after {bad}"
        );
    }
    assert!(events_for(&relay, &waiting.id).is_empty());

    // Schemas: handoff requires only `tab`; demonstrate stays unchanged with `["message", "tab"]`.
    let specs: Vec<_> = crate::tools::tools().into_iter().map(|t| t.spec()).collect();
    let handoff = specs.iter().find(|s| s.name == "handoff").unwrap();
    assert_eq!(handoff.input_schema["required"], json!(["tab"]));
    assert_eq!(handoff.input_schema["properties"]["action"]["enum"], json!(["start", "cancel"]));
    assert_eq!(handoff.input_schema["properties"]["handoffId"]["type"], "string");
    for key in ["message", "timeoutSeconds", "wait"] {
        let desc = handoff.input_schema["properties"][key]["description"].as_str().unwrap();
        assert!(desc.starts_with("start: "), "{key}: {desc}");
    }

    let demonstrate = specs.iter().find(|s| s.name == "demonstrate").unwrap();
    assert_eq!(demonstrate.input_schema["required"], json!(["message", "tab"]));
    let demo_props = demonstrate.input_schema["properties"].as_object().unwrap();
    assert!(!demo_props.contains_key("action") && !demo_props.contains_key("handoffId") && !demo_props.contains_key("wait"));
}

#[tokio::test]
async fn cancel_async_handoff_on_chosen_id_returns_badge_and_status_to_idle() {
    let (h, seen, _events) = connected("profile-handoff-cancel-idle", 770).await;
    let relay = h.handle.relay.clone();
    let chosen = "idle-mail";
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": chosen })).await).unwrap())["tab"]
        .as_i64()
        .unwrap();

    let started = tool(&relay, "handoff", json!({ "tab": chosen, "message": "Approve", "wait": false })).await;
    assert!(!started.is_error, "{started:?}");
    let id = text(&serde_json::to_value(&started).unwrap())["handoffId"].as_str().unwrap().to_string();
    eventually("waiting card shown", || {
        seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
    })
    .await;

    // Let the start call's 1.5 s idle timer elapse so only cancel's own `note_call_tab` schedules the return to idle.
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let statuses_before = seen.commands("pageStatus.set").len();
    let badges_before = seen.commands("action.setBadge").len();

    let cancelled = tool(&relay, "handoff", json!({ "tab": chosen, "action": "cancel", "handoffId": id })).await;
    assert!(!cancelled.is_error, "{}", tool_text(&cancelled));

    eventually_within("final badge and status return to ON/attached", Duration::from_secs(4), || {
        let last_badge = seen.commands("action.setBadge").into_iter().skip(badges_before).rfind(|c| c["params"]["tabId"] == tab);
        let last_status = seen.commands("pageStatus.set").into_iter().skip(statuses_before).rfind(|c| c["params"]["tabId"] == tab);
        last_badge.is_some_and(|c| c["params"]["text"] == "ON")
            && last_status.is_some_and(|c| c["params"]["status"]["state"] == "attached")
    })
    .await;
}

#[tokio::test]
async fn stale_handoff_status_and_badge_do_not_overwrite_replacement() {
    let (h, seen, _events) = connected("profile-handoff-cancel-fence", 780).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    // Poll `start_handoff` for A once on the current-thread runtime so A registers and spawns its badge task without
    // letting that task enqueue yet; then cancel A and start B before yielding.
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let start_a = relay.start_handoff(tab, "Stale A", Duration::from_secs(30), None);
    tokio::pin!(start_a);
    assert!(std::future::Future::poll(start_a.as_mut(), &mut cx).is_pending());
    let a_id = relay.st().tabs.handoff(tab).unwrap().id.clone();

    let cancel_a = relay.cancel_handoff(tab, Some(&a_id));
    tokio::pin!(cancel_a);
    let cancel_first = std::future::Future::poll(cancel_a.as_mut(), &mut cx);
    assert!(!relay.st().tabs.has_handoff(tab));

    let b = relay.start_handoff(tab, "Fresh B", Duration::from_secs(30), None).await.unwrap();
    let cancelled = match cancel_first {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => cancel_a.await,
    }
    .unwrap();
    assert_eq!(cancelled, crate::presentation::CancelHandoff::Cancelled { id: a_id.clone(), outcome: "cancelled" });

    let a = tokio::time::timeout(Duration::from_secs(3), start_a).await.unwrap().unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(3), a.wait()).await.unwrap().unwrap().outcome, "cancelled");

    eventually("B badge sent", || {
        seen.commands("action.setBadge")
            .iter()
            .any(|c| c["params"]["tabId"] == tab && c["params"]["title"].as_str().is_some_and(|t| t.contains("Fresh B")))
    })
    .await;
    assert!(
        seen.commands("action.setBadge").iter().all(|c| !c["params"]["title"].as_str().is_some_and(|t| t.contains("Stale A"))),
        "stale A badge must be skipped when B replaced A before enqueue"
    );

    // Also verify a delayed `pageStatus.set` and `action.setBadge` fenced on A skip enqueue while B is active.
    let (link, local, attachment_epoch) = {
        let st = relay.st();
        let (link, local) = st.browser_tab(tab).unwrap();
        (link, local, st.tabs.get(&tab).unwrap().attachment_epoch)
    };
    let statuses_before = seen.commands("pageStatus.set").len();
    let badges_before = seen.commands("action.setBadge").len();
    let stale_status = relay
        .ext_tab_on_fenced_if(
            &link,
            tab,
            local,
            attachment_epoch,
            "pageStatus.set",
            json!({ "status": { "state": "waiting", "owner": "session", "message": "Stale A", "handoffId": a_id } }),
            |st| st.tabs.handoff(tab).is_some_and(|h| h.id == a_id),
        )
        .await
        .unwrap();
    assert_eq!(stale_status, None);
    let stale_badge = relay
        .ext_tab_on_fenced_if(
            &link,
            tab,
            local,
            attachment_epoch,
            "action.setBadge",
            json!({ "text": "WAIT", "color": "#2563eb", "title": "Stale A" }),
            |st| st.tabs.handoff(tab).is_some_and(|h| h.id == a_id),
        )
        .await
        .unwrap();
    assert_eq!(stale_badge, None);

    // Flush the link with a command fenced on active handoff B to prove A's calls were never enqueued.
    let active_reply = relay
        .ext_tab_on_fenced_if(
            &link,
            tab,
            local,
            attachment_epoch,
            "pageStatus.set",
            json!({ "status": { "state": "waiting", "owner": "session", "message": "Fresh B", "handoffId": b.id } }),
            |st| st.tabs.handoff(tab).is_some_and(|h| h.id == b.id),
        )
        .await
        .unwrap();
    assert_eq!(active_reply, Some(json!({})));
    let new_statuses: Vec<_> = seen.commands("pageStatus.set").into_iter().skip(statuses_before).collect();
    assert!(new_statuses.iter().all(|c| c["params"]["status"]["handoffId"] != a_id), "{new_statuses:?}");
    assert_eq!(new_statuses.last().unwrap()["params"]["status"]["handoffId"], b.id);
    assert_eq!(seen.commands("action.setBadge").len(), badges_before);

    let st = relay.st();
    assert_eq!(st.tabs.handoff(tab).map(|h| h.id.as_str()), Some(b.id.as_str()));
    assert_eq!(st.tabs.presented(tab).and_then(|p| p.status.as_ref()).map(|s| &s["handoffId"]), Some(&json!(b.id)));
}

#[tokio::test]
async fn stale_refresh_worker_does_not_overwrite_replacement_handoff() {
    let (h, seen, _events) = connected("profile-handoff-cancel-refresh-fence", 810).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let a = relay.start_handoff(tab, "Handoff A", Duration::from_secs(30), None).await.unwrap();
    eventually("A badge sent and presentation idle", || {
        relay.st().tabs.presented(tab).is_some_and(|p| !p.busy)
            && seen
                .commands("action.setBadge")
                .iter()
                .any(|c| c["params"]["tabId"] == tab && c["params"]["title"].as_str().is_some_and(|t| t.contains("Handoff A")))
    })
    .await;

    // Poll `cancel_handoff` once so it withdraws A and spawns the refresh worker, then capture its `(worker, epoch)`
    // and register/enqueue handoff B before yielding to the worker.
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let cancel_a = relay.cancel_handoff(tab, Some(&a.id));
    tokio::pin!(cancel_a);
    let cancel_first = std::future::Future::poll(cancel_a.as_mut(), &mut cx);
    assert!(!relay.st().tabs.has_handoff(tab));
    let (link, local, attachment_epoch, stale_worker, stale_epoch) = {
        let st = relay.st();
        let (link, local) = st.browser_tab(tab).unwrap();
        let presented = st.tabs.presented(tab).unwrap();
        (link, local, st.tabs.get(&tab).unwrap().attachment_epoch, presented.worker, presented.epoch)
    };

    let b = relay.start_handoff(tab, "Handoff B", Duration::from_secs(30), None).await.unwrap();
    let cancelled = match cancel_first {
        std::task::Poll::Ready(result) => result,
        std::task::Poll::Pending => cancel_a.await,
    }
    .unwrap();
    assert_eq!(cancelled, crate::presentation::CancelHandoff::Cancelled { id: a.id.clone(), outcome: "cancelled" });

    eventually("B badge sent and refresh worker settled", || {
        relay.st().tabs.presented(tab).is_some_and(|p| !p.busy)
            && seen
                .commands("action.setBadge")
                .iter()
                .any(|c| c["params"]["tabId"] == tab && c["params"]["title"].as_str().is_some_and(|t| t.contains("Handoff B")))
    })
    .await;

    let (current_worker, b_epoch, b_status, b_badge) = {
        let st = relay.st();
        let presented = st.tabs.presented(tab).unwrap();
        (presented.worker, presented.epoch, presented.status.clone().unwrap(), presented.badge.clone().unwrap())
    };
    assert_ne!(b_epoch, stale_epoch);
    let b_pos = seen
        .commands("pageStatus.set")
        .iter()
        .position(|c| c["params"]["tabId"] == tab && c["params"]["status"]["handoffId"] == b.id)
        .expect("B waiting card sent");
    assert!(
        seen.commands("pageStatus.set")
            .iter()
            .skip(b_pos)
            .all(|c| c["params"]["tabId"] != tab || c["params"]["status"]["handoffId"] == b.id),
        "refresh worker must not overwrite B's waiting card"
    );

    // Simulate a refresh worker that passed its pre-send snapshot before B bumped `presented.epoch` (or a superseded
    // worker on B's epoch): both `action.setBadge` and `pageStatus.set` must skip enqueue under the `State` lock.
    let statuses_before = seen.commands("pageStatus.set").len();
    let badges_before = seen.commands("action.setBadge").len();
    for (worker, epoch) in [(stale_worker, stale_epoch), (current_worker.wrapping_add(1), b_epoch)] {
        let stale_badge = relay
            .send_presentation_fenced(
                &link,
                tab,
                local,
                attachment_epoch,
                worker,
                epoch,
                "action.setBadge",
                json!({ "text": "ON", "color": "#16a34a", "title": "Stale attached" }),
            )
            .await
            .unwrap();
        assert_eq!(stale_badge, None);
        let stale_status = relay
            .send_presentation_fenced(
                &link,
                tab,
                local,
                attachment_epoch,
                worker,
                epoch,
                "pageStatus.set",
                json!({ "status": { "state": "attached", "owner": "session" } }),
            )
            .await
            .unwrap();
        assert_eq!(stale_status, None);
    }

    // Flush the link with a send fenced on the current `(worker, epoch)` to prove the stale sends were never enqueued.
    let active_reply = relay
        .send_presentation_fenced(&link, tab, local, attachment_epoch, current_worker, b_epoch, "pageStatus.set", json!({ "status": b_status }))
        .await
        .unwrap();
    assert_eq!(active_reply, Some(json!({})));

    assert_eq!(seen.commands("action.setBadge").len(), badges_before);
    let new_statuses: Vec<_> = seen.commands("pageStatus.set").into_iter().skip(statuses_before).collect();
    assert_eq!(new_statuses.len(), 1, "{new_statuses:?}");
    assert_eq!(new_statuses[0]["params"]["status"]["handoffId"], b.id);
    assert_eq!(new_statuses[0]["params"]["status"]["state"], "waiting");

    let st = relay.st();
    assert_eq!(st.tabs.handoff(tab).map(|h| h.id.as_str()), Some(b.id.as_str()));
    let presented = st.tabs.presented(tab).unwrap();
    assert_eq!(presented.status.as_ref(), Some(&b_status));
    assert_eq!(presented.badge.as_ref(), Some(&b_badge));
}

#[tokio::test]
async fn cancel_while_tab_is_closing_is_rejected() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = connected_with_urls("profile-handoff-cancel-closing", 790, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let started = relay.start_handoff(tab, "Closing soon", Duration::from_secs(30), None).await.unwrap();

    let release = Arc::new(Notify::new());
    urls.lock().unwrap().hold_command.insert(("tabs.remove".to_string(), tab), release.clone());
    let close_task = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "tabs", json!({ "action": "close", "tab": tab })).await })
    };
    eventually("tabs.remove in flight", || {
        relay.st().tabs.is_closing(tab) && seen.commands("tabs.remove").iter().any(|c| c["params"]["tabId"] == tab)
    })
    .await;

    let expected_msg = format!("Tab {tab} is closing.");
    for args in [
        json!({ "tab": tab, "action": "cancel", "handoffId": started.id }),
        json!({ "tab": tab, "action": "cancel" }),
    ] {
        let out = tool(&relay, "handoff", args).await;
        assert!(out.is_error, "{out:?}");
        assert!(tool_text(&out).contains(&expected_msg), "{}", tool_text(&out));
    }
    assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.as_str()), Some(started.id.as_str()));
    assert!(events_for(&relay, &started.id).is_empty());

    release.notify_one();
    let closed = tokio::time::timeout(Duration::from_secs(3), close_task).await.unwrap().unwrap();
    assert!(!closed.is_error, "{closed:?}");
    eventually("closed event recorded", || events_for(&relay, &started.id).iter().any(|e| e.outcome == "closed")).await;
    let recorded = events_for(&relay, &started.id);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].outcome, "closed");
}

#[tokio::test]
async fn cancel_on_away_chosen_id_inside_execute() {
    let (h, _seen, _events) = super::execute_tests::connected_with_execute("profile-handoff-cancel-away-exec", 800).await;
    let relay = h.handle.relay.clone();
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "away-login" })).await).unwrap())["tab"]
        .as_i64()
        .unwrap();
    let started = relay.start_handoff(tab, "Wait", Duration::from_secs(30), None).await.unwrap();

    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "worker stopped");
    eventually("tab moved to Away", || relay.st().tabs.is_away(tab)).await;
    assert!(relay.resolve_chosen_tab("away-login").is_err());
    assert_eq!(relay.resolve_chosen_tab_including_away("away-login").unwrap(), tab);

    // Explicit `handoffId: null` inside `execute` must still be rejected instead of cancelling unconditionally.
    let null_id = tokio::time::timeout(
        Duration::from_secs(3),
        tool(&relay, "execute", json!({ "code": "return await browse.handoff({ tab: 'away-login', action: 'cancel', handoffId: null })" })),
    )
    .await
    .expect("execute with handoffId: null must not stall");
    assert!(null_id.is_error, "{}", tool_text(&null_id));
    assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.as_str()), Some(started.id.as_str()));

    // Starting a handoff on an Away chosen id inside `execute` still rejects.
    let start_away = tokio::time::timeout(
        Duration::from_secs(3),
        tool(&relay, "execute", json!({ "code": "return await browse.handoff({ tab: 'away-login', message: 'Hi', wait: false })" })),
    )
    .await
    .expect("execute start on Away tab must not stall");
    assert!(start_away.is_error, "{}", tool_text(&start_away));
    assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.as_str()), Some(started.id.as_str()));

    let out = tokio::time::timeout(
        Duration::from_secs(3),
        tool(
            &relay,
            "execute",
            json!({ "code": "const r = await browse.handoff({ tab: 'away-login', action: 'cancel' }); return `${r.outcome}:${r.tab}:${r.handoffId}`" }),
        ),
    )
    .await
    .expect("execute cancel on Away chosen-id tab must not stall");
    assert!(!out.is_error, "{}", tool_text(&out));
    assert!(tool_text(&out).starts_with(&format!("cancelled:{tab}:{}", started.id)), "{}", tool_text(&out));
    assert!(!relay.st().tabs.has_handoff(tab));
    let recorded = events_for(&relay, &started.id);
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].outcome, "cancelled");
}
