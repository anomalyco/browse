//! Issue #651: an autofill menu that reopens every time the page regains focus is evicted a bounded number of
//! times, then reported as another extension's popup instead of looping until the caller's selector wait expires.

use super::*;

#[tokio::test]
async fn reopening_autofill_menu_stops_after_bounded_evictions_and_input_resets_the_budget() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-651-reopen", 960, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();

    browse_core::with_protected_ui_eviction(tab, async {
        // A menu that opens once per input is evicted each time: input reaching the page restarts the count.
        mock.lock().unwrap().detach_on_next_call = 2;
        for _ in 0..2 {
            let err = cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
            assert!(err.to_string().contains("was cut off when another extension's UI took the debugger"), "{err}");
        }
        cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
        assert_eq!(mock.lock().unwrap().evictions, 2);

        // A menu that reopens whenever browse reattaches: evicted up to the limit, then reported.
        mock.lock().unwrap().detach_on_next_call = usize::MAX;
        let limit = browse_core::PROTECTED_UI_EVICTION_LIMIT as usize;
        for _ in 0..limit {
            let err = cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
            assert!(err.to_string().contains("was cut off"), "{err}");
        }
        let err = cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
        assert!(err.to_string().contains("Another extension's popup") && err.to_string().contains("reopened"), "{err}");
        assert_eq!(mock.lock().unwrap().evictions, 2 + limit, "no eviction past the limit");

        // Nested scopes for the same tab share the spent budget.
        let nested = browse_core::with_protected_ui_eviction(tab, cdp.send("Runtime.callFunctionOn", json!({}), None)).await;
        assert!(nested.unwrap_err().to_string().contains("reopened"));
        assert_eq!(mock.lock().unwrap().evictions, 2 + limit);
    })
    .await;

    assert!(!browse_core::protected_ui_eviction_allowed(tab));
    assert!(!browse_core::take_protected_ui_eviction(tab), "no budget outside a scope");
    assert!(relay.st().tabs.contains_key(&tab), "the tab stays the agent's");
}
