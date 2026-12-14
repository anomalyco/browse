//! Preferred browser persistence, fallback on disconnect, automatic restoration on reconnect,
//! and direct-driver precedence tests.

use super::*;
use crate::browser::BrowserRef;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_browser_falls_back_on_disconnect_and_restores_on_reconnect() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // Connect browser A ("test-chrome") first, then browser B ("test-chrome-2").
    let sock_a = pair_with_token(port, &h.paths, "profile-pref-a").await;
    let (seen_a, events_a) = fake_extension(sock_a, 500);
    events_a.send(json!({ "method": "ready" })).unwrap();
    eventually("browser A ready", || relay.st().links.iter().any(|l| l.connected())).await;

    let sock_b = pair_with_token(port, &h.paths, "profile-pref-b").await;
    let (seen_b, events_b) = fake_extension(sock_b, 600);
    events_b.send(json!({ "method": "ready" })).unwrap();
    eventually("both browsers ready", || relay.st().links.iter().filter(|l| l.connected()).count() == 2).await;

    // Unauthenticated POST /config is rejected with 401; invalid payloads return 400.
    let (unauth_status, _) = http(port, "POST", "/config", None, Some(json!({ "preferredBrowser": "test-chrome" }))).await;
    assert_eq!(unauth_status, 401);
    let (bad_status, _) = http(port, "POST", "/config", Some(&token), Some(json!({ "preferredBrowser": 123 }))).await;
    assert_eq!(bad_status, 400);
    let (missing_status, _) = http(port, "POST", "/config", Some(&token), Some(json!({}))).await;
    assert_eq!(missing_status, 400);

    // Set A ("test-chrome") as preferred via POST /config.
    let (status_code, body) = http(port, "POST", "/config", Some(&token), Some(json!({ "preferredBrowser": "test-chrome" }))).await;
    assert_eq!(status_code, 200, "{body}");
    assert_eq!(body["preferredBrowser"], json!("test-chrome"));
    assert_eq!(crate::config::read_preferred_browser(&h.paths).as_deref(), Some("test-chrome"));

    // Unnamed tab opens on A.
    let tab_a1 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap();
    assert_eq!(tab_a1.options.browser.as_deref(), Some("test-chrome"));
    assert_eq!(seen_a.commands("tabs.create").len(), 1);
    assert_eq!(seen_b.commands("tabs.create").len(), 0);

    // Simulate A going to sleep / disconnecting while B stays connected.
    let link_a = relay.st().link_by_name("test-chrome").unwrap();
    link_a.close(1001, "sleep");
    eventually("A disconnected", || relay.st().links.len() == 1 && relay.st().links[0].id == "test-chrome-2").await;

    // Status reflects fallback to B while preserving the saved preferredBrowser.
    let st_offline = relay.extension_status();
    assert_eq!(st_offline["preferredBrowser"], json!("test-chrome"));
    let browsers_offline = st_offline["browsers"].as_array().unwrap();
    assert_eq!(browsers_offline.len(), 1);
    assert_eq!(browsers_offline[0]["id"], json!("test-chrome-2"));
    assert_eq!(browsers_offline[0]["default"], json!(true));

    // Unnamed tab while A is offline falls back cleanly to B.
    let tab_b = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap();
    assert_eq!(tab_b.options.browser.as_deref(), Some("test-chrome-2"));
    assert_eq!(seen_b.commands("tabs.create").len(), 1);

    // A wakes up and reconnects: it joins the END of `st.links`, after B.
    let sock_a2 = pair_with_token(port, &h.paths, "profile-pref-a").await;
    let (seen_a2, events_a2) = fake_extension(sock_a2, 700);
    events_a2.send(json!({ "method": "ready" })).unwrap();
    eventually("A reconnected", || relay.st().links.iter().filter(|l| l.connected()).count() == 2).await;
    {
        let ids: Vec<String> = relay.st().links.iter().map(|l| l.id.clone()).collect();
        assert_eq!(ids, vec!["test-chrome-2", "test-chrome"], "reconnected A is at the end of connection order");
    }

    // Status immediately marks A as default & preferred again, and B as non-default.
    let st_restored = relay.extension_status();
    assert_eq!(st_restored["preferredBrowser"], json!("test-chrome"));
    let browsers_restored = st_restored["browsers"].as_array().unwrap();
    let entry_a = browsers_restored.iter().find(|b| b["id"] == "test-chrome").unwrap();
    let entry_b = browsers_restored.iter().find(|b| b["id"] == "test-chrome-2").unwrap();
    assert_eq!(entry_a["default"], json!(true));
    assert_eq!(entry_a["preferred"], json!(true));
    assert_eq!(entry_b["default"], json!(false));
    assert!(entry_b.get("preferred").is_none());

    // Existing tab on fallback browser B stays open and usable on B.
    let tabs = browser.tabs().await.unwrap();
    let existing_b = tabs.iter().find(|t| t.tab == tab_b.tab).expect("fallback tab stays open");
    assert_eq!(existing_b.options.browser.as_deref(), Some("test-chrome-2"));
    browser.cdp(tab_b.tab).await.unwrap();

    // New unnamed tab routes back to A automatically.
    let tab_a2 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap();
    assert_eq!(tab_a2.options.browser.as_deref(), Some("test-chrome"));
    assert_eq!(seen_a2.commands("tabs.create").len(), 1);
    assert_eq!(seen_b.commands("tabs.create").len(), 1);

    // Explicit `browser` argument still wins over preferred browser.
    let tab_b_explicit = browser
        .open_tab(Some("about:blank"), &TabOptions { browser: Some("test-chrome-2".into()), ..TabOptions::default() })
        .await
        .unwrap();
    assert_eq!(tab_b_explicit.options.browser.as_deref(), Some("test-chrome-2"));
    assert_eq!(seen_b.commands("tabs.create").len(), 2);

    // Clearing the preference restores connection-order default (B is first in `st.links`).
    let (clear_code, clear_body) = http(port, "POST", "/config", Some(&token), Some(json!({ "preferredBrowser": null }))).await;
    assert_eq!(clear_code, 200, "{clear_body}");
    assert_eq!(clear_body["preferredBrowser"], Value::Null);
    assert_eq!(crate::config::read_preferred_browser(&h.paths), None);

    let st_cleared = relay.extension_status();
    assert!(st_cleared.get("preferredBrowser").is_none());
    let browsers_cleared = st_cleared["browsers"].as_array().unwrap();
    let entry_b_cleared = browsers_cleared.iter().find(|b| b["id"] == "test-chrome-2").unwrap();
    assert_eq!(entry_b_cleared["default"], json!(true));
    let tab_after_clear = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap();
    assert_eq!(tab_after_clear.options.browser.as_deref(), Some("test-chrome-2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_browser_persists_across_relay_restart_regardless_of_reconnect_order() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-pref-restart-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let port1 = first.handle.port();
    let relay1 = first.handle.relay.clone();

    let sock_a = pair_with_token(port1, &paths, "profile-restart-a").await;
    let (_seen_a, events_a) = fake_extension(sock_a, 500);
    events_a.send(json!({ "method": "ready" })).unwrap();
    eventually("A paired on relay 1", || relay1.st().links.iter().any(|l| l.connected())).await;

    let sock_b = pair_with_token(port1, &paths, "profile-restart-b").await;
    let (_seen_b, events_b) = fake_extension(sock_b, 600);
    events_b.send(json!({ "method": "ready" })).unwrap();
    eventually("B paired on relay 1", || relay1.st().links.iter().filter(|l| l.connected()).count() == 2).await;

    // Persist preference for A ("test-chrome") and restart the relay.
    relay1.set_preferred_browser(Some("test-chrome".into())).unwrap();
    first.handle.stop();
    eventually("relay 1 finished", || relay1.finished.load(std::sync::atomic::Ordering::SeqCst)).await;
    std::mem::forget(first);

    // Second relay loads preferredBrowser from config.json.
    let second = harness_at(paths.clone()).await;
    let port2 = second.handle.port();
    let relay2 = second.handle.relay.clone();
    assert_eq!(relay2.preferred_browser().as_deref(), Some("test-chrome"));

    // B reconnects FIRST, then A reconnects SECOND.
    let sock_b2 = pair_with_token(port2, &paths, "profile-restart-b").await;
    let (seen_b2, events_b2) = fake_extension(sock_b2, 700);
    events_b2.send(json!({ "method": "ready" })).unwrap();
    eventually("B reconnected first", || relay2.st().links.iter().any(|l| l.connected())).await;

    let sock_a2 = pair_with_token(port2, &paths, "profile-restart-a").await;
    let (seen_a2, events_a2) = fake_extension(sock_a2, 800);
    events_a2.send(json!({ "method": "ready" })).unwrap();
    eventually("A reconnected second", || relay2.st().links.iter().filter(|l| l.connected()).count() == 2).await;

    // Even though B connected first after restart, status and unnamed tabs pick preferred A.
    let status = relay2.extension_status();
    let browsers = status["browsers"].as_array().unwrap();
    let entry_a = browsers.iter().find(|b| b["id"] == "test-chrome").unwrap();
    let entry_b = browsers.iter().find(|b| b["id"] == "test-chrome-2").unwrap();
    assert_eq!(entry_a["default"], json!(true));
    assert_eq!(entry_a["preferred"], json!(true));
    assert_eq!(entry_b["default"], json!(false));

    let opened = second.handle.browser().open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap();
    assert_eq!(opened.options.browser.as_deref(), Some("test-chrome"));
    assert_eq!(seen_a2.commands("tabs.create").len(), 1);
    assert_eq!(seen_b2.commands("tabs.create").len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_direct_browser_takes_precedence_over_extension_and_restores_after_disconnect() {
    let h = harness().await;
    let port = h.handle.port();
    let relay = h.handle.relay.clone();

    // Connect an extension browser first.
    let sock = pair_with_token(port, &h.paths, "profile-pref-direct-ext").await;
    let (_seen, events) = fake_extension(sock, 500);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("extension connected", || relay.st().connected()).await;

    // Register a direct driver ("firefox") and set it as preferred.
    let driver1 = drivers_tests::FakeBrowser::new();
    let entry1 = relay.register_driver(driver1, "driver:pref-firefox".into(), "Firefox".into(), None, None, true).await.unwrap();
    relay.set_preferred_browser(Some("firefox".into())).unwrap();

    // Status and target_for(None) both prefer Firefox over the connected extension.
    let status = relay.extension_status();
    assert_eq!(status["preferredBrowser"], json!("firefox"));
    let browsers = status["browsers"].as_array().unwrap();
    let ff = browsers.iter().find(|b| b["id"] == "firefox").unwrap();
    let ext = browsers.iter().find(|b| b["id"] == "test-chrome").unwrap();
    assert_eq!(ff["default"], json!(true));
    assert_eq!(ff["preferred"], json!(true));
    assert_eq!(ext["default"], json!(false));
    assert!(matches!(relay.target_for(None).await.unwrap(), BrowserRef::Direct(ref d) if d.id == "firefox"));

    // Disconnect Firefox: falls back to the connected extension.
    relay.disconnect_driver(&entry1, false).await;
    let status_fb = relay.extension_status();
    let ext_fb = status_fb["browsers"].as_array().unwrap().iter().find(|b| b["id"] == "test-chrome").unwrap();
    assert_eq!(ext_fb["default"], json!(true));
    assert!(matches!(relay.target_for(None).await.unwrap(), BrowserRef::Extension(ref l) if l.id == "test-chrome"));

    // Reconnect Firefox: restores as default immediately.
    let driver2 = drivers_tests::FakeBrowser::new();
    let _entry2 = relay.register_driver(driver2, "driver:pref-firefox".into(), "Firefox".into(), None, None, true).await.unwrap();
    let status_restored = relay.extension_status();
    let ff_restored = status_restored["browsers"].as_array().unwrap().iter().find(|b| b["id"] == "firefox").unwrap();
    let ext_restored = status_restored["browsers"].as_array().unwrap().iter().find(|b| b["id"] == "test-chrome").unwrap();
    assert_eq!(ff_restored["default"], json!(true));
    assert_eq!(ff_restored["preferred"], json!(true));
    assert_eq!(ext_restored["default"], json!(false));
    assert!(matches!(relay.target_for(None).await.unwrap(), BrowserRef::Direct(ref d) if d.id == "firefox"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_exact_id_beats_display_name_and_marks_single_preferred_browser() {
    let h = harness().await;
    let port = h.handle.port();
    let relay = h.handle.relay.clone();

    // Extension link has id "test-chrome" and display name "Test Chrome".
    let sock = pair_with_token(port, &h.paths, "profile-pref-id-precedence").await;
    let (_seen, events) = fake_extension(sock, 500);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("extension ready", || relay.st().connected()).await;

    // Direct driver has id "firefox" and display name "Test Chrome" (colliding with extension display name).
    let driver = drivers_tests::FakeBrowser::new();
    let _entry = relay.register_driver(driver, "driver:pref-collision".into(), "Test Chrome".into(), None, None, true).await.unwrap();
    let driver_id = relay.st().drivers[0].id.clone();

    // Selecting by exact direct-driver id marks ONLY the direct driver as preferred and default.
    relay.set_preferred_browser(Some(driver_id.clone())).unwrap();
    let status = relay.extension_status();
    let browsers = status["browsers"].as_array().unwrap();
    let preferred_entries: Vec<&Value> = browsers.iter().filter(|b| b["preferred"] == true).collect();
    assert_eq!(preferred_entries.len(), 1, "at most one browser should be marked preferred: {browsers:?}");
    assert_eq!(preferred_entries[0]["id"], json!(driver_id));
    assert_eq!(preferred_entries[0]["default"], json!(true));
    assert!(matches!(relay.target_for(None).await.unwrap(), BrowserRef::Direct(ref d) if d.id == driver_id));

    // Selecting by shared display name "Test Chrome" also marks only a single preferred browser (extension first).
    relay.set_preferred_browser(Some("Test Chrome".into())).unwrap();
    let status_by_name = relay.extension_status();
    let browsers_by_name = status_by_name["browsers"].as_array().unwrap();
    let preferred_by_name: Vec<&Value> = browsers_by_name.iter().filter(|b| b["preferred"] == true).collect();
    assert_eq!(preferred_by_name.len(), 1, "display-name match must mark only one browser preferred: {browsers_by_name:?}");
    assert_eq!(preferred_by_name[0]["id"], json!("test-chrome"));
    assert_eq!(preferred_by_name[0]["default"], json!(true));
}
