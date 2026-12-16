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

    // Invalid query params return 400.
    for bad in ["cursor=nope", "tab=abc", "waitMs=-1"] {
        let (status, body) = http(port, "GET", &format!("/events/handoff?{bad}"), Some(&token), None).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }

    // Ring buffer retains at most HANDOFF_EVENT_CAP (256) events and marks older cursors as truncated.
    for i in 0..270 {
        relay.record_handoff_event(format!("h-{i}"), 42, "continued");
    }
    let (status, trunc) = http(port, "GET", "/events/handoff?cursor=1&waitMs=0", Some(&token), None).await;
    assert_eq!(status, 200, "{trunc}");
    assert_eq!(trunc["truncated"], true, "{trunc}");
    assert_eq!(trunc["cursor"], "270");
    assert_eq!(trunc["events"].as_array().unwrap().len(), 256);

    // Cursor right before the oldest retained seq (270 - 256 = 14) is NOT truncated.
    let (status, exact) = http(port, "GET", "/events/handoff?cursor=14&waitMs=0", Some(&token), None).await;
    assert_eq!(status, 200, "{exact}");
    assert_eq!(exact["truncated"], false, "{exact}");
    assert_eq!(exact["events"].as_array().unwrap().len(), 256);
    assert_eq!(exact["events"][0]["cursor"], "15");
}