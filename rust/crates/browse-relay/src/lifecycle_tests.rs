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

/// A take-back the extension queued while the relay was away arrives right after the tab's announce, before it is set
/// up again: it must take the tab back, not lend it a second time.
#[tokio::test]
async fn a_queued_take_back_is_not_lent_again_on_reconnect() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-take-back-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, "profile-take-back").await;
    let (_seen, events) = fake_extension(socket, 710);
    events.send(json!({ "method": "ready" })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 710 } })).unwrap();
    let relay = first.handle.relay.clone();
    eventually("the lent tab", || relay.st().tabs.contains_key(&710)).await;
    relay.persist_now();
    first.handle.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::mem::forget(first);

    let second = harness_at(paths.clone()).await;
    let socket = pair_with_token(second.handle.port(), &paths, "profile-take-back").await;
    let (seen, events) = fake_extension(socket, 710);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 710 } })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 710, "lending": false } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = second.handle.relay.clone();
    eventually("the tab taken back", || !seen.commands("debugger.detach").is_empty() && !relay.st().tabs.contains_key(&710)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!relay.st().tabs.contains_key(&710), "the taken-back tab stays taken back");
    assert!(second.handle.browser().tabs().await.unwrap().iter().all(|t| t.tab != 710));
}

#[tokio::test]
async fn a_chosen_tab_closes_when_idle_like_any_other() {
    use self::drivers_tests::{FakeBrowser, register};

    let (h, seen, _events) = connected("profile-chosen-idle", 400).await;
    let relay = h.handle.relay.clone();
    let fake = FakeBrowser::new();
    register(&relay, &fake).await;

    // On a direct browser, the relay's own idle sweep treats chosen-id and plain tabs identically.
    let direct_named = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail-ff", "browser": "firefox" })).await).unwrap())["tab"].as_i64().unwrap();
    let direct_plain = h.handle.browser().open_tab(None, &TabOptions { browser: Some("firefox".into()), ..TabOptions::default() }).await.unwrap().tab;
    {
        let mut st = relay.st();
        for tab in [direct_named, direct_plain] {
            st.tabs.get_mut(&tab).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(3_600);
        }
    }
    let idle = relay.idle_tabs(Duration::from_secs(60));
    assert!(idle.iter().any(|(tab, _)| *tab == direct_named), "a direct chosen id closes when idle: {idle:?}");
    assert!(idle.iter().any(|(tab, _)| *tab == direct_plain), "other direct idle tabs still close: {idle:?}");

    // On an extension browser, chosen-id tabs do not set keepOpen (so extension TabCleanup closes them when idle),
    // and explicit `tabs close --idleMinutes 0` closes them on demand.
    let named = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "work-mail" })).await).unwrap())["tab"].as_i64().unwrap();
    assert_ne!(seen.commands("tabs.create")[0]["params"].get("keepOpen").and_then(Value::as_bool), Some(true));
    eventually("keepOpen false", || seen.commands("tabs.keepOpen").iter().any(|c| c["params"] == json!({ "tabId": named, "keepOpen": false }))).await;
    let closed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": "work-mail", "idleMinutes": 0 })).await).unwrap());
    assert_eq!(closed["closed"], json!([named]), "{closed}");
    assert!(!relay.st().tabs.contains_key(&named));
}

/// The relay's idle sweep leaves agent-opened extension tabs to the extension's `TabCleanup` alarm and detaches lent
/// extension tabs following the browser's pushed `idleMinutes` setting (zero `settings.get` polls), falling back to
/// `settings.get` only for older extensions that never pushed `idleMinutes`.
#[tokio::test]
async fn idle_cleanup_follows_the_extension_setting() {
    let (h, seen, events) = connected("profile-idle-setting", 420).await;
    let relay = h.handle.relay.clone();
    let direct = Some(Duration::from_secs(15 * 60));

    // Agent-opened extension tabs are owned by the extension's TabCleanup alarm, not Rust reap_idle.
    let agent = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    relay.st().tabs.get_mut(&agent).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(600 * 60);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(seen.commands("tabs.remove").is_empty(), "relay never closes agent extension tabs on idle");
    assert!(relay.st().tabs.contains_key(&agent));

    // Lent extension tabs follow the browser's pushed idleMinutes setting with zero settings.get polls.
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 425 } })).unwrap();
    eventually("lent tab attached", || relay.st().tabs.contains_key(&425)).await;
    let idle_for = |minutes: u64| relay.st().tabs.get_mut(&425).unwrap().last_used = std::time::Instant::now() - Duration::from_secs(minutes * 60);

    events.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": { "pdf": "off" }, "idleMinutes": 0 } })).unwrap();
    eventually("pushed idle_ttl = never", || relay.st().default_link().and_then(|l| l.idle_ttl()) == Some(None)).await;
    idle_for(600);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(relay.st().tabs.contains_key(&425), "never keeps the lent tab attached");
    assert!(seen.commands("settings.get").is_empty(), "pushed idleMinutes avoids polling settings.get");

    events.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": { "pdf": "off" }, "idleMinutes": 30 } })).unwrap();
    eventually("pushed idle_ttl = 30m", || relay.st().default_link().and_then(|l| l.idle_ttl()) == Some(Some(Duration::from_secs(30 * 60)))).await;
    idle_for(16);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(relay.st().tabs.contains_key(&425), "the extension's 30 minute setting wins over the direct TTL");
    idle_for(31);
    crate::serve::reap_idle(&relay, direct).await;
    assert!(!relay.st().tabs.contains_key(&425), "past 30 minutes the lent tab detaches");
    assert_eq!(seen.commands("debugger.detach").len(), 1, "lent tab detaches instead of closing");
    assert!(seen.commands("tabs.remove").is_empty(), "lent tab is never closed");
    assert!(seen.commands("settings.get").is_empty(), "still zero settings.get polls");
}

/// A popup opened while an agent is busy in a lent tab is adopted as an agent tab; the relay marks its
/// `debugger.attach` with `agent: true` so the extension's `TabCleanup` tracks and closes it when idle.
#[tokio::test]
async fn popup_from_busy_lent_tab_marks_debugger_attach_as_agent() {
    let (h, seen, events) = connected("profile-lent-popup-agent", 426).await;
    let relay = h.handle.relay.clone();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 426 } })).unwrap();
    eventually("lent tab attached", || relay.st().tabs.contains_key(&426)).await;
    h.handle.browser().set_busy(426, "call", true);
    events.send(json!({ "method": "tabs.opened", "params": { "tabId": 427, "openerTabId": 426 } })).unwrap();
    eventually("popup adopted", || relay.st().tabs.contains_key(&427)).await;
    let attach = seen
        .commands("debugger.attach")
        .into_iter()
        .find(|c| c["params"]["tabId"] == json!(427))
        .expect("popup debugger.attach");
    assert_eq!(attach["params"]["agent"], json!(true), "busy lent popup must ask extension to track it: {attach}");
}

/// A direct TTL like the one from OPENCODE_BROWSER_IDLE_TAB_TTL_MS (passed to `reap_idle` the way the relay does)
/// covers direct tabs only: 0 (`None`) never, and a time closes past it. Lent extension tabs without a pushed
/// `idleMinutes` fall back to `settings.get` and follow their browser's setting rather than the env var.
#[tokio::test]
async fn environment_idle_time_covers_tabs_without_a_setting_only() {
    use self::drivers_tests::{FakeBrowser, register};

    let (h, _seen, events) = connected("profile-env-idle", 430).await;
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

    // A lent extension tab on an extension that hasn't pushed idleMinutes falls back to settings.get, not the env var.
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 435 } })).unwrap();
    eventually("lent tab attached", || relay.st().tabs.contains_key(&435)).await;
    tool(&relay, "settings", json!({ "set": { "idleMinutes": 30 } })).await;
    idle_for(435, 16);
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(60))).await;
    assert!(relay.st().tabs.contains_key(&435), "the extension's 30 minutes wins over the 1 minute environment value");
    idle_for(435, 31);
    crate::serve::reap_idle(&relay, Some(Duration::from_secs(60))).await;
    assert!(!relay.st().tabs.contains_key(&435), "past the extension's 30 minutes the lent tab detaches");
}

#[tokio::test]
async fn keep_open_tabs_survive_idle_cleanup() {
    use self::drivers_tests::{FakeBrowser, register};

    let (h, seen, _events) = connected("profile-keep-open", 405).await;
    let relay = h.handle.relay.clone();
    let fake = FakeBrowser::new();
    register(&relay, &fake).await;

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

    // On a direct browser, the relay's own idle sweep keeps keepOpen tabs and reaps normal ones.
    let direct_kept = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "new", "id": "keep-ff", "browser": "firefox", "keepOpen": true })).await).unwrap())["tab"].as_i64().unwrap();
    let direct_normal = h.handle.browser().open_tab(None, &TabOptions { browser: Some("firefox".into()), ..TabOptions::default() }).await.unwrap().tab;
    {
        let mut st = relay.st();
        for tab in [kept, direct_kept, direct_normal] {
            let entry = st.tabs.get_mut(&tab).unwrap();
            entry.last_used = std::time::Instant::now() - Duration::from_secs(3_600);
        }
    }
    let idle = relay.idle_tabs(Duration::from_secs(60));
    assert!(!idle.iter().any(|(tab, _)| *tab == direct_kept), "a keepOpen direct tab stays: {idle:?}");
    assert!(idle.iter().any(|(tab, _)| *tab == direct_normal), "a normal direct tab still closes: {idle:?}");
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
/// keepOpen only exempts the tab from explicit `tabs close --idleMinutes`, and the agent is told the extension still closes it when idle.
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
    let closed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": "keep-me", "idleMinutes": 0 })).await).unwrap());
    assert_eq!(closed["closed"], json!([]), "keepOpen still exempts the tab from explicit idle close: {closed}");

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

/// Issue #485: while a handoff is waiting on the user (e.g. a 1Password passkey prompt), Chrome detaching the
/// debugger with target_closed leaves the tab detached without probing or reattaching until the user continues.
#[tokio::test]
async fn target_closed_during_handoff_stays_detached_until_user_continues() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-handoff-passkey", 510, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    let handoff_relay = relay.clone();
    let handoff = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Sign in with your passkey", Duration::from_secs(30)).await
    });
    eventually("handoff to be waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let handoff_id = relay.st().handoffs[&tab].id.clone();

    let attaches_before = seen.commands("debugger.attach").len();
    let probes_before = seen.cdp("Target.getTargetInfo").len();
    let enables_before = seen.cdp("Page.enable").len();

    // 1Password opens its passkey prompt and Chrome detaches with target_closed.
    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } })).unwrap();
    eventually("tab to record deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
    })
    .await;

    // Wait past the old 50/100/150 ms probe window: the relay must not probe or reattach while waiting.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(seen.commands("debugger.attach").len(), attaches_before, "must not reattach during handoff");
    assert_eq!(seen.cdp("Target.getTargetInfo").len(), probes_before, "must not probe during handoff");
    assert!(relay.st().tabs.contains_key(&tab), "tab stays registered");

    // User finishes passkey sign-in and clicks Continue: relay reattaches before run_handoff returns.
    relay.complete_handoff(tab, &handoff_id);
    let result = tokio::time::timeout(Duration::from_secs(5), handoff).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");
    assert!(seen.commands("debugger.attach").len() > attaches_before, "relay reattached after Continue");
    assert!(seen.cdp("Page.enable").len() > enables_before, "relay re-enabled Page after Continue");
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached));
}

/// Issue #502: while the debugger stays detached for a handoff, the tab list still follows the page (from the
/// browser's tab list, which the fake extension answers with https://example.com/now/<tab>) without reattaching.
#[tokio::test]
async fn tabs_list_follows_a_tab_detached_during_handoff() {
    let answers = TargetUrls::default();
    let capabilities = ["tab-release", "tab-windows", "keep-open", "tab-pages"];
    let (h, seen, events) = connected_with_urls_and_capabilities("profile-handoff-list", 540, answers.clone(), &capabilities).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let handoff_relay = relay.clone();
    let _handoff = tokio::spawn(async move { handoff_relay.run_handoff(tab, "Sign in", Duration::from_secs(30)).await });
    eventually("handoff to be waiting", || relay.st().handoffs.contains_key(&tab)).await;
    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } })).unwrap();
    eventually("tab to record deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
    })
    .await;
    let attaches_before = seen.commands("debugger.attach").len();
    // Detached, the tab can't answer through CDP.
    answers.lock().unwrap().queued.insert(tab, VecDeque::from(["!error".to_string()]));

    let listed = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "list" })).await).unwrap());
    let entry = listed["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == tab).cloned().unwrap();
    assert_eq!(entry["url"], format!("https://example.com/now/{tab}"), "{listed}");
    assert_eq!(entry["title"], "Now", "{listed}");
    assert_eq!(seen.commands("tabs.pages").len(), 1);
    assert_eq!(seen.commands("debugger.attach").len(), attaches_before, "must not reattach during handoff");
}

/// If another extension's UI is still dismissing when the user clicks Continue, run_handoff returns promptly,
/// marks the tab blocked, and retries reattach in the background until it clears.
#[tokio::test]
async fn handoff_reattach_retries_in_background_if_protected_ui_still_active() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-handoff-protected", 520, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    let handoff_relay = relay.clone();
    let handoff = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Sign in with your passkey", Duration::from_secs(30)).await
    });
    eventually("handoff to be waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let handoff_id = relay.st().handoffs[&tab].id.clone();

    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } })).unwrap();
    eventually("tab to record deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
    })
    .await;

    let enables_before = seen.cdp("Page.enable").len();
    answers.lock().unwrap().refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    relay.complete_handoff(tab, &handoff_id);

    // Must not hang waiting for the foreign frame to disappear.
    let result = tokio::time::timeout(Duration::from_secs(3), handoff).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.protected_ui));

    // Once the password-manager UI finishes closing, background retry reattaches and clears protected_ui.
    answers.lock().unwrap().refuse = None;
    eventually_within("tab to reattach once popup clears", Duration::from_secs(5), || {
        seen.cdp("Page.enable").len() > enables_before
            && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.protected_ui)
    })
    .await;
}

/// If a passkey sign-in redirected onto an off-allowlist origin while detached during handoff, reattaching after
/// Continue enforces the tab's domain allowlist and blanks the page.
#[tokio::test]
async fn handoff_reattach_enforces_domain_allowlist() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-handoff-allowlist", 530, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let options = TabOptions { allowed_origins: Some(vec!["https://allowed.example".into()]), ..TabOptions::default() };
    let tab = browser.open_tab(None, &options).await.unwrap().tab;

    let handoff_relay = relay.clone();
    let handoff = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Sign in with passkey", Duration::from_secs(30)).await
    });
    eventually("handoff to be waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let handoff_id = relay.st().handoffs[&tab].id.clone();

    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "waiting": true } })).unwrap();
    eventually("tab to record deferred reattach", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
    })
    .await;

    // Simulate navigation onto a disallowed origin while detached.
    answers.lock().unwrap().queued.insert(tab, std::collections::VecDeque::from(["https://other.example/landed".to_string()]));
    relay.complete_handoff(tab, &handoff_id);
    let result = tokio::time::timeout(Duration::from_secs(5), handoff).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");
    eventually("off-list page to be blanked", || {
        seen.cdp("Page.navigate").iter().any(|c| c["params"]["params"]["url"] == "about:blank")
    })
    .await;
}

#[tokio::test]
async fn a_link_the_relay_closes_is_dropped_even_if_the_extension_never_answers() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let mut socket = pair_with_token(h.handle.port(), &h.paths, "profile-z").await;
    send(&mut socket, json!({ "method": "ready" })).await;
    eventually("the browser to connect", || relay.st().connected()).await;
    let link = relay.st().links[0].clone();
    // The socket is never read again, so the extension never answers the close.
    link.close(4002, "Extension websocket did not answer liveness probe");
    assert!(!link.connected(), "a closed link is not connected");
    eventually("the link to leave", || relay.st().links.is_empty()).await;
    assert_eq!(relay.extension_status()["connected"], false);
    drop(socket);
}

/// Chrome drops the debugger (another extension's frame in the page) and the extension attaches it again: the new
/// attachment has nothing enabled, so the relay tells the tab's listeners, and a running network capture ends with
/// that reason instead of staying active and seeing nothing.
#[tokio::test]
async fn a_renewed_debugger_ends_the_tabs_network_capture() {
    let (h, _seen, events) = connected("profile-renew-capture", 57).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let mut raw = browser.cdp(tab).await.unwrap().events();
    let driver = browser.tab_driver(tab).await.unwrap();
    let mut capture = driver.capture().network(browse_core::NetworkOptions { bodies: Some(false) }).await.unwrap();

    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "reattached": true } })).unwrap();
    let announced = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = raw.recv().await.unwrap();
            if event.method == browse_cdp::DEBUGGER_REATTACHED {
                return event;
            }
        }
    })
    .await
    .expect("the relay announces the reattach");
    assert!(announced.session_id.is_none());

    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match capture.recv().await {
                Some(browse_core::NetworkEvent::Closed(reason)) => return Some(reason),
                Some(_) => {}
                None => return None,
            }
        }
    })
    .await
    .expect("the capture ends");
    assert_eq!(ended, Some(browse_core::CloseReason::Reattached));
    eventually("the tab to be set up again", || relay.st().tabs.contains_key(&tab)).await;
}

/// A crashed page refuses commands, but once the user reloads it Chrome reports the recovery: the tab works again,
/// with a fresh driver instead of the one that stopped at the crash.
#[tokio::test]
async fn a_crashed_tab_works_again_after_the_user_reloads_it() {
    let (h, _seen, events) = connected("profile-crash-reload", 59).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let before = browser.tab_driver(tab).await.unwrap();
    let page = |method: &str| json!({ "method": "debugger.event", "params": { "tabId": tab, "method": method, "params": {} } });

    events.send(page("Inspector.targetCrashed")).unwrap();
    eventually("the tab to be marked crashed", || relay.st().tabs.get(&tab).is_some_and(|t| t.crashed)).await;
    let cdp = browser.cdp(tab).await.unwrap();
    let refused = cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap_err();
    assert!(refused.to_string().contains("Target crashed"), "{refused}");

    events.send(page("Inspector.targetReloadedAfterCrash")).unwrap();
    eventually("the tab to recover", || relay.st().tabs.get(&tab).is_some_and(|t| !t.crashed)).await;
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
    let after = browser.tab_driver(tab).await.unwrap();
    assert!(!Arc::ptr_eq(&before, &after), "the driver that stopped at the crash is replaced");
}

/// Chrome can keep the extension's attachment through a reattach (an "already attached" answer, a worker restart) and
/// doesn't announce the frames it already auto-attached there: the relay turns auto-attach off and on again, so
/// cross-origin iframes come back instead of going missing from snapshots.
#[tokio::test]
async fn a_reattach_asks_chrome_to_announce_its_frames_again() {
    let (h, seen, events) = connected("profile-renew-frames", 58).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let auto_attach = || seen.cdp("Target.setAutoAttach").iter().map(|c| c["params"]["params"]["autoAttach"].clone()).collect::<Vec<_>>();
    assert_eq!(auto_attach(), vec![json!(true)], "a fresh tab only turns auto-attach on");

    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "reattached": true } })).unwrap();
    eventually("the tab to be set up again", || auto_attach().len() == 3).await;
    assert_eq!(auto_attach(), vec![json!(true), json!(false), json!(true)]);
    assert!(relay.st().tabs.contains_key(&tab));
}

/// A tab another extension's frame blocks stays blocked while the frame is there, even when the browser answers a
/// command, and a command Chrome never answers then fails within seconds with the popup message instead of running
/// into a tool's deadline (snapshot's 10 s).
#[tokio::test]
async fn a_blocked_tab_that_stops_answering_fails_fast_with_the_popup_message() {
    let (h, _seen, events) = connected("profile-protected-hang", 760).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let page = |method: &str, params: Value| json!({ "method": "debugger.event", "params": { "tabId": tab, "method": method, "params": params } });
    events.send(page("Page.frameAttached", json!({ "frameId": "PM", "parentFrameId": "T760" }))).unwrap();
    events.send(page("Page.frameNavigated", json!({ "frame": { "id": "PM", "parentId": "T760", "url": "chrome-extension://manager/menu.html" } }))).unwrap();
    eventually("the tab to be marked blocked", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.protected_ui)).await;

    relay.debugger(tab, None, "Target.getTargetInfo", json!({}), None).await.unwrap();
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.protected_ui), "the frame is still there");

    let started = std::time::Instant::now();
    let error = tokio::time::timeout(Duration::from_secs(8), cdp.send("Hang.method", json!({}), None)).await.expect("fails on its own").unwrap_err();
    assert!(error.to_string().contains("Another extension's popup"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// Chrome detaches the debugger for another extension's popup and the probe after it is refused for that popup: the
/// tab stays, blocked, and is attached again by itself once the popup goes.
#[tokio::test]
async fn a_detach_blocked_by_another_extension_reattaches_once_the_popup_goes() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-detach-blocked", 770, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    {
        let mut answers = answers.lock().unwrap();
        answers.queued.entry(tab).or_default().push_back("!protected".into());
        answers.refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    }
    let enables = seen.cdp("Page.enable").len();
    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed" } })).unwrap();
    eventually("the tab to be marked blocked", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.protected_ui)).await;

    answers.lock().unwrap().refuse = None;
    eventually_within("the tab to be attached again", Duration::from_secs(5), || {
        seen.cdp("Page.enable").len() > enables && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.protected_ui)
    })
    .await;
    assert!(relay.st().tabs.contains_key(&tab), "the tab stays the agent's");
}

/// A handoff nobody waits on any more (its call is gone) still attaches again the tab Chrome detached during it.
#[tokio::test]
async fn finishing_an_orphaned_handoff_reattaches_the_tab() {
    let (h, seen, _events) = connected("profile-handoff-orphan", 780).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    {
        let mut st = relay.st();
        let target_id = st.tabs.get(&tab).unwrap().target_id.clone();
        if let Some(ext) = st.tabs.get_mut(&tab).and_then(|t| t.extension_mut()) {
            ext.debugger_detached = true;
        }
        let (done, waiting) = tokio::sync::oneshot::channel();
        drop(waiting);
        st.handoffs.insert(
            tab,
            crate::relay::Handoff { id: "orphan".into(), tab, target_id, message: "Sign in".into(), started_at: String::new(), pid: Some(1), done: Some(done), terminal: Arc::default() },
        );
    }
    let enables = seen.cdp("Page.enable").len();
    relay.finish_client_handoffs(1);
    eventually_within("the tab to be attached again", Duration::from_secs(5), || {
        seen.cdp("Page.enable").len() > enables && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached)
    })
    .await;
}

/// Background agent tabs enable `Emulation.setFocusEmulationEnabled(true)` during active calls (so Chromium
/// unthrottles rAF and keeps `document.visibilityState === "visible"` without stealing focus), re-assert it on
/// main-frame `Page.frameNavigated`, ignore legacy `tabs.active` events, and drop it when idle via `release_focus`.
#[tokio::test]
async fn background_agent_tab_enables_focus_emulation_during_calls_and_reasserts_on_navigation() {
    let (h, seen, events) = connected("profile-bg-focus", 790).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    // Idle tab does not enable focus emulation.
    relay.focus_for_call(tab).await;
    assert!(!relay.st().tabs[&tab].is_focused());
    assert!(
        !seen
            .cdp("Emulation.setFocusEmulationEnabled")
            .iter()
            .any(|c| c["params"]["params"]["enabled"] == json!(true)),
        "idle tab must not enable focus emulation before a call is active"
    );

    // An active call on a background tab enables focus emulation.
    browser.set_busy(tab, "work", true);
    relay.focus_for_call(tab).await;
    assert!(relay.st().tabs[&tab].is_focused());
    assert_eq!(
        seen.cdp("Emulation.setFocusEmulationEnabled").last().unwrap()["params"]["params"]["enabled"],
        json!(true)
    );

    // Legacy v0.4.0 `tabs.active(false)` events are accepted as a harmless no-op and never drop focus emulation.
    let before_legacy = seen.cdp("Emulation.setFocusEmulationEnabled").len();
    events.send(json!({ "method": "tabs.active", "params": { "tabId": tab, "active": false } })).unwrap();

    // Main-frame navigation (e.g. challenge self-reload) re-asserts focus emulation while the tab is focused.
    events
        .send(json!({
            "method": "debugger.event",
            "params": { "tabId": tab, "method": "Page.frameNavigated", "params": { "frame": { "id": "F1", "url": "https://example.com/" } } }
        }))
        .unwrap();
    eventually("background tab re-asserts focus after navigation", || {
        seen.cdp("Emulation.setFocusEmulationEnabled").len() > before_legacy
            && seen.cdp("Emulation.setFocusEmulationEnabled").last().is_some_and(|c| c["params"]["params"]["enabled"] == json!(true))
    })
    .await;
    assert!(relay.st().tabs[&tab].is_focused());

    // Dropping busy and releasing call focus disables focus emulation on a normal background tab.
    browser.set_busy(tab, "work", false);
    relay.release_focus(tab, false);
    assert!(!relay.st().tabs[&tab].is_focused());
    eventually("release_focus disables focus emulation after idle", || {
        seen.cdp("Emulation.setFocusEmulationEnabled")
            .last()
            .is_some_and(|c| c["params"]["params"]["enabled"] == json!(false))
    })
    .await;
}

/// `keepVisible: true` on an agent-owned background tab keeps focus emulation across normal idle `release_focus(..., false)`
/// and main-frame navigations, and only drops it when `release_focus(..., true)` (e.g. handoff) forces release.
#[tokio::test]
async fn keep_visible_agent_tab_retains_focus_emulation_until_forced_release() {
    let (h, seen, events) = connected("profile-keep-visible-focus", 795).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let opts = TabOptions { keep_visible: true, ..TabOptions::default() };
    let tab = browser.open_tab(Some("about:blank"), &opts).await.unwrap().tab;

    browser.set_busy(tab, "work", true);
    relay.focus_for_call(tab).await;
    assert!(relay.st().tabs[&tab].is_focused());
    assert_eq!(
        seen.cdp("Emulation.setFocusEmulationEnabled").last().unwrap()["params"]["params"]["enabled"],
        json!(true)
    );

    // Releasing normal call focus preserves focus emulation on a keepVisible agent tab.
    browser.set_busy(tab, "work", false);
    relay.release_focus(tab, false);
    assert!(relay.st().tabs[&tab].is_focused());

    // Navigating the main frame re-asserts focus emulation on the keepVisible background tab.
    let before = seen.cdp("Emulation.setFocusEmulationEnabled").len();
    events
        .send(json!({
            "method": "debugger.event",
            "params": { "tabId": tab, "method": "Page.frameNavigated", "params": { "frame": { "id": "F1", "url": "https://example.com/" } } }
        }))
        .unwrap();
    eventually("keepVisible re-asserts focus after navigation", || {
        seen.cdp("Emulation.setFocusEmulationEnabled").len() > before
            && seen.cdp("Emulation.setFocusEmulationEnabled").last().is_some_and(|c| c["params"]["params"]["enabled"] == json!(true))
    })
    .await;

    // Forced release (all = true, as used by handoff) drops focus emulation even on a keepVisible tab.
    relay.release_focus(tab, true);
    assert!(!relay.st().tabs[&tab].is_focused());
    eventually("forced release drops keepVisible focus emulation", || {
        seen.cdp("Emulation.setFocusEmulationEnabled")
            .last()
            .is_some_and(|c| c["params"]["params"]["enabled"] == json!(false))
    })
    .await;
}

/// A navigation focus re-assertion queued right before handoff disables focus must be serialized and discarded so
/// Chromium never ends up focused after handoff turns focus emulation off.
#[tokio::test]
async fn navigation_focus_reassertion_is_discarded_when_handoff_disables_focus() {
    let (h, seen, events) = connected("profile-nav-handoff-race", 796).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;

    browser.set_busy(tab, "work", true);
    relay.focus_for_call(tab).await;
    assert!(relay.st().tabs[&tab].is_focused());
    let before = seen.cdp("Emulation.setFocusEmulationEnabled").len();

    // Hold the tab's focus lock so the navigation re-assertion queues up before handoff runs.
    let focus_lock = relay.st().tabs[&tab].extension().unwrap().focus_lock.clone();
    let held = focus_lock.lock_owned().await;

    relay.debugger_event(
        tab,
        &json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "url": "https://example.com/reloaded" } }
        }),
    );

    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Complete check", Duration::from_secs(30)).await
    });
    eventually("handoff registered and cleared focus", || {
        relay.st().handoffs.contains_key(&tab) && !relay.st().tabs[&tab].is_focused()
    })
    .await;

    // Release the focus lock: both queued tasks run in serialized order; the stale re-assertion is discarded.
    drop(held);
    eventually("handoff disables focus emulation", || {
        seen.cdp("Emulation.setFocusEmulationEnabled").len() > before
            && seen.cdp("Emulation.setFocusEmulationEnabled").last().is_some_and(|c| c["params"]["params"]["enabled"] == json!(false))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after: Vec<Value> = seen
        .cdp("Emulation.setFocusEmulationEnabled")
        .into_iter()
        .skip(before)
        .map(|c| c["params"]["params"]["enabled"].clone())
        .collect();
    assert_eq!(after, vec![json!(false)], "stale navigation focus re-assertion must not fire after handoff");

    let handoff_id = relay.st().handoffs[&tab].id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");
}

/// Firefox can announce a popup without an opener twice: once when it opens, and again once the relay subscribes to it
/// while attaching. The second announcement is the same tab, so it is adopted once, under one id.
#[tokio::test]
async fn a_popup_announced_twice_is_adopted_once() {
    use self::drivers_tests::{FakeBrowser, register};

    let h = harness().await;
    let relay = h.handle.relay.clone();
    let fake = FakeBrowser::new();
    register(&relay, &fake).await;
    let info = h.handle.browser().open_tab(Some("https://example.com/"), &TabOptions::default()).await.unwrap();
    let opener = fake.opened()[0].clone();
    let popup = fake.popup(&opener);
    fake.announce(&popup, &opener);
    let watched = relay.clone();
    eventually("the popup to be adopted", || watched.st().tabs.values().any(|t| t.opener == Some(info.tab))).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let adopted: Vec<i64> = relay.st().tabs.values().filter(|t| t.target_id == popup).map(|t| t.id).collect();
    assert_eq!(adopted.len(), 1, "one tab, one id: {adopted:?}");
    fake.announce(&popup, &opener);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(relay.st().tabs.values().filter(|t| t.target_id == popup).count(), 1, "a registered tab isn't adopted again");
}
