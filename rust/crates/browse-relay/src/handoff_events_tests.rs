//! Non-blocking handoff (`wait: false`) and `GET /events/handoff` event buffer, long-polling, replay and truncation.

use super::*;

fn is_utc_iso(ts: &str) -> bool {
    // Strictly matches YYYY-MM-DDTHH:MM:SS(.sss)?Z
    let bytes = ts.as_bytes();
    bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes.ends_with(b"Z")
}

#[tokio::test]
async fn non_blocking_handoff_returns_waiting_and_emits_events_on_finish_close_and_timeout() {
    let (h, _seen, events) = connected("profile-handoff-events", 610).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let browser = h.handle.browser();

    // 1. Non-blocking handoff returns immediately with waiting, handoffId, tab, cursor.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let output = tool(
        &relay,
        "handoff",
        json!({ "message": "Sign in and click Continue", "tab": tab, "wait": false, "timeoutSeconds": 30 }),
    )
    .await;
    assert!(!output.is_error, "{output:?}");
    let body = text(&serde_json::to_value(&output).unwrap());
    assert_eq!(body["outcome"], "waiting", "{body}");
    assert_eq!(body["tab"], tab, "{body}");
    let handoff_id = body["handoffId"].as_str().expect("handoffId").to_string();
    let start_cursor = body["cursor"].as_str().expect("cursor").to_string();
    assert!(relay.st().tabs.has_handoff(tab), "handoff stays active after tool returns");
    assert_eq!(relay.st().tabs.handoff(tab).unwrap().pid, None, "non-blocking handoff is not tied to caller pid");

    // Long-poll GET /events/handoff wakes up immediately when handoff completes.
    let poll_token = token.clone();
    let poll_id = handoff_id.clone();
    let poll_cursor = start_cursor.clone();
    let waiter = tokio::spawn(async move {
        http(
            port,
            "GET",
            &format!("/events/handoff?cursor={poll_cursor}&handoffId={poll_id}&waitMs=5000"),
            Some(&poll_token),
            None,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    events
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } }))
        .unwrap();
    let (status, polled) = tokio::time::timeout(Duration::from_secs(3), waiter).await.unwrap().unwrap();
    assert_eq!(status, 200, "{polled}");
    assert_eq!(polled["truncated"], false, "{polled}");
    let list = polled["events"].as_array().expect("events array");
    assert_eq!(list.len(), 1, "{polled}");
    assert_eq!(list[0]["name"], "handoff.finished");
    assert_eq!(list[0]["data"]["handoffId"], handoff_id);
    assert_eq!(list[0]["data"]["tab"], tab);
    assert_eq!(list[0]["data"]["outcome"], "continued");
    assert!(is_utc_iso(list[0]["timestamp"].as_str().unwrap_or_default()), "{polled}");
    assert!(!relay.st().tabs.has_handoff(tab));

    // Replaying an already-completed handoffId with NO cursor still returns the event (0 ms race protection).
    let (status, replay) = http(port, "GET", &format!("/events/handoff?handoffId={handoff_id}&waitMs=0"), Some(&token), None).await;
    assert_eq!(status, 200, "{replay}");
    assert_eq!(replay["events"].as_array().unwrap().len(), 1, "{replay}");
    assert_eq!(replay["events"][0]["data"]["handoffId"], handoff_id);
    assert_eq!(replay["events"][0]["data"]["outcome"], "continued");

    // 2. Non-blocking handoff emits "closed" when its tab closes.
    let tab2 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let out2 = tool(&relay, "handoff", json!({ "message": "close me", "tab": tab2, "wait": false })).await;
    let body2 = text(&serde_json::to_value(&out2).unwrap());
    let id2 = body2["handoffId"].as_str().unwrap().to_string();
    let cursor2 = body2["cursor"].as_str().unwrap().to_string();
    let closed = tool(&relay, "tabs", json!({ "action": "close", "tab": tab2 })).await;
    assert!(!closed.is_error, "{closed:?}");
    let (status, closed_ev) = http(
        port,
        "GET",
        &format!("/events/handoff?cursor={cursor2}&handoffId={id2}&waitMs=3000"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{closed_ev}");
    assert_eq!(closed_ev["events"][0]["data"]["outcome"], "closed", "{closed_ev}");

    // 3. Non-blocking handoff emits "timeout" when its timeout expires.
    let tab3 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let started = relay.start_handoff(tab3, "short timeout", Duration::from_millis(80), None).await.unwrap();
    let (status, timed_out) = http(
        port,
        "GET",
        &format!("/events/handoff?cursor={}&handoffId={}&waitMs=3000", started.cursor, started.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{timed_out}");
    assert_eq!(timed_out["events"][0]["data"]["outcome"], "timeout", "{timed_out}");

    // 4. Starting a replacement handoff cancels the previous one and emits "cancelled".
    let first = relay.start_handoff(tab3, "first", Duration::from_secs(30), None).await.unwrap();
    let second = relay.start_handoff(tab3, "second", Duration::from_secs(30), None).await.unwrap();
    let (status, cancelled_ev) = http(
        port,
        "GET",
        &format!("/events/handoff?handoffId={}&waitMs=3000", first.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{cancelled_ev}");
    assert_eq!(cancelled_ev["events"][0]["data"]["outcome"], "cancelled", "{cancelled_ev}");
    relay.finish_handoff(tab3, "continued");
    let (status, second_ev) = http(
        port,
        "GET",
        &format!("/events/handoff?handoffId={}&waitMs=3000", second.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{second_ev}");
    assert_eq!(second_ev["events"][0]["data"]["outcome"], "continued", "{second_ev}");
}

#[tokio::test]
async fn handoff_events_endpoint_validates_auth_params_and_truncation() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let token = h.handle.token().to_string();

    // Unauthorized request is rejected.
    let (status, _) = http(port, "GET", "/events/handoff?waitMs=0", None, None).await;
    assert_eq!(status, 401);

    // Invalid query params return 400 (including unscoped numeric cursors and invalid maxAgeMs).
    for bad in ["cursor=nope", "cursor=1", "tab=abc", "waitMs=-1", "maxAgeMs=-1"] {
        let (status, body) = http(port, "GET", &format!("/events/handoff?{bad}"), Some(&token), None).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }

    let inst = relay.instance_id.clone();

    // Ring buffer retains at most HANDOFF_EVENT_CAP (256) events and marks older cursors as truncated.
    for i in 0..270 {
        relay.record_handoff_event(format!("h-{i}"), 42, "continued");
    }
    let (status, trunc) = http(port, "GET", &format!("/events/handoff?cursor={inst}:1&waitMs=0"), Some(&token), None).await;
    assert_eq!(status, 200, "{trunc}");
    assert_eq!(trunc["truncated"], true, "{trunc}");
    assert_eq!(trunc["cursor"], format!("{inst}:270"));
    assert_eq!(trunc["events"].as_array().unwrap().len(), 256);
    assert_eq!(trunc["events"][0]["eventId"], format!("handoff-{inst}-15"));

    // Cursor right before the oldest retained seq (270 - 256 = 14) is NOT truncated.
    let (status, exact) = http(port, "GET", &format!("/events/handoff?cursor={inst}:14&waitMs=0"), Some(&token), None).await;
    assert_eq!(status, 200, "{exact}");
    assert_eq!(exact["truncated"], false, "{exact}");
    assert_eq!(exact["events"].as_array().unwrap().len(), 256);
    assert_eq!(exact["events"][0]["cursor"], format!("{inst}:15"));

    // Cursor from a previous relay instance is detected as stale (truncated: true) and replays retained events.
    let (status, stale) = http(port, "GET", "/events/handoff?cursor=old-instance:5&waitMs=0", Some(&token), None).await;
    assert_eq!(status, 200, "{stale}");
    assert_eq!(stale["truncated"], true, "{stale}");
    assert_eq!(stale["cursor"], format!("{inst}:270"));
    assert_eq!(stale["events"].as_array().unwrap().len(), 256);

    // maxAgeMs bounds replay: backdate seq 269 beyond 10 s while keeping seq 270 fresh.
    {
        let mut st = relay.st();
        let len = st.handoffs.events.len();
        st.handoffs.events[len - 2].recorded_at_ms = st.handoffs.events[len - 2].recorded_at_ms.saturating_sub(60_000);
    }
    let (status, aged) = http(
        port,
        "GET",
        &format!("/events/handoff?cursor={inst}:268&maxAgeMs=10000&waitMs=0"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{aged}");
    assert_eq!(aged["truncated"], true, "{aged}");
    let aged_events = aged["events"].as_array().unwrap();
    assert_eq!(aged_events.len(), 1, "{aged}");
    assert_eq!(aged_events[0]["cursor"], format!("{inst}:270"));
}

#[tokio::test]
async fn handoff_emits_at_most_one_terminal_event_under_concurrent_finish_and_timeout() {
    let (h, _seen, _events) = connected("profile-handoff-race", 611).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    for _ in 0..20 {
        let started = relay.start_handoff(tab, "race", Duration::from_millis(2), None).await.unwrap();
        let r = relay.clone();
        let finisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2)).await;
            r.finish_handoff(tab, "continued");
        });
        let _ = finisher.await;
        eventually("handoff settles", || !relay.st().tabs.has_handoff(tab)).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        let matching: Vec<_> = relay.st().handoffs.events.iter().filter(|e| e.handoff_id == started.id).cloned().collect();
        assert_eq!(matching.len(), 1, "expected exactly 1 terminal event for {}, got {matching:?}", started.id);
    }
}

#[tokio::test]
async fn handoff_finished_event_waits_for_reattach_after_handoff() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-handoff-reattach-order", 612, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let browser = h.handle.browser();

    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let started = relay.start_handoff(tab, "Passkey sign-in", Duration::from_secs(30), None).await.unwrap();

    // Simulate Chrome detaching the debugger while a passkey prompt is open during the handoff.
    events
        .send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } }))
        .unwrap();
    eventually("tab records deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.is_detached())
    })
    .await;

    // Hold Target.getTargetInfo inside reattach_after_handoff's setup_tab so we can observe ordering deterministically.
    let release = Arc::new(Notify::new());
    {
        let mut answers = urls.lock().unwrap();
        answers.queued.insert(tab, VecDeque::from(["!hold:https://example.com/after-handoff".to_string()]));
        answers.held.insert(tab, release.clone());
    }
    let attaches_before = seen.commands("debugger.attach").len();
    let auto_attaches_before = seen.cdp("Target.setAutoAttach").len();

    events
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": started.id } }))
        .unwrap();

    // Wait until reattach_after_handoff has started attaching and is blocked inside setup_tab on Target.getTargetInfo.
    eventually("reattach starts", || seen.commands("debugger.attach").len() > attaches_before).await;

    // While reattach_after_handoff is still in flight, handoff.finished must NOT be published yet.
    let (status, early) = http(
        port,
        "GET",
        &format!("/events/handoff?cursor={}&handoffId={}&waitMs=150", started.cursor, started.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{early}");
    assert!(
        early["events"].as_array().is_some_and(Vec::is_empty),
        "handoff.finished must not fire before reattach_after_handoff completes: {early}"
    );
    assert_eq!(seen.cdp("Target.setAutoAttach").len(), auto_attaches_before, "reattach is still blocked before Target.setAutoAttach");

    // Unblock setup_tab: reattach finishes (including Target.setAutoAttach & tab URL update), then handoff.finished fires.
    release.notify_one();
    let (status, finished) = http(
        port,
        "GET",
        &format!("/events/handoff?cursor={}&handoffId={}&waitMs=3000", started.cursor, started.id),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, 200, "{finished}");
    let list = finished["events"].as_array().expect("events array");
    assert_eq!(list.len(), 1, "{finished}");
    assert_eq!(list[0]["data"]["handoffId"], started.id);
    assert_eq!(list[0]["data"]["outcome"], "continued");
    assert!(seen.cdp("Target.setAutoAttach").len() > auto_attaches_before, "reattach finished setup_tab before emitting handoff.finished");
    assert_eq!(relay.st().tabs.get(&tab).map(|t| t.url.as_str()), Some("https://example.com/after-handoff"));
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.attach.is_detached()));
}

#[tokio::test]
async fn handoff_survives_extension_reconnect_and_re_presents_card() {
    let profile = "profile-handoff-reconnect";
    let (h, _seen1, _events1) = connected(profile, 620).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let started = relay.start_handoff(tab, "Sign in, then click Continue", Duration::from_secs(30), None).await.unwrap();
    let handoff_id = started.id.clone();
    let waiter = tokio::spawn(started.wait());

    // Simulate WS drop / service worker stop / browser rename: tab moves to Away while the handoff keeps waiting.
    let link1 = relay.st().links[0].clone();
    relay.link_closed(&link1, "worker stopped");
    eventually("tab moved to Away", || relay.st().tabs.is_away(tab) && !relay.st().tabs.contains_key(&tab)).await;
    assert!(relay.st().tabs.has_handoff(tab), "handoff must stay registered while Away");
    assert!(!waiter.is_finished(), "handoff must not return closed on disconnect");

    // Reconnect the same profile and re-announce the attached tab.
    let socket2 = pair_with_token(port, &h.paths, profile).await;
    let (seen2, events2) = fake_extension(socket2, 625);
    events2.send(json!({ "method": "debugger.attached", "params": { "tabId": tab, "agent": true } })).unwrap();
    events2.send(json!({ "method": "ready" })).unwrap();
    eventually("tab active again", || relay.st().tabs.contains_key(&tab) && relay.st().connected()).await;

    // The Continue card and WAIT badge are re-presented on the new link with the same handoffId.
    eventually("waiting card re-presented", || {
        seen2.commands("pageStatus.set").iter().any(|c| {
            c["params"]["tabId"] == tab
                && c["params"]["status"]["state"] == "waiting"
                && c["params"]["status"]["handoffId"] == handoff_id
                && c["params"]["status"]["message"] == "Sign in, then click Continue"
        })
    })
    .await;
    eventually("WAIT badge re-presented", || {
        seen2.commands("action.setBadge").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["text"] == "WAIT")
    })
    .await;

    // A stale completion from the superseded link is ignored.
    crate::extension::handle(
        &relay,
        &link1,
        &json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } }).to_string(),
    );
    assert!(relay.st().tabs.has_handoff(tab), "stale link must not complete handoff");

    // Clicking Continue on the new link resolves the original waiting handoff.
    events2
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } }))
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");
    assert!(!relay.st().tabs.has_handoff(tab));
    assert!(relay.st().handoffs.events.iter().any(|e| e.handoff_id == handoff_id && e.outcome == "continued"));
}

#[tokio::test]
async fn handoff_survives_unannounced_reconnect_and_closes_when_tab_is_gone() {
    // 1. Extension reload where the debugger detached: tab is not in inventory, link_ready reattaches it.
    let profile = "profile-handoff-reload";
    let (h, _seen1, _events1) = connected(profile, 630).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let started = relay.start_handoff(tab, "Approve 2FA", Duration::from_secs(30), None).await.unwrap();
    let handoff_id = started.id.clone();
    let waiter = tokio::spawn(started.wait());

    let link1 = relay.st().links[0].clone();
    relay.link_closed(&link1, "extension reloading");
    let socket2 = pair_with_token(port, &h.paths, profile).await;
    let (seen2, events2) = fake_extension(socket2, 635);
    events2.send(json!({ "method": "ready" })).unwrap();

    eventually("reattached tab re-presents card", || {
        relay.st().tabs.contains_key(&tab)
            && seen2.commands("pageStatus.set").iter().any(|c| {
                c["params"]["tabId"] == tab
                    && c["params"]["status"]["state"] == "waiting"
                    && c["params"]["status"]["handoffId"] == handoff_id
            })
    })
    .await;
    events2
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } }))
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");

    // 2. Tab truly closed while disconnected: reconnect fails definitively and handoff returns "closed".
    let gone_started = relay.start_handoff(tab, "Finish login", Duration::from_secs(30), None).await.unwrap();
    let gone_waiter = tokio::spawn(gone_started.wait());
    let link2 = relay.st().links[0].clone();
    relay.link_closed(&link2, "disconnected");

    let urls3 = TargetUrls::default();
    urls3.lock().unwrap().refuse = Some(format!("No tab with given id {tab}."));
    let socket3 = pair_with_token(port, &h.paths, profile).await;
    let (_seen3, events3) = fake_extension_with_urls(socket3, 640, urls3);
    events3.send(json!({ "method": "ready" })).unwrap();

    let closed = tokio::time::timeout(Duration::from_secs(3), gone_waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(closed.outcome, "closed");
    assert!(!relay.st().tabs.has_handoff(tab));
}

#[tokio::test]
async fn handoff_cancelled_or_timed_out_while_away_does_not_re_present_card() {
    let profile = "profile-handoff-away-end";
    let (h, _seen1, _events1) = connected(profile, 650).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let browser = h.handle.browser();
    let tab_cancel = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let tab_timeout = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let cancel_started = relay.start_handoff(tab_cancel, "Cancel me", Duration::from_secs(30), None).await.unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let cancel_task = tokio::spawn(async move {
        let _ = entered_tx.send(());
        cancel_started.wait().await
    });
    entered_rx.await.unwrap();
    let timed = relay.start_handoff(tab_timeout, "Expire me", Duration::from_millis(120), None).await.unwrap();

    let link1 = relay.st().links[0].clone();
    relay.link_closed(&link1, "disconnected");
    eventually("both tabs Away", || relay.st().tabs.is_away(tab_cancel) && relay.st().tabs.is_away(tab_timeout)).await;

    cancel_task.abort();
    let _ = cancel_task.await;
    eventually("cancelled handoff cleared while Away", || !relay.st().tabs.has_handoff(tab_cancel)).await;
    eventually("timed-out handoff cleared while Away", || {
        !relay.st().tabs.has_handoff(tab_timeout)
            && relay.st().handoffs.events.iter().any(|e| e.handoff_id == timed.id && e.outcome == "timeout")
    })
    .await;

    let socket2 = pair_with_token(port, &h.paths, profile).await;
    let (seen2, events2) = fake_extension(socket2, 655);
    events2.send(json!({ "method": "debugger.attached", "params": { "tabId": tab_cancel, "agent": true } })).unwrap();
    events2.send(json!({ "method": "debugger.attached", "params": { "tabId": tab_timeout, "agent": true } })).unwrap();
    events2.send(json!({ "method": "ready" })).unwrap();
    eventually("both tabs get non-waiting status", || {
        let statuses = seen2.commands("pageStatus.set");
        [tab_cancel, tab_timeout]
            .into_iter()
            .all(|t| statuses.iter().any(|c| c["params"]["tabId"] == t && c["params"]["status"]["state"] == "attached"))
    })
    .await;
    assert!(
        !seen2.commands("pageStatus.set").iter().any(|c| c["params"]["status"]["state"] == "waiting"),
        "ended handoffs must not re-present a waiting card on reconnect: {:?}",
        seen2.commands("pageStatus.set")
    );
}

#[tokio::test]
async fn handoff_reports_relay_stop_instead_of_closed() {
    let (h, _seen, _events) = connected("profile-handoff-stop", 660).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let started = relay.start_handoff(tab, "Sign in", Duration::from_secs(30), None).await.unwrap();
    let handoff_id = started.id.clone();
    let waiter = tokio::spawn(started.wait());

    h.handle.stop();
    let err = tokio::time::timeout(Duration::from_secs(3), waiter)
        .await
        .unwrap()
        .unwrap()
        .expect_err("relay stop must return an error, not outcome closed");
    let msg = format!("{err:#}");
    assert!(msg.contains("relay stopped"), "expected relay-stopped error, got: {msg}");
    assert!(!msg.contains("closed"), "must not report tab as closed on relay stop: {msg}");
    let recorded: Vec<_> = relay.st().handoffs.events.iter().cloned().collect();
    assert!(
        recorded.iter().any(|e| e.handoff_id == handoff_id && e.outcome == "cancelled"),
        "expected cancelled event on relay stop, got: {recorded:?}"
    );
}

#[tokio::test]
async fn handoff_while_away_handles_toolbar_click_user_cancel_tab_remove_and_expiry() {
    let profile = "profile-handoff-away-events";
    let (h, _seen1, _events1) = connected(profile, 670).await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let browser = h.handle.browser();
    let tab_click = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let tab_cancel = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let tab_remove = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let tab_expire = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    let click_waiter = tokio::spawn(relay.start_handoff(tab_click, "Click toolbar", Duration::from_secs(30), None).await.unwrap().wait());
    let cancel_waiter = tokio::spawn(relay.start_handoff(tab_cancel, "Dismiss bar", Duration::from_secs(30), None).await.unwrap().wait());
    let remove_waiter = tokio::spawn(relay.start_handoff(tab_remove, "Close tab", Duration::from_secs(30), None).await.unwrap().wait());
    let expire_waiter = tokio::spawn(relay.start_handoff(tab_expire, "Expire away", Duration::from_secs(30), None).await.unwrap().wait());

    let link1 = relay.st().links[0].clone();
    relay.link_closed(&link1, "disconnected");
    eventually("all tabs Away", || {
        let st = relay.st();
        [tab_click, tab_cancel, tab_remove, tab_expire].into_iter().all(|t| st.tabs.is_away(t) && st.tabs.has_handoff(t))
    })
    .await;

    // Separate Away expiry closes the waiting handoff while keeping retained ownership.
    relay.schedule_away_handoff_expiry(&[tab_expire], Duration::from_millis(60));
    let expired = tokio::time::timeout(Duration::from_secs(3), expire_waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(expired.outcome, "closed");
    assert!(!relay.st().tabs.has_handoff(tab_expire));
    assert!(relay.st().tabs.has_reconnect_owner(tab_expire));

    let socket2 = pair_with_token(port, &h.paths, profile).await;
    let (seen2, events2) = fake_extension(socket2, 680);
    // Flush queued events while the tabs are still Away (before ready/publication).
    events2.send(json!({ "method": "toolbar.clicked", "params": { "tabId": tab_click } })).unwrap();
    events2.send(json!({ "method": "debugger.detached", "params": { "tabId": tab_cancel, "reason": "canceled_by_user" } })).unwrap();
    events2.send(json!({ "method": "tabs.removed", "params": { "tabId": tab_remove } })).unwrap();

    let clicked = tokio::time::timeout(Duration::from_secs(3), click_waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(clicked.outcome, "continued");
    let cancelled = tokio::time::timeout(Duration::from_secs(3), cancel_waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(cancelled.outcome, "closed");
    let removed = tokio::time::timeout(Duration::from_secs(3), remove_waiter).await.unwrap().unwrap().unwrap();
    assert_eq!(removed.outcome, "closed");
    assert!(!relay.st().tabs.has_reconnect_owner(tab_cancel));
    assert!(!relay.st().tabs.has_reconnect_owner(tab_remove));
    assert!(
        !seen2.commands("debugger.attach").iter().any(|c| c["params"]["tabId"] == tab_click),
        "toolbar click on an Away handoff must complete it rather than attempting UserLend"
    );

    // Ready still reattaches tab_click with its original relay owner and no waiting handoff.
    events2.send(json!({ "method": "ready" })).unwrap();
    eventually("tab_click reattached as relay-owned", || {
        relay.st().tabs.get(&tab_click).is_some_and(|t| t.owner == crate::relay::Owner::Relay)
    })
    .await;
    assert!(!relay.st().tabs.has_handoff(tab_click));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_handoff_and_demonstrate_do_not_block_chosen_id_calls() {
    let (h, seen, _events) = connected("profile-chosen-handoff-open", 620).await;
    let relay = h.handle.relay.clone();
    let release = Arc::new(Notify::new());
    relay.tools.write().unwrap().push(Arc::new(StubTool { name: "snapshot", reply: "snap", hold: None }));
    relay.tools.write().unwrap().push(Arc::new(StubTool { name: "eval", reply: "done", hold: Some(release.clone()) }));

    for waiting_tool in ["handoff", "demonstrate"] {
        let chosen = format!("login-{waiting_tool}");
        let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": chosen })).await).unwrap())["tab"].as_i64().unwrap();
        let waiting = {
            let relay = relay.clone();
            let chosen = chosen.clone();
            tokio::spawn(async move { tool(&relay, waiting_tool, json!({ "message": "Sign in", "tab": chosen, "timeoutSeconds": 30 })).await })
        };
        eventually("the waiting card to be shown", || {
            relay.st().tabs.has_handoff(tab)
                && seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
        })
        .await;
        assert!(relay.st().tab_busy(tab), "a waiting {waiting_tool} still counts as busy for tab status and idle checks");
        assert!(!relay.st().tab_chosen_busy(tab), "a waiting {waiting_tool} must not hold the chosen id");

        let snap = tool(&relay, "snapshot", json!({ "tab": chosen })).await;
        assert!(!snap.is_error && tool_text(&snap) == "snap", "{waiting_tool}: {}", tool_text(&snap));

        // Two ordinary calls on the chosen id still cannot interleave while the user wait is active.
        let held = {
            let relay = relay.clone();
            let chosen = chosen.clone();
            tokio::spawn(async move { tool(&relay, "eval", json!({ "tab": chosen })).await })
        };
        eventually("eval to hold the tab", || relay.st().tab_chosen_busy(tab)).await;
        let blocked = tool(&relay, "snapshot", json!({ "tab": chosen })).await;
        assert!(blocked.is_error && tool_text(&blocked).contains(&format!("{chosen} is busy")), "{}", tool_text(&blocked));
        release.notify_one();
        let held_out = tokio::time::timeout(Duration::from_secs(5), held).await.unwrap().unwrap();
        assert!(!held_out.is_error, "{}", tool_text(&held_out));
        assert!(relay.st().tab_busy(tab), "tab stays busy while {waiting_tool} keeps waiting");

        let closed = tool(&relay, "tabs", json!({ "action": "close", "tab": chosen })).await;
        assert!(!closed.is_error, "{waiting_tool}: {}", tool_text(&closed));
        assert_eq!(text(&serde_json::to_value(&closed).unwrap())["closed"], json!([tab]));
        let outcome = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
        assert_eq!(text(&serde_json::to_value(&outcome).unwrap())["outcome"], "closed", "{waiting_tool}: {}", tool_text(&outcome));
    }

    // A handoff started by numeric id also leaves the tab open to calls using its chosen id.
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "login-numeric" })).await).unwrap())["tab"].as_i64().unwrap();
    let waiting = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "Sign in", "tab": tab, "timeoutSeconds": 30 })).await })
    };
    eventually("the numeric-id handoff card", || {
        relay.st().tabs.has_handoff(tab)
            && seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
    })
    .await;
    let snap = tool(&relay, "snapshot", json!({ "tab": "login-numeric" })).await;
    assert!(!snap.is_error && tool_text(&snap) == "snap", "{}", tool_text(&snap));
    relay.finish_handoff(tab, "continued");
    let finished = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
    assert!(!finished.is_error, "{}", tool_text(&finished));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_and_demonstrate_still_refuse_a_busy_chosen_id_tab() {
    let (h, _seen, _events) = connected("profile-chosen-handoff-busy", 630).await;
    let relay = h.handle.relay.clone();
    let release = Arc::new(Notify::new());
    relay.tools.write().unwrap().push(Arc::new(StubTool { name: "eval", reply: "done", hold: Some(release.clone()) }));

    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail" })).await).unwrap())["tab"].as_i64().unwrap();
    let running = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "eval", json!({ "tab": "work-mail" })).await })
    };
    eventually("eval to hold the tab", || relay.st().tab_chosen_busy(tab)).await;

    for waiting_tool in ["handoff", "demonstrate"] {
        let refused = tool(&relay, waiting_tool, json!({ "message": "Sign in", "tab": "work-mail", "timeoutSeconds": 30 })).await;
        assert!(refused.is_error && tool_text(&refused).contains("work-mail is busy"), "{waiting_tool}: {}", tool_text(&refused));
        assert!(!relay.st().tabs.has_handoff(tab), "{waiting_tool} must not start while another call holds the tab");
    }

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap();
    eventually("the tab to go idle", || !relay.st().tab_busy(tab)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_user_waits_on_chosen_id_are_refused() {
    let (h, seen, _events) = connected("profile-chosen-user-wait-slot", 640).await;
    let relay = h.handle.relay.clone();

    for first in ["handoff", "demonstrate"] {
        for second in ["handoff", "demonstrate"] {
            let chosen = format!("wait-{first}-{second}");
            let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": chosen })).await).unwrap())["tab"].as_i64().unwrap();
            let waiting = {
                let relay = relay.clone();
                let chosen = chosen.clone();
                tokio::spawn(async move { tool(&relay, first, json!({ "message": "First", "tab": chosen, "timeoutSeconds": 30 })).await })
            };
            eventually("the first waiting card", || {
                relay.st().tabs.has_handoff(tab)
                    && seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
            })
            .await;
            assert!(relay.st().tab_user_wait_busy(tab), "{first} must hold the user-wait slot");
            let first_id = relay.st().tabs.handoff(tab).unwrap().id.clone();

            let refused = tool(&relay, second, json!({ "message": "Second", "tab": chosen, "timeoutSeconds": 30 })).await;
            assert!(refused.is_error && tool_text(&refused).contains(&format!("{chosen} is busy")), "{first}->{second}: {}", tool_text(&refused));
            assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.clone()).as_deref(), Some(first_id.as_str()), "{second} must not replace {first}");

            relay.finish_handoff(tab, "continued");
            let out = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
            assert!(!out.is_error, "{first}->{second}: {}", tool_text(&out));
            assert_eq!(text(&serde_json::to_value(&out).unwrap())["outcome"], "continued");
            eventually("the user-wait slot to release", || !relay.st().tab_user_wait_busy(tab)).await;
        }
    }

    // A numeric-id wait blocks a chosen-id wait on the same tab, while a second numeric-id wait still replaces it.
    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "wait-numeric" })).await).unwrap())["tab"].as_i64().unwrap();
    let first = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "First", "tab": tab, "timeoutSeconds": 30 })).await })
    };
    eventually("the numeric-id waiting card", || relay.st().tabs.has_handoff(tab)).await;
    let first_id = relay.st().tabs.handoff(tab).unwrap().id.clone();
    for second in ["handoff", "demonstrate"] {
        let refused = tool(&relay, second, json!({ "message": "Second", "tab": "wait-numeric", "timeoutSeconds": 30 })).await;
        assert!(refused.is_error && tool_text(&refused).contains("wait-numeric is busy"), "{second}: {}", tool_text(&refused));
    }
    assert_eq!(relay.st().tabs.handoff(tab).map(|h| h.id.clone()).as_deref(), Some(first_id.as_str()));
    let replacement = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "Replace", "tab": tab, "timeoutSeconds": 30 })).await })
    };
    let first_out = tokio::time::timeout(Duration::from_secs(5), first).await.unwrap().unwrap();
    assert_eq!(text(&serde_json::to_value(&first_out).unwrap())["outcome"], "cancelled");
    eventually("the replacement handoff", || relay.st().tabs.handoff(tab).is_some_and(|h| h.id != first_id)).await;
    assert!(relay.st().tab_user_wait_busy(tab), "replacement keeps the user-wait slot after the first exits");
    relay.finish_handoff(tab, "continued");
    let replacement_out = tokio::time::timeout(Duration::from_secs(5), replacement).await.unwrap().unwrap();
    assert!(!replacement_out.is_error, "{}", tool_text(&replacement_out));
    eventually("the replacement slot to release", || !relay.st().tab_user_wait_busy(tab)).await;

    // A non-blocking (`wait: false`) handoff keeps the user-wait slot after its call returns and cleans up.
    let async_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "wait-async" })).await).unwrap())["tab"].as_i64().unwrap();
    let started = tool(&relay, "handoff", json!({ "message": "Async", "tab": "wait-async", "wait": false, "timeoutSeconds": 30 })).await;
    assert!(!started.is_error, "{}", tool_text(&started));
    let started_body = text(&serde_json::to_value(&started).unwrap());
    assert_eq!(started_body["outcome"], "waiting");
    let async_id = started_body["handoffId"].as_str().unwrap().to_string();
    eventually("the non-blocking handoff call to clean up", || {
        let st = relay.st();
        st.calls.running.is_empty() && st.calls.user_waits.is_empty()
    })
    .await;
    assert!(relay.st().tabs.has_handoff(async_tab));
    assert!(relay.st().tab_user_wait_busy(async_tab), "active wait:false handoff must hold the user-wait slot");
    assert!(!relay.st().tab_chosen_busy(async_tab), "active wait:false handoff must not hold the chosen id");
    for second in ["handoff", "demonstrate"] {
        let refused = tool(&relay, second, json!({ "message": "Second", "tab": "wait-async", "timeoutSeconds": 30 })).await;
        assert!(refused.is_error && tool_text(&refused).contains("wait-async is busy"), "wait:false->{second}: {}", tool_text(&refused));
        assert_eq!(relay.st().tabs.handoff(async_tab).map(|h| h.id.clone()).as_deref(), Some(async_id.as_str()), "{second} must not cancel wait:false handoff");
    }
    relay.finish_handoff(async_tab, "continued");
    assert!(!relay.st().tab_user_wait_busy(async_tab), "finishing the wait:false handoff releases the user-wait slot");

    // The slot is reserved at admission, covering `demonstrate` setup before `start_handoff` runs.
    let release = Arc::new(Notify::new());
    {
        let mut tools = relay.tools.write().unwrap();
        tools.insert(0, Arc::new(StubTool { name: "demonstrate", reply: "done", hold: Some(release.clone()) }));
        tools.push(Arc::new(StubTool { name: "snapshot", reply: "snap", hold: None }));
    }
    let setup_tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "demo-setup" })).await).unwrap())["tab"].as_i64().unwrap();
    let setup = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "demonstrate", json!({ "message": "Show me", "tab": "demo-setup" })).await })
    };
    eventually("demonstrate to reserve its user-wait slot", || relay.st().tab_user_wait_busy(setup_tab)).await;
    assert!(!relay.st().tabs.has_handoff(setup_tab));
    assert!(!relay.st().tab_chosen_busy(setup_tab));
    for second in ["handoff", "demonstrate"] {
        let refused = tool(&relay, second, json!({ "message": "Overlap", "tab": "demo-setup", "timeoutSeconds": 30 })).await;
        assert!(refused.is_error && tool_text(&refused).contains("demo-setup is busy"), "{second}: {}", tool_text(&refused));
    }
    let snap = tool(&relay, "snapshot", json!({ "tab": "demo-setup" })).await;
    assert!(!snap.is_error && tool_text(&snap) == "snap", "{}", tool_text(&snap));
    release.notify_one();
    let setup_out = tokio::time::timeout(Duration::from_secs(5), setup).await.unwrap().unwrap();
    assert!(!setup_out.is_error, "{}", tool_text(&setup_out));
    eventually("setup slot to release", || !relay.st().tab_user_wait_busy(setup_tab)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dialog_answers_are_allowed_during_handoff() {
    let (h, seen, _events) = connected("profile-handoff-dialog", 650).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "dialog-tab" })).await).unwrap())["tab"].as_i64().unwrap();
    let waiting = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "Sign in", "tab": "dialog-tab", "timeoutSeconds": 30 })).await })
    };
    eventually("the waiting card", || {
        relay.st().tabs.has_handoff(tab)
            && seen.commands("pageStatus.set").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["status"]["state"] == "waiting")
    })
    .await;

    let driver = browser.tab_driver(tab).await.unwrap();
    browser.check_input(tab, "dialog").await.unwrap();
    driver.answer_dialog(true, Some("ok")).await.unwrap();
    driver.answer_dialog(false, None).await.unwrap();
    let sent = seen.cdp("Page.handleJavaScriptDialog");
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[0]["params"]["params"], json!({ "accept": true, "promptText": "ok" }));
    assert_eq!(sent[1]["params"]["params"], json!({ "accept": false }));

    let click_err = browser.check_input(tab, "click").await.unwrap_err();
    assert!(click_err.contains("handoff is waiting"), "{click_err}");

    // Read-only tabs still refuse answering dialogs even during a handoff.
    let ro_tab = browser.open_tab(Some("about:blank"), &TabOptions { read_only: true, ..Default::default() }).await.unwrap().tab;
    let ro_waiting = {
        let relay = relay.clone();
        tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "Look", "tab": ro_tab, "timeoutSeconds": 30 })).await })
    };
    eventually("the read-only waiting card", || relay.st().tabs.has_handoff(ro_tab)).await;
    let ro_driver = browser.tab_driver(ro_tab).await.unwrap();
    assert!(matches!(ro_driver.answer_dialog(true, None).await, Err(browse_core::DriverError::Refused(_))));
    assert_eq!(seen.cdp("Page.handleJavaScriptDialog").len(), 2);

    relay.finish_handoff(tab, "continued");
    relay.finish_handoff(ro_tab, "continued");
    assert!(!tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap().is_error);
    assert!(!tokio::time::timeout(Duration::from_secs(5), ro_waiting).await.unwrap().unwrap().is_error);
}
