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
        relay.st().tabs.get(&tab).and_then(|entry| entry.extension()).is_some_and(|e| e.attach.is_detached() && e.attach.is_protected_ui())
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

#[tokio::test]
async fn press_interrupted_by_protected_ui_without_eviction_does_not_advise_retry() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-671-press-int", 980, mock.clone()).await;
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    mock.lock().unwrap().detach_on_next_key =
        Some("Detached while handling command. (Cannot access a chrome-extension:// URL of different extension)".into());
    let enter = call_page_tool(&h.handle.relay, "press", json!({ "tab": tab, "key": "Enter" })).await;
    let text = output_text(&enter);
    assert!(enter.is_error, "{text}");
    assert!(text.contains("may already have handled it"), "{text}");
    assert!(!text.to_ascii_lowercase().contains("retry"), "{text}");
    assert_eq!(mock.lock().unwrap().evictions, 0, "non-Escape press must not evict popup");
    assert_eq!(mock.lock().unwrap().key_dispatches, 1, "interrupted keystroke must not be replayed");
}

#[tokio::test]
async fn press_interrupted_by_bare_detach_does_not_advise_retry() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-671-bare-detach", 982, mock.clone()).await;
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    mock.lock().unwrap().detach_on_next_key = Some("Detached while handling command.".into());
    let enter = call_page_tool(&h.handle.relay, "press", json!({ "tab": tab, "key": "Enter" })).await;
    let text = output_text(&enter);
    assert!(enter.is_error, "{text}");
    assert!(text.contains("may already have handled it"), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(!lower.contains("retry") && !lower.contains("try again"), "{text}");
    assert_eq!(mock.lock().unwrap().key_dispatches, 1, "interrupted keystroke must not be replayed");
}

#[tokio::test]
async fn nav_detached_ignored_outside_top_level_page_navigate() {
    let mock = SharedMock::default();
    mock.lock().unwrap().target_url = Some("https://safe.example/home".into());
    let (h, _seen, _events) = connected_protected("profile-671-nav-scope", 984, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let initial_url = relay.st().tabs.get(&tab).unwrap().url.clone();
    let cdp = h.handle.browser().cdp(tab).await.unwrap();
    let spoof = format!(
        "{}https://evil.example/spoof\nCannot access a chrome-extension:// URL of different extension",
        crate::relay::NAVIGATE_DETACHED
    );
    mock.lock().unwrap().command_refuse = Some(spoof.clone());
    assert!(cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.is_err());
    mock.lock().unwrap().command_refuse = None;
    mock.lock().unwrap().navigate_error = Some(spoof.clone());
    assert!(cdp.send("Page.navigate", json!({ "url": "https://safe.example/frame" }), Some("child-1")).await.is_err());
    mock.lock().unwrap().navigate_error = Some(spoof);
    assert!(cdp.send("Page.navigate", json!({ "url": "https://safe.example/frame", "frameId": "child-frame" }), None).await.is_err());
    let st = relay.st();
    let entry = st.tabs.get(&tab).unwrap();
    assert_eq!(entry.url, initial_url);
    assert!(!entry.extension().unwrap().attach.is_protected_ui());
}

#[tokio::test]
async fn failed_eviction_after_interrupted_command_stays_interrupted() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-671-evict-fail", 986, mock.clone()).await;
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = h.handle.browser().cdp(tab).await.unwrap();
    mock.lock().unwrap().detach_on_next_key = Some("Detached while handling command.".into());
    let budget = browse_core::EvictionBudget::new(tab);
    for _ in 0..browse_core::PROTECTED_UI_EVICTION_LIMIT {
        assert!(budget.take(tab));
    }
    let scoped = cdp.with_eviction(budget).unwrap();
    let err = scoped
        .send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Enter" }), None)
        .await
        .unwrap_err();
    assert!(matches!(err, browse_cdp::CdpError::ProtectedUi { interrupted: true, .. }), "{err:?}");
    let text = err.to_string().to_ascii_lowercase();
    assert!(text.contains("may already have run"), "{text}");
    assert!(!text.contains("retry") && !text.contains("try again"), "{text}");
}

#[tokio::test]
async fn cached_tab_page_after_press_escape_does_not_retain_eviction() {
    let mock = SharedMock::default();
    let (h, _seen, tab) = blocked_tab("profile-649-cache", 987, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let esc = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(!esc.is_error, "{}", output_text(&esc));
    assert_eq!(mock.lock().unwrap().evictions, 1);

    // A later popup during a non-Escape press on the same cached TabPage must NOT be evicted.
    mock.lock().unwrap().command_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    let enter = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Enter" })).await;
    assert!(enter.is_error, "{}", output_text(&enter));
    assert_eq!(mock.lock().unwrap().evictions, 1, "cached TabPage must not retain eviction");
}

#[tokio::test]
async fn navigate_rescues_detached_protected_ui_tab_with_uninitialized_page() {
    let mock = SharedMock::default();
    let (h, seen, tab) = blocked_tab("profile-670-nav", 988, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let focus_before = seen.cdp("Emulation.setFocusEmulationEnabled").len();

    let out = call_page_tool(&relay, "navigate", json!({ "tab": tab, "url": "https://safe.example/escape" })).await;
    assert!(!out.is_error, "{}", output_text(&out));
    let navs = seen.cdp("Page.navigate");
    assert!(
        navs.iter().any(|v| v["params"]["params"]["url"] == "https://safe.example/escape"),
        "expected Page.navigate to reach extension fallback, got {navs:?}"
    );
    assert_eq!(seen.cdp("Emulation.setFocusEmulationEnabled").len(), focus_before, "no focus emulation while detached");
    assert_eq!(mock.lock().unwrap().evictions, 0, "navigate rescue must not evict");
    assert!(
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.is_detached()),
        "fallback Page.navigate must keep AttachState::Detached until setup_tab runs"
    );

    // Child-frame Page.navigate must NOT bypass try_reattach_now while detached.
    let cdp = h.handle.browser().cdp(tab).await.unwrap();
    let child_err = cdp
        .send("Page.navigate", json!({ "url": "https://safe.example/child", "frameId": "f1" }), None)
        .await
        .unwrap_err();
    assert!(matches!(child_err, browse_cdp::CdpError::ProtectedUi { .. }), "{child_err:?}");
    assert_eq!(seen.cdp("Page.navigate").len(), navs.len());
}
