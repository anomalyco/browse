//! Relay restart, tab reclaim, keepOpen, and idle-reaping lifecycle tests.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_id_survives_a_relay_restart() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-stable-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, "profile-stable").await;
    let (_seen, events) = fake_extension(socket, 300);
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = first.handle.relay.clone();
    eventually("the browser", || relay.st().connected()).await;
    let named = tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail" })).await;
    let named = text(&serde_json::to_value(&named).unwrap())["tab"].as_i64().unwrap();
    let plain = first.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    assert_ne!(named, plain);
    relay.persist_now();
    first.handle.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::mem::forget(first);

    // The relay starts again. Its registry comes back from disk and the browser announces the same tabs by their
    // Chrome ids, so both the relay ids and the chosen id agents know them by come back.
    let second = harness_at(paths.clone()).await;
    let socket = pair_with_token(second.handle.port(), &paths, "profile-stable").await;
    let (_seen, events) = fake_extension(socket, 300);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": named, "agent": true } })).unwrap();
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": plain, "agent": true } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = second.handle.relay.clone();
    eventually("the restored tabs", || relay.st().tabs.contains_key(&named) && relay.st().tabs.contains_key(&plain)).await;
    let listed = text(&serde_json::to_value(tool(&relay, "tabs", json!({})).await).unwrap());
    let entry = listed["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == named).unwrap();
    assert_eq!(entry["id"], "work-mail", "the chosen id comes back with the tab");
    assert_eq!(entry["url"], "about:blank");
}

#[tokio::test]
async fn a_lent_tab_survives_a_relay_restart() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-lent-stable-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, "profile-lent-stable").await;
    let (_seen, events) = fake_extension(socket, 700);
    events.send(json!({ "method": "ready" })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 700 } })).unwrap();
    let relay = first.handle.relay.clone();
    eventually("the lent tab", || relay.st().tabs.contains_key(&700)).await;
    relay.persist_now();
    first.handle.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::mem::forget(first);

    let second = harness_at(paths.clone()).await;
    let socket = pair_with_token(second.handle.port(), &paths, "profile-lent-stable").await;
    let (_seen, events) = fake_extension(socket, 700);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 700 } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = second.handle.relay.clone();
    eventually("the lent tab to come back", || relay.st().tabs.contains_key(&700)).await;
    let listed = second.handle.browser().tabs().await.unwrap();
    let entry = listed.iter().find(|t| t.tab == 700).unwrap();
    assert!(entry.lent);
    assert_eq!(entry.chosen, None);
}

#[tokio::test]
async fn a_chosen_tab_closes_when_idle_like_any_other() {
    let (h, _seen, _events) = connected("profile-chosen-idle", 400).await;
    let relay = h.handle.relay.clone();
    let named = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail" })).await).unwrap())["tab"].as_i64().unwrap();
    let plain = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    {
        let mut st = relay.st();
        for tab in [named, plain] {
            let entry = st.tabs.get_mut(&tab).unwrap();
            entry.last_used = std::time::Instant::now() - Duration::from_secs(3_600);
        }
    }
    let idle = relay.idle_tabs(Duration::from_secs(60));
    assert!(idle.iter().any(|(tab, _)| *tab == named), "a chosen id closes when idle: {idle:?}");
    assert!(idle.iter().any(|(tab, _)| *tab == plain), "other idle tabs still close: {idle:?}");
    let closed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": "work-mail", "idleMinutes": 0 })).await).unwrap());
    assert_eq!(closed["closed"], json!([named]), "{closed}");
    assert!(!relay.st().tabs.contains_key(&named));
}

/// The relay's own sweep follows the extension's idleMinutes, not the direct-browser TTL (#377).
#[tokio::test]
async fn idle_cleanup_follows_the_extension_setting() {
    let (h, seen, _events) = connected("profile-idle-setting", 420).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let idle_for = |minutes: u64| relay.st().tabs.get_mut(&tab).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(minutes * 60);
    let direct = Some(Duration::from_secs(15 * 60));

    tool(&relay, "settings", json!({ "set": { "idleMinutes": "never" } })).await;
    idle_for(600);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(seen.commands("tabs.remove").is_empty(), "never keeps the tab open");
    assert!(relay.st().tabs.contains_key(&tab));

    tool(&relay, "settings", json!({ "set": { "idleMinutes": 30 } })).await;
    idle_for(16);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(seen.commands("tabs.remove").is_empty(), "the extension's 30 minute setting wins over the direct TTL");
    idle_for(31);
    crate::serve::reap_idle(&relay, direct).await;
    assert_eq!(seen.commands("tabs.remove").len(), 1, "past the setting it closes");
    assert!(!relay.st().tabs.contains_key(&tab));
}

/// A direct TTL like the one from OPENCODE_BROWSER_IDLE_TAB_TTL_MS (passed to `reap_idle` the way the relay does)
/// covers tabs no browser setting covers: 0 (`None`) never, and a time closes past it. An extension tab still follows
/// its browser's idleMinutes setting.
#[tokio::test]
async fn environment_idle_time_covers_tabs_without_a_setting_only() {
    use self::drivers_tests::{FakeBrowser, register};

    let (h, _seen, _events) = connected("profile-env-idle", 430).await;
    let relay = h.handle.relay.clone();
    let fake = FakeBrowser::new();
    register(&relay, &fake).await;
    let browser = h.handle.browser();
    let direct = browser.open_tab(None, &TabOptions { browser: Some("firefox".into()), ..TabOptions::default() }).await.unwrap().tab;
    let idle_for = |tab: i64, minutes: u64| relay.st().tabs.get_mut(&tab).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(minutes * 60);

    // The env's 0 is None: a directly driven tab is never reaped.
    idle_for(direct, 16);
    crate::serve::reap_idle(&relay, None).await;
    assert!(relay.st().tabs.contains_key(&direct), "0 (None) never reaps a directly driven tab");

    // A time closes a directly driven tab past it, and leaves one under it.
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(20 * 60))).await;
    assert!(relay.st().tabs.contains_key(&direct), "16 minutes is under the environment's 20");
    idle_for(direct, 21);
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(20 * 60))).await;
    assert!(!relay.st().tabs.contains_key(&direct), "21 minutes is past the environment's 20");

    // A tab in the extension's browser still follows the extension's own setting, not the environment's value.
    let ext = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    tool(&relay, "settings", json!({ "set": { "idleMinutes": 30 } })).await;
    idle_for(ext, 16);
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(60))).await;
    assert!(relay.st().tabs.contains_key(&ext), "the extension's 30 minutes wins over the 1 minute environment value");
    idle_for(ext, 31);
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(60))).await;
    assert!(!relay.st().tabs.contains_key(&ext), "past the extension's 30 minutes the tab closes");
}

#[tokio::test]
async fn keep_open_tabs_survive_idle_cleanup() {
    let (h, seen, _events) = connected("profile-keep-open", 405).await;
    let relay = h.handle.relay.clone();
    let opened = tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": true })).await;
    let kept = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    assert!(!tool_text(&opened).contains("can't keep tabs open"), "a capable extension needs no warning: {}", tool_text(&opened));
    let normal = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    assert!(seen.commands("tabs.create")[0]["params"]["keepOpen"].as_bool().unwrap(), "the extension is told, so its own cleanup keeps it");
    // The extension always hears the current value: true for the kept tab, false for a default one.
    eventually("the keepOpen commands", || seen.commands("tabs.keepOpen").len() == 2).await;
    let keep_open_commands = seen.commands("tabs.keepOpen");
    assert_eq!(keep_open_commands[0]["params"], json!({ "tabId": kept, "keepOpen": true }));
    assert_eq!(keep_open_commands[1]["params"], json!({ "tabId": normal, "keepOpen": false }), "a default tab clears any stale flag: {keep_open_commands:?}");
    let listed = text(&serde_json::to_value(tool(&relay, "tabs", json!({})).await).unwrap());
    let entry = listed["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == kept).unwrap();
    assert_eq!(entry["keepOpen"], true, "tabs list shows the option: {entry}");
    {
        let mut st = relay.st();
        for tab in [kept, normal] {
            let entry = st.tabs.get_mut(&tab).unwrap();
            entry.last_used = std::time::Instant::now() - Duration::from_secs(3_600);
        }
    }
    let idle = relay.idle_tabs(Duration::from_secs(60));
    assert!(!idle.iter().any(|(tab, _)| *tab == kept), "a keepOpen tab stays: {idle:?}");
    assert!(idle.iter().any(|(tab, _)| *tab == normal), "a normal tab still closes: {idle:?}");
    let closed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": "keep-me", "idleMinutes": 0 })).await).unwrap());
    assert_eq!(closed["closed"], json!([]), "{closed}");

    // Asking again with a different keepOpen updates the stored option, says so, and tells the extension.
    let updated = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": false })).await).unwrap());
    assert_eq!(updated["existed"], true);
    assert!(updated["note"].as_str().unwrap().contains("keepOpen is now off"), "{updated}");
    eventually("the keepOpen off command", || seen.commands("tabs.keepOpen").len() == 3).await;
    assert_eq!(seen.commands("tabs.keepOpen")[2]["params"], json!({ "tabId": kept, "keepOpen": false }));
    let closed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": "keep-me", "idleMinutes": 0 })).await).unwrap());
    assert_eq!(closed["closed"], json!([kept]), "with keepOpen off, idle cleanup closes it again: {closed}");
}

/// The Chrome Web Store 0.0.17 extension speaks protocol 3 but announces no capabilities and predates keepOpen:
/// keepOpen is the relay's alone, and the agent is told the extension still closes the tab when idle.
#[tokio::test]
async fn keep_open_on_an_older_extension_warns_and_keeps_the_tab() {
    let (h, seen, _events) = connected_versioned("profile-keep-open-old", 440, &[], "0.0.17").await;
    let relay = h.handle.relay.clone();
    let opened = tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": true })).await;
    assert!(!opened.is_error, "{}", tool_text(&opened));
    let kept = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    assert!(seen.commands("tabs.create")[0]["params"].get("keepOpen").is_none(), "an old extension isn't sent a keepOpen it ignores: {:?}", seen.commands("tabs.create"));
    assert!(
        tool_text(&opened).contains("The connected browse extension (0.0.17) can't keep tabs open yet, so this tab still closes when idle. Update the extension to 0.1.2 or newer to keep it open."),
        "{}",
        tool_text(&opened)
    );
    settled(&seen, kept).await;
    assert!(seen.commands("tabs.keepOpen").is_empty(), "an old extension never gets tabs.keepOpen: {:?}", seen.commands("tabs.keepOpen"));
    {
        let mut st = relay.st();
        st.tabs.get_mut(&kept).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(3_600);
    }
    assert!(!relay.idle_tabs(Duration::from_secs(60)).iter().any(|(tab, _)| *tab == kept), "the relay's own exemption still keeps it");

    // Turning it on for an existing chosen-id tab warns too, and sends nothing.
    let plain = tool(&relay, "tabs", json!({ "action": "new", "id": "later" })).await;
    assert!(!tool_text(&plain).contains("can't keep tabs open"), "no warning without keepOpen: {}", tool_text(&plain));
    let toggled = tool(&relay, "tabs", json!({ "action": "new", "id": "later", "keepOpen": true })).await;
    assert!(tool_text(&toggled).contains("can't keep tabs open yet, so this tab still closes when idle"), "{}", tool_text(&toggled));
    let later = text(&serde_json::to_value(&toggled).unwrap())["tab"].as_i64().unwrap();
    assert!(relay.st().tabs.get(&later).is_some_and(|t| t.options.keep_open), "the relay keeps it anyway");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(seen.commands("tabs.keepOpen").is_empty(), "the toggle sends nothing to an old extension: {:?}", seen.commands("tabs.keepOpen"));
}

/// 0.1.2 through 0.1.5 handle keepOpen but only announce `tab-release`: the relay must still send the flag, or their
/// idle cleanup closes a tab browse says is kept, and must not tell the agent to update.
#[tokio::test]
async fn keep_open_is_sent_to_an_unannounced_but_capable_extension() {
    let (h, seen, _events) = connected_versioned("profile-keep-open-0-1-5", 470, &["tab-release"], "0.1.5").await;
    let relay = h.handle.relay.clone();
    let opened = tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": true })).await;
    assert!(!opened.is_error, "{}", tool_text(&opened));
    let kept = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    assert!(!tool_text(&opened).contains("can't keep tabs open"), "0.1.5 handles keepOpen: {}", tool_text(&opened));
    assert_eq!(seen.commands("tabs.create")[0]["params"]["keepOpen"], true, "the extension is told at creation: {:?}", seen.commands("tabs.create"));
    eventually("the keepOpen command", || seen.commands("tabs.keepOpen").iter().any(|c| c["params"] == json!({ "tabId": kept, "keepOpen": true }))).await;

    // A default tab still clears any stale flag, as for an extension that announces the capability.
    let normal = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    eventually("the cleared keepOpen", || seen.commands("tabs.keepOpen").iter().any(|c| c["params"] == json!({ "tabId": normal, "keepOpen": false }))).await;
}

/// An extension without keep-open hears about it once per tab: a renewed debugger and a reclaim after a relay restart
/// must not add the warning again.
#[tokio::test]
async fn an_older_extension_is_warned_about_keep_open_only_once() {
    let (h, _seen, events) = connected_versioned("profile-keep-open-once", 480, &[], "0.0.17").await;
    let relay = h.handle.relay.clone();
    let opened = tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": true })).await;
    assert!(tool_text(&opened).contains("can't keep tabs open"), "{}", tool_text(&opened));
    let kept = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    assert!(relay.st().tabs[&kept].warnings.is_empty(), "the call that opened it took the warning");

    // A renewed debugger: the same page attaches again with the tab's options.
    let again = crate::tabs::Attach::again(&relay.st().tabs[&kept], true, None);
    relay.setup_tab(again).await.unwrap();
    assert!(relay.st().tabs[&kept].warnings.is_empty(), "a re-attach must not warn again");

    // A relay restart reclaiming an agent tab the registry says was keepOpen.
    let held = crate::registry::PersistedTab {
        tab: 481,
        local_tab: Some(481),
        target_id: "T481".into(),
        browser_key: "profile-keep-open-once".into(),
        opener: None,
        options: TabOptions { keep_open: true, ..TabOptions::default() },
        created_at: String::new(),
        chosen: None,
        lent: false,
    };
    relay.st().restorable.insert("T481".into(), held);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 481, "agent": true } })).unwrap();
    eventually("the reclaimed tab", || relay.st().tabs.get(&481).is_some_and(|t| t.options.keep_open)).await;
    assert!(relay.st().tabs[&481].warnings.is_empty(), "a reclaimed tab must not warn again");
}

/// A reconnect that doesn't re-announce a keepOpen tab re-attaches it from the relay's record, without warning again.
#[tokio::test]
async fn a_reconnect_does_not_warn_about_keep_open_again() {
    let h = harness().await;
    let port = h.handle.port();
    let relay = h.handle.relay.clone();
    let profile = "profile-keep-open-reconnect";
    let socket = pair_versioned(port, &h.paths, profile, &[], "0.0.17").await;
    let (_seen, events) = fake_extension(socket, 490);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("the browser", || relay.st().connected()).await;

    let opened = tool(&relay, "tabs", json!({ "action": "new", "id": "keep-me", "keepOpen": true })).await;
    assert!(tool_text(&opened).contains("can't keep tabs open"), "{}", tool_text(&opened));
    let kept = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    assert!(relay.st().tabs[&kept].warnings.is_empty(), "the call that opened it took the warning");

    // The extension goes away and comes back without announcing the tab again.
    let link = relay.st().links[0].clone();
    relay.link_closed(&link, "test");
    eventually("the tab to be remembered", || !relay.st().tabs.contains_key(&kept) && relay.st().reconnect_owners.values().any(|known| known.tab == kept)).await;
    drop(events);
    let socket = pair_versioned(port, &h.paths, profile, &[], "0.0.17").await;
    let (seen, events) = fake_extension(socket, 500);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("the browser back", || relay.st().connected()).await;

    // The relay re-attached the tab itself: the agent already knows, so no second warning.
    settled(&seen, kept).await;
    assert!(relay.st().tabs.get(&kept).is_some_and(|t| t.options.keep_open), "the tab came back with its options");
    assert!(relay.st().tabs[&kept].warnings.is_empty(), "a reconnect must not warn again");
}

#[test]
fn keep_open_versions_match_the_extensions_that_handle_it() {
    use crate::protocol::version_keeps_open;
    assert!(!version_keeps_open("0.1.1"), "0.1.1 ignores keepOpen");
    assert!(version_keeps_open("0.1.2"), "0.1.2 handles it without announcing it");
    assert!(version_keeps_open("0.1.5"));
    assert!(version_keeps_open("0.1.6-dev.3"), "a pre-release counts as its base version");
    assert!(version_keeps_open("0.1.6.57"), "a dev build's four-part manifest version");
    assert!(version_keeps_open("1.0.0"));
    assert!(!version_keeps_open("0.0.17"));
    assert!(!version_keeps_open("0.1.2.x"), "every part must be a number");
    assert!(!version_keeps_open("garbage"));
    assert!(!version_keeps_open(""));
}

/// The extension keeps keepOpen per tracked tab, and a tab it released stays tracked. A tab reclaimed with default
/// options must be told the flag is off, or a stale true would never be cleared.
#[tokio::test]
async fn a_reclaimed_tab_with_default_options_clears_a_stale_keep_open() {
    let h = harness().await;
    let port = h.handle.port();
    let relay = h.handle.relay.clone();
    let held = crate::registry::PersistedTab {
        tab: 451,
        local_tab: Some(451),
        target_id: "T451".into(),
        browser_key: "profile-keep-open-reclaim".into(),
        opener: None,
        options: TabOptions::default(),
        created_at: String::new(),
        chosen: None,
        lent: false,
    };
    relay.st().restorable.insert("T451".into(), held);
    let socket = pair_with_token(port, &h.paths, "profile-keep-open-reclaim").await;
    let (seen, events) = fake_extension(socket, 460);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 451, "agent": true } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("the reclaimed tab", || relay.st().tabs.get(&451).is_some_and(|t| !t.options.keep_open)).await;
    eventually("the cleared keepOpen", || seen.commands("tabs.keepOpen").iter().any(|c| c["params"] == json!({ "tabId": 451, "keepOpen": false }))).await;
}

#[tokio::test]
async fn multi_browser_restart_preserves_colliding_tab_ids_in_reverse_reconnect_order() {
    let h = harness().await;
    let port = h.handle.port();
    let relay = h.handle.relay.clone();

    // Before restart: browser A owned local tab 42 as relay tab 42; browser B owned local tab 42 as relay tab 1_000_000_000.
    relay.st().load_restorable(vec![
        crate::registry::PersistedTab {
            tab: 42,
            local_tab: None,
            target_id: "T_A_42".into(),
            browser_key: "profile-a".into(),
            opener: None,
            options: grouped("from-a"),
            created_at: String::new(),
            chosen: Some("tab-a".into()),
            lent: false,
        },
        crate::registry::PersistedTab {
            tab: 1_000_000_000,
            local_tab: Some(42),
            target_id: "T_B_42".into(),
            browser_key: "profile-b".into(),
            opener: None,
            options: grouped("from-b"),
            created_at: String::new(),
            chosen: Some("tab-b".into()),
            lent: false,
        },
    ]);

    // Browser B reconnects FIRST and announces its local tab 42. It must keep relay tab 1_000_000_000, NOT steal 42.
    let sock_b = pair_with_token(port, &h.paths, "profile-b").await;
    let urls_b = TargetUrls::default();
    urls_b.lock().unwrap().target_prefix = Some("T_B_".into());
    let (_seen_b, events_b) = fake_extension_with_urls(sock_b, 42, urls_b);
    events_b.send(json!({ "method": "debugger.attached", "params": { "tabId": 42, "agent": true } })).unwrap();
    events_b.send(json!({ "method": "ready" })).unwrap();
    eventually("browser B restored on 1_000_000_000", || {
        relay.st().tabs.get(&1_000_000_000).is_some_and(|t| t.chosen.as_deref() == Some("tab-b"))
    })
    .await;
    assert!(!relay.st().tabs.contains_key(&42), "browser B must not take browser A's relay tab id 42");

    // Browser A reconnects SECOND and announces its local tab 42. It gets its original relay tab id 42 back.
    let sock_a = pair_with_token(port, &h.paths, "profile-a").await;
    let urls_a = TargetUrls::default();
    urls_a.lock().unwrap().target_prefix = Some("T_A_".into());
    let (_seen_a, events_a) = fake_extension_with_urls(sock_a, 42, urls_a);
    events_a.send(json!({ "method": "debugger.attached", "params": { "tabId": 42, "agent": true } })).unwrap();
    events_a.send(json!({ "method": "ready" })).unwrap();
    eventually("browser A restored on 42", || {
        relay.st().tabs.get(&42).is_some_and(|t| t.chosen.as_deref() == Some("tab-a"))
    })
    .await;
}
