//! Per-tab domain allowlists: navigation checks, and `tabs restrict` (Labs), which narrows the allowlist of a tab that
//! is already open, a lent one included.

use super::*;

#[tokio::test]
async fn navigation_respects_the_tab_allowlist() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-e").await;
    let (seen, events) = fake_extension(socket, 9);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("the browser", || relay.st().connected()).await;
    let browser = h.handle.browser();
    let strict = TabOptions { allowed_origins: Some(vec!["Example.com".into()]), ..TabOptions::default() };
    let refused = browser.open_tab(Some("https://evil.test/"), &strict).await.unwrap_err();
    assert!(refused.to_string().contains("allowlist"), "{refused}");
    assert!(seen.commands("tabs.create").is_empty());
    let tab = browser.open_tab(None, &strict).await.unwrap();
    assert_eq!(tab.options.allowed_origins, Some(vec!["example.com".to_string()]), "the allowlist is normalized");
    let cdp = browser.cdp(tab.tab).await.unwrap();
    let error = cdp.send("Page.navigate", json!({ "url": "http://10.0.0.1/" }), None).await.unwrap_err();
    assert!(matches!(error, CdpError::Protocol(m) if m.contains("allowlist")));
    events.send(json!({ "method": "debugger.event", "params": { "tabId": 9, "method": "Page.frameNavigated", "params": { "frame": { "id": "T9", "url": "https://evil.test/" } } } })).unwrap();
    eventually("the tab to be sent back", || seen.cdp("Page.navigate").iter().any(|c| c["params"]["params"]["url"] == "about:blank")).await;
    assert!(relay.st().tabs[&9].warnings[0].contains("Domain allowlist"), "the tab carries the news to its next call");
}

#[tokio::test]
async fn a_lent_tab_can_be_narrowed_never_widened_and_drops_the_list_when_released() {
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(700, std::iter::repeat_n("https://example.com/form".to_string(), 50).collect());
    let (h, _seen, events) = connected_with_urls("profile-restrict", 700, urls).await;
    let relay = h.handle.relay.clone();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 700 } })).unwrap();
    eventually("the lent tab", || relay.st().tabs.contains_key(&700)).await;
    let restrict = |origins: Value| tool(&relay, "tabs", json!({ "action": "restrict", "tab": 700, "allowedOrigins": origins }));
    let allowed = || relay.st().tabs.get(&700).and_then(|t| t.options.allowed_origins.clone());

    let off = restrict(json!(["example.com"])).await;
    assert!(off.is_error && tool_text(&off).contains("Narrow an open tab's sites"), "{}", tool_text(&off));
    assert_eq!(allowed(), None);
    let unknown = || tool(&relay, "tabs", json!({ "action": "shrink", "tab": 700 }));
    assert!(tool_text(&unknown().await).ends_with("use list, new or close"), "the action stays hidden while the lab is off");

    events.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": { "restrictTabs": "on" }, "idleMinutes": 10 } })).unwrap();
    eventually("the lab", || relay.st().default_link().is_some_and(|l| l.lab_enabled("restrictTabs"))).await;
    assert!(tool_text(&unknown().await).ends_with("use list, new, close or restrict"));

    let away = restrict(json!(["github.com"])).await;
    assert!(away.is_error && tool_text(&away).contains("current page is outside"), "{}", tool_text(&away));
    assert_eq!(allowed(), None, "a refused list isn't set");

    let first = restrict(json!(["example.com", "github.com"])).await;
    assert!(!first.is_error, "{}", tool_text(&first));
    assert_eq!(text(&serde_json::to_value(&first).unwrap())["allowedOrigins"], json!(["example.com", "github.com"]));

    let wider = restrict(json!(["example.com", "evil.com"])).await;
    assert!(wider.is_error && tool_text(&wider).contains("evil.com"), "{}", tool_text(&wider));
    assert_eq!(allowed(), Some(vec!["example.com".to_string(), "github.com".to_string()]));

    let narrower = restrict(json!(["example.com"])).await;
    assert!(!narrower.is_error, "{}", tool_text(&narrower));
    let options = relay.st().tabs.get(&700).unwrap().options.clone();
    assert!(relay.navigation_refusal(&options, Some(700), "navigate", "https://github.com/").await.is_some(), "navigation follows the narrower list");
    assert!(relay.navigation_refusal(&options, Some(700), "navigate", "https://example.com/next").await.is_none());

    let released = text(&serde_json::to_value(tool(&relay, "tabs", json!({ "action": "close", "tab": 700 })).await).unwrap());
    assert_eq!(released["released"], json!([700]), "{released}");
    eventually("the release", || !relay.st().tabs.contains_key(&700)).await;
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 700 } })).unwrap();
    eventually("the tab lent again", || relay.st().tabs.contains_key(&700)).await;
    assert_eq!(allowed(), None, "lending the tab again starts without the list");
}

#[tokio::test]
async fn a_narrowed_lent_tab_keeps_its_list_across_a_relay_restart() {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-lent-restrict-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, "profile-lent-restrict").await;
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(710, std::iter::repeat_n("https://example.com/form".to_string(), 20).collect());
    let (_seen, events) = fake_extension_with_urls(socket, 710, urls);
    events.send(json!({ "method": "ready" })).unwrap();
    events.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": { "restrictTabs": "on" }, "idleMinutes": 10 } })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 710 } })).unwrap();
    let relay = first.handle.relay.clone();
    eventually("the lent tab and the lab", || relay.st().tabs.contains_key(&710) && relay.st().default_link().is_some_and(|l| l.lab_enabled("restrictTabs"))).await;
    let narrowed = tool(&relay, "tabs", json!({ "action": "restrict", "tab": 710, "allowedOrigins": ["example.com"] })).await;
    assert!(!narrowed.is_error, "{}", tool_text(&narrowed));
    relay.persist_now();
    first.handle.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::mem::forget(first);

    let second = harness_at(paths.clone()).await;
    let socket = pair_with_token(second.handle.port(), &paths, "profile-lent-restrict").await;
    let (_seen, events) = fake_extension(socket, 710);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 710 } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = second.handle.relay.clone();
    eventually("the lent tab to come back", || relay.st().tabs.contains_key(&710)).await;
    let st = relay.st();
    let entry = st.tabs.get(&710).unwrap();
    assert_eq!(entry.owner, crate::relay::Owner::User, "still the user's tab");
    assert_eq!(entry.options.allowed_origins, Some(vec!["example.com".to_string()]), "the narrowed list comes back");
}
