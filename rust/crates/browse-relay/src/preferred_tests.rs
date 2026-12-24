//! Strict browser preferences across disconnects, restarts and direct drivers.

use super::*;
use crate::browser::BrowserRef;
use futures_util::FutureExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preferred_browser_waits_for_reconnect_and_allows_an_explicit_override() {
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
    eventually("A disconnected", || {
        let st = relay.st();
        st.links.len() == 1 && st.links[0].id == "test-chrome-2"
    }).await;

    // B stays connected without becoming the default.
    let st_offline = relay.extension_status();
    assert_eq!(st_offline["preferredBrowser"], json!("test-chrome"));
    let browsers_offline = st_offline["browsers"].as_array().unwrap();
    assert_eq!(browsers_offline.len(), 1);
    assert_eq!(browsers_offline[0]["id"], json!("test-chrome-2"));
    assert_eq!(browsers_offline[0]["default"], false);

    // A recent disconnect gets a chance to recover even on a long-running relay.
    relay.set_age_for_test(Duration::from_secs(180));
    let waiting = relay.target_for(None);
    tokio::pin!(waiting);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
    assert!(seen_b.commands("tabs.create").is_empty());

    // B is still available by explicit request.
    let tab_b = browser.open_tab(None, &TabOptions { browser: Some("test-chrome-2".into()), ..TabOptions::default() }).await.unwrap();
    assert_eq!(tab_b.options.browser.as_deref(), Some("test-chrome-2"));
    assert_eq!(seen_b.commands("tabs.create").len(), 1);

    // A wakes up and reconnects: it joins the END of `st.links`, after B.
    let sock_a2 = pair_with_token(port, &h.paths, "profile-pref-a").await;
    let (seen_a2, events_a2) = fake_extension(sock_a2, 700);
    eventually("A handshaking", || relay.st().links.len() == 2).await;
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
    events_a2.send(json!({ "method": "ready" })).unwrap();
    let target = tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap();
    assert!(matches!(target, BrowserRef::Extension(link) if link.id == "test-chrome"));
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

    // Existing tab on browser B stays open and usable on B.
    let tabs = browser.tabs().await.unwrap();
    let existing_b = tabs.iter().find(|t| t.tab == tab_b.tab).expect("explicit tab stays open");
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

    let waiting = relay2.target_for(None);
    tokio::pin!(waiting);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
    let sock_a2 = pair_with_token(port2, &paths, "profile-restart-a").await;
    let (seen_a2, events_a2) = fake_extension(sock_a2, 800);
    events_a2.send(json!({ "method": "ready" })).unwrap();
    let target = tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap();
    assert!(matches!(target, BrowserRef::Extension(link) if link.id == "test-chrome"));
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

    // Disconnect Firefox: Chrome is still connected, but it must not become the default.
    relay.set_age_for_test(Duration::from_secs(180));
    relay.disconnect_driver(&entry1, false).await;
    assert_eq!(relay.extension_status()["browsers"][0]["default"], false);
    let waiting = relay.target_for(Some("driver:pref-firefox"));
    tokio::pin!(waiting);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());

    // Reconnect Firefox: restores as default immediately.
    let driver2 = drivers_tests::FakeBrowser::new();
    let _entry2 = relay.register_driver(driver2, "driver:pref-firefox".into(), "Firefox".into(), None, None, true).await.unwrap();
    let target = tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap();
    assert!(matches!(target, BrowserRef::Direct(driver) if driver.id == "firefox"));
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

#[tokio::test]
async fn an_old_disconnect_fails_fast_and_lists_connected_extensions_and_drivers() {
    let (h, _, _events) = connected("old", 710).await;
    let relay = h.handle.relay.clone();
    let old = relay.st().link_by_name("test-chrome").unwrap();
    old.close(1001, "closed");
    eventually("old browser gone", || relay.st().links.is_empty()).await;
    relay.set_age_for_test(Duration::from_secs(600));
    *relay.st().last_disconnected.get_mut(&old.key).unwrap() -= Duration::from_secs(300);

    let socket = pair_with_token(h.handle.port(), &h.paths, "other").await;
    let (seen, events) = fake_extension(socket, 720);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("other browser ready", || relay.st().connected()).await;
    drivers_tests::register(&relay, &drivers_tests::FakeBrowser::new()).await;
    relay.set_preferred_browser(Some(old.id.clone())).unwrap();

    for browser in [None, Some("test-chrome")] {
        let options = TabOptions { browser: browser.map(str::to_owned), ..TabOptions::default() };
        let error = tokio::time::timeout(Duration::from_secs(1), relay.create_tab(None, &options, None, None))
            .await.expect("long-closed browsers fail immediately").unwrap_err().to_string();
        assert!(error.contains("test-chrome-2 (Test Chrome)") && error.contains("firefox (Firefox)"), "{error}");
        if browser.is_none() {
            assert!(error.contains("Preferred browser \"test-chrome\"") && error.contains("browser: \"<id>\"") && error.contains("reconnect"), "{error}");
        }
    }
    assert!(seen.commands("tabs.create").is_empty());
}

#[tokio::test]
async fn settings_never_touch_another_extension_when_the_preference_is_offline_or_direct() {
    let (h, seen, _events) = connected("settings", 730).await;
    let relay = h.handle.relay.clone();
    drivers_tests::register(&relay, &drivers_tests::FakeBrowser::new()).await;
    for name in ["offline", "firefox"] {
        relay.set_preferred_browser(Some(name.into())).unwrap();
        for args in [json!({}), json!({ "set": { "idleMinutes": 30 } })] {
            let result = tool(&relay, "settings", args).await;
            let error = tool_text(&result);
            assert!(result.is_error && error.contains(name) && error.contains("test-chrome") && error.contains("firefox"), "{error}");
        }
    }
    assert!(seen.commands("settings.get").is_empty());
    assert!(seen.commands("settings.set").is_empty());
}

#[tokio::test]
async fn config_none_clears_the_preference_live_and_on_disk() {
    let h = harness().await;
    h.handle.relay.set_preferred_browser(Some("work".into())).unwrap();
    let (code, body) = http(h.handle.port(), "POST", "/config", Some(h.handle.token()), Some(json!({ "preferredBrowser": "none" }))).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body, json!({ "preferredBrowser": null }));
    assert_eq!(h.handle.relay.preferred_browser(), None);
    assert_eq!(crate::config::read_preferred_browser(&h.paths), None);
}

#[tokio::test]
async fn setting_a_preference_during_an_unpinned_wait_reports_the_new_target() {
    let h = harness().await;
    let relay = &h.handle.relay;
    let waiting = relay.target_for(None);
    tokio::pin!(waiting);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
    relay.set_preferred_browser(Some("work".into())).unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().err().unwrap();
    assert!(error.to_string().contains("Preferred browser \"work\" is offline"), "{error}");
}

#[tokio::test]
async fn clearing_or_changing_a_preference_reroutes_only_unnamed_waiters() {
    let (h, _, _events) = connected("available", 750).await;
    let relay = &h.handle.relay;
    pairing::issue_browser_token(&h.paths, "sleeping", None, None).unwrap();
    pairing::touch_browser_pairing(&h.paths, "sleeping", "work", "Work");
    for next in [None, Some("test-chrome".to_owned())] {
        relay.set_preferred_browser(Some("work".into())).unwrap();
        let waiting = relay.target_for(None);
        let explicit = relay.target_for(Some("work"));
        tokio::pin!(waiting, explicit);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut explicit).await.is_err());
        relay.set_preferred_browser(next).unwrap();
        let target = tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
        assert!(matches!(target, BrowserRef::Extension(link) if link.id == "test-chrome"));
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut explicit).await.is_err());
    }
}

#[tokio::test]
async fn revoked_extensions_do_not_get_a_reconnect_window() {
    let (h, _, _events) = connected("revoked", 760).await;
    let relay = &h.handle.relay;
    relay.set_preferred_browser(Some("test-chrome".into())).unwrap();
    assert!(pairing::revoke_browser_token(&h.paths, "revoked").unwrap());
    let (code, body) = http(h.handle.port(), "POST", "/extension/revoke", Some(h.handle.token()), Some(json!({ "key": "revoked" }))).await;
    assert_eq!(code, 200);
    assert_eq!(body["dropped"], true);
    eventually("revoked browser dropped", || relay.st().links.is_empty()).await;
    for age in [0, 180] {
        relay.set_age_for_test(Duration::from_secs(age));
        let error = tokio::time::timeout(Duration::from_secs(1), relay.target_for(None)).await.unwrap().err().unwrap();
        assert!(error.to_string().contains("Preferred browser \"test-chrome\" is offline"), "{error}");
    }
}

#[tokio::test]
async fn a_remembered_bidi_browser_does_not_dial_in_after_restart() {
    let h = harness().await;
    let relay = &h.handle.relay;
    relay.st().identify(&h.paths, "driver:bidi:app:firefox", "Firefox", false);
    relay.set_preferred_browser(Some("firefox".into())).unwrap();
    for browser in [None, Some("firefox")] {
        let error = tokio::time::timeout(Duration::from_secs(1), relay.target_for(browser)).await.unwrap().err().unwrap();
        assert!(error.to_string().contains("browse firefox"), "{error}");
    }
}

#[tokio::test]
async fn a_revoked_profile_cannot_hide_a_handshaking_browser_with_the_same_display_name() {
    let h = harness().await;
    let relay = &h.handle.relay;
    relay.set_age_for_test(Duration::from_secs(180));
    relay.st().identify(&h.paths, "a-revoked", "Test Chrome", false);
    let socket = pair_with_token(h.handle.port(), &h.paths, "z-active").await;
    let (_, events) = fake_extension(socket, 770);
    eventually("replacement handshaking", || relay.st().link("z-active").is_some()).await;

    relay.set_preferred_browser(Some("Test Chrome".into())).unwrap();
    let waiting = relay.target_for(None);
    tokio::pin!(waiting);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut waiting).await.is_err());
    events.send(json!({ "method": "ready" })).unwrap();
    let target = tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
    assert!(matches!(target, BrowserRef::Extension(link) if link.key == "z-active"));
    assert!(relay.target_for(Some("test-chrome")).await.is_err(), "the revoked id stays offline");
}

#[tokio::test]
async fn a_bidi_disconnect_during_cold_start_waits_by_id_key_and_endpoint() {
    let h = harness().await;
    let relay = &h.handle.relay;
    relay.st().identify(&h.paths, "a-stale", "driver:fake:1", false);
    let entry = drivers_tests::register(relay, &drivers_tests::FakeBrowser::new()).await;
    relay.driver_gone(&entry, "connection lost");
    assert!(relay.started.elapsed() < Duration::from_secs(35));
    let id = relay.target_for(Some(&entry.id));
    let key = relay.target_for(Some(&entry.key));
    let url = relay.target_for(entry.endpoint.as_deref());
    tokio::pin!(id, key, url);
    for waiting in [&mut id, &mut key, &mut url] {
        assert!(tokio::time::timeout(Duration::from_millis(50), waiting).await.is_err());
    }
    let replacement = drivers_tests::register(relay, &drivers_tests::FakeBrowser::new()).await;
    for waiting in [id, key, url] {
        let target = tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap().unwrap();
        assert!(matches!(target, BrowserRef::Direct(d) if Arc::ptr_eq(&d, &replacement)));
    }
}

fn recorded_firefox(app: &str, port: u16) -> crate::firefox::RecordedFirefox {
    crate::firefox::RecordedFirefox {
        app: app.into(),
        exe: format!("/x/{app}").into(),
        profile: Default::default(),
        endpoint: Some(format!("ws://127.0.0.1:{port}")),
        dedicated: false,
        headless: false,
        name: None,
        prefs_added: false,
    }
}

#[tokio::test]
async fn a_named_call_joins_an_auto_attach_queued_behind_another_profile() {
    let (h, _, _events) = connected("chrome", 780).await;
    let relay = &h.handle.relay;
    let hold = Arc::new(Notify::new());
    let (first, seen) = drivers_tests::fake_bidi(Some(hold.clone())).await;
    let (second, attached) = drivers_tests::fake_bidi(None).await;
    crate::firefox::record(&h.paths, recorded_firefox("zen", first)).unwrap();
    crate::firefox::record(&h.paths, recorded_firefox("firefox", second)).unwrap();
    let background = relay.clone();
    let attaching = tokio::spawn(async move { background.auto_attach_firefox().await });
    eventually("first session held", || seen.lock().unwrap().iter().any(|m| m == "session.new")).await;

    let url = format!("ws://127.0.0.1:{second}/session");
    let by_name = relay.target_for(Some("firefox"));
    let by_url = relay.target_for(Some(&url));
    tokio::pin!(by_name, by_url);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut by_name).await.is_err());
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut by_url).await.is_err());
    assert!(attached.lock().unwrap().is_empty(), "the second session is still queued");
    hold.notify_one();
    let (a, b) = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(by_name, by_url) }).await.unwrap();
    assert!(matches!((a, b), (Ok(BrowserRef::Direct(a)), Ok(BrowserRef::Direct(b))) if Arc::ptr_eq(&a, &b)));
    attaching.await.unwrap();
    assert_eq!(attached.lock().unwrap().iter().filter(|m| *m == "session.new").count(), 1);
}

#[tokio::test]
async fn cancelling_auto_attach_only_throttles_the_profile_that_started_connecting() {
    let h = harness().await;
    let relay = &h.handle.relay;
    let (first, _) = drivers_tests::fake_bidi(None).await;
    let (second, _) = drivers_tests::fake_bidi(None).await;
    let active = recorded_firefox("zen", first);
    let queued = recorded_firefox("firefox", second);
    crate::firefox::record(&h.paths, active.clone()).unwrap();
    crate::firefox::record(&h.paths, queued.clone()).unwrap();

    // The first poll queues both profiles and starts only the first connection.
    let mut attaching = Box::pin(relay.auto_attach_firefox_for(None));
    assert!(attaching.as_mut().now_or_never().is_none());
    assert!(relay.st().connecting.contains_key(&active.driver_key()));
    assert!(relay.st().probing.contains_key(&queued.driver_key()));
    drop(attaching);
    assert!(!relay.st().probing.contains_key(&queued.driver_key()));
    let last = relay.auto_attached.lock().unwrap();
    assert!(last.contains_key(&active.driver_key()));
    assert!(!last.contains_key(&queued.driver_key()));
}

#[tokio::test]
async fn a_failed_driver_probe_preserves_paired_startup_and_recent_disconnect_waits() {
    let h = harness().await;
    let relay = &h.handle.relay;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/session", listener.local_addr().unwrap());
    pairing::issue_browser_token(&h.paths, "sleeping", None, None).unwrap();
    pairing::touch_browser_pairing(&h.paths, "sleeping", "work", "Work Firefox");
    relay.st().last_disconnected.insert(url.clone(), std::time::Instant::now());

    let body = json!({ "protocol": "webdriver-bidi", "url": url, "name": "Work Firefox" });
    let connecting = crate::drivers::connect(relay, &body);
    let paired = relay.target_for(Some("Work Firefox"));
    let recent = relay.target_for(Some(&url));
    tokio::pin!(connecting, paired, recent);
    assert!(connecting.as_mut().now_or_never().is_none());
    assert!(paired.as_mut().now_or_never().is_none());
    assert!(recent.as_mut().now_or_never().is_none());
    drop(listener);
    assert_eq!(connecting.await.1["code"], "driver-connect-failed");
    assert!(paired.now_or_never().is_none(), "the extension can still wake up");
    assert!(recent.now_or_never().is_none(), "the endpoint can still reconnect");
}

#[tokio::test]
async fn a_failed_driver_handshake_wakes_waiters_by_key_and_endpoint() {
    let h = harness().await;
    let relay = &h.handle.relay;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("ws://{addr}/session");
    let key = format!("driver:bidi:{addr}");
    let body = json!({ "protocol": "webdriver-bidi", "url": url });
    let background = relay.clone();
    let connecting = tokio::spawn(async move { crate::drivers::connect(&background, &body).await });
    let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();

    let by_key = relay.target_for(Some(&key));
    let by_url = relay.target_for(Some(&url));
    tokio::pin!(by_key, by_url);
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut by_key).await.is_err());
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut by_url).await.is_err());
    drop(stream);
    let (a, b) = tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(by_key, by_url) })
        .await.expect("failure wakes both waiters");
    assert!(a.is_err() && b.is_err());
    assert_eq!(connecting.await.unwrap().1["code"], "driver-connect-failed");
    assert!(relay.st().connecting.is_empty());
}

#[tokio::test]
async fn a_stale_display_name_does_not_exclude_a_recorded_firefox_profile() {
    let (h, _, _events) = connected("chrome", 790).await;
    let relay = &h.handle.relay;
    let (port, _) = drivers_tests::fake_bidi(None).await;
    let mut record = recorded_firefox("firefox", port);
    record.name = Some("Work Firefox".into());
    let key = record.driver_key();
    relay.st().identify(&h.paths, "a-revoked", "Work Firefox", false);
    relay.st().identify(&h.paths, &key, "Work Firefox", false);
    crate::firefox::record(&h.paths, record).unwrap();
    let target = relay.target_for(Some("Work Firefox")).await.unwrap();
    assert!(matches!(target, BrowserRef::Direct(driver) if driver.key == key));
}

#[tokio::test]
async fn preferred_firefox_auto_attaches_even_while_chrome_is_connected() {
    let (h, _, _events) = connected("chrome", 740).await;
    let relay = h.handle.relay.clone();
    let (port, seen) = drivers_tests::fake_bidi(None).await;
    let (other_port, other_seen) = drivers_tests::fake_bidi(None).await;
    crate::firefox::record(&h.paths, recorded_firefox("zen", other_port)).unwrap();
    crate::firefox::record(&h.paths, recorded_firefox("firefox", port)).unwrap();
    relay.auto_attached.lock().unwrap().clear();
    relay.st().identify(&h.paths, "other-chrome", "Other Chrome", false);
    for name in ["other-chrome", "firefoxx"] {
        relay.set_preferred_browser(Some(name.into())).unwrap();
        assert!(relay.target_for(None).await.is_err());
        assert!(relay.target_for(Some(name)).await.is_err());
        assert!(seen.lock().unwrap().is_empty(), "{name} must not start a Firefox session");
        assert!(relay.st().drivers.is_empty());
    }
    relay.set_preferred_browser(Some("firefox".into())).unwrap();
    assert!(matches!(relay.target_for(None).await.unwrap(), BrowserRef::Direct(d) if d.id == "firefox"));
    assert!(seen.lock().unwrap().iter().any(|method| method == "session.new"));
    assert!(other_seen.lock().unwrap().is_empty(), "only the requested profile should attach");
}

#[tokio::test]
async fn the_default_browser_waits_for_a_paired_chrome_during_cold_start() {
    use self::drivers_tests::{FakeBrowser, register};

    let h = harness().await;
    let relay = h.handle.relay.clone();
    crate::pairing::issue_browser_token(&h.paths, "profile-direct-cold", None, None).unwrap();
    let fake = FakeBrowser::new();
    register(&relay, &fake).await;
    let waiting = relay.clone();
    let call = tokio::spawn(async move { matches!(waiting.target_for(None).await, Ok(BrowserRef::Extension(_))) });
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!call.is_finished(), "a paired Chrome is expected back during the cold start");
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-direct-cold").await;
    let (_seen, events) = fake_extension(socket, 900);
    events.send(json!({ "method": "ready" })).unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(10), call).await.unwrap().unwrap(), "the default is the Chrome it waited for");

    // Past the cold start, with no Chrome expected, the direct browser answers at once.
    let later = harness().await;
    crate::pairing::issue_browser_token(&later.paths, "profile-direct-late", None, None).unwrap();
    later.handle.relay.set_age_for_test(Duration::from_secs(36));
    register(&later.handle.relay, &FakeBrowser::new()).await;
    let started = std::time::Instant::now();
    assert!(matches!(later.handle.relay.target_for(None).await, Ok(BrowserRef::Direct(_))));
    assert!(started.elapsed() < Duration::from_secs(1));
}
