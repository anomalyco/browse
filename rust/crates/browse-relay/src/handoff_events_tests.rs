//! Non-blocking handoff (`wait: false`) and `GET /events/handoff` event buffer, long-polling, replay and truncation;
//! a waiting handoff not holding up calls by its tab's chosen id.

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
    assert!(relay.st().handoffs.contains_key(&tab), "handoff stays active after tool returns");
    assert_eq!(relay.st().handoffs[&tab].pid, None, "non-blocking handoff is not tied to caller pid");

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
    assert!(!relay.st().handoffs.contains_key(&tab));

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
        let len = st.handoff_events.len();
        st.handoff_events[len - 2].recorded_at_ms = st.handoff_events[len - 2].recorded_at_ms.saturating_sub(60_000);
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
        eventually("handoff settles", || !relay.st().handoffs.contains_key(&tab)).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        let matching: Vec<_> = relay.st().handoff_events.iter().filter(|e| e.handoff_id == started.id).cloned().collect();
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
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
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
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached));
}

/// A waiting handoff, called by either id, doesn't make calls by the tab's chosen id busy (#836).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_handoff_does_not_make_a_chosen_tab_busy() {
    let (h, _seen, _events) = connected("profile-chosen-handoff", 411).await;
    let relay = h.handle.relay.clone();
    for numeric in [false, true] {
        let tab = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail" })).await).unwrap())["tab"].as_i64().unwrap();
        let by = if numeric { json!(tab) } else { json!("work-mail") };
        let waiting = {
            let relay = relay.clone();
            tokio::spawn(async move { tool(&relay, "handoff", json!({ "message": "wait", "tab": by, "timeoutSeconds": 30 })).await })
        };
        eventually("the handoff", || relay.st().handoffs.contains_key(&tab)).await;
        let close = tool(&relay, "tabs", json!({ "action": "close", "tab": "work-mail" })).await;
        assert!(!close.is_error, "numeric {numeric}: {}", tool_text(&close));
        let handoff = tokio::time::timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap();
        assert!(tool_text(&handoff).contains("closed"), "numeric {numeric}: {}", tool_text(&handoff));
    }
}
