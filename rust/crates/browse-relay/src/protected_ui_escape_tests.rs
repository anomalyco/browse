//! Issue #649: a lone `press Escape` is spent on another extension's popup only when the extension says its evicting
//! attach removed one; otherwise the page gets the Escape as usual.

use super::*;

/// Opens a tab and marks it blocked by another extension's popup, as Chrome's protected-UI detach does.
async fn blocked_tab(profile: &str, next_tab: i64, mock: SharedMock) -> (Harness, Arc<Seen>, i64) {
    let (h, seen, events) = connected_protected(profile, next_tab, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("tab blocked", || {
        relay.st().tabs.get(&tab).and_then(|entry| entry.extension()).is_some_and(|e| e.debugger_detached && e.protected_ui)
    })
    .await;
    (h, seen, tab)
}

#[tokio::test]
async fn escape_that_removes_nothing_still_reaches_the_page() {
    // Keep non-evicting background reattach probes refused so Escape drives the evicting attach and gets `evicted: 0`.
    let mock = SharedMock::default();
    let (h, seen, tab) = blocked_tab("profile-649-closed", 960, mock.clone()).await;
    mock.lock().unwrap().evict_reply = Some(json!({ "evicted": 0 }));
    let esc = call_page_tool(&h.handle.relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(!esc.is_error, "{}", output_text(&esc));
    assert_eq!(mock.lock().unwrap().evictions, 1, "the Escape went through an evicting attach");
    assert!(!seen.cdp("Input.dispatchKeyEvent").is_empty(), "Escape must reach the page");
    assert!(!output_text(&esc).contains("dismissed"), "{}", output_text(&esc));
}

#[tokio::test]
async fn escape_reaches_the_page_when_the_extension_does_not_say_what_it_removed() {
    // An older extension answers the evicting attach with `{}`: use `evict_reply` so a background probe can't race.
    let mock = SharedMock::default();
    let (h, seen, tab) = blocked_tab("profile-649-older", 970, mock.clone()).await;
    mock.lock().unwrap().evict_reply = Some(json!({}));
    let esc = call_page_tool(&h.handle.relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(!esc.is_error, "{}", output_text(&esc));
    assert_eq!(mock.lock().unwrap().evictions, 1, "the popup was evicted");
    assert!(!seen.cdp("Input.dispatchKeyEvent").is_empty(), "Escape must reach the page");
    assert!(!output_text(&esc).contains("dismissed"), "{}", output_text(&esc));
}
