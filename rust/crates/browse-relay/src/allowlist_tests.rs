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

async fn tab_to_restrict(urls: &TargetUrls) -> (Harness, Arc<Seen>, mpsc::UnboundedSender<Value>) {
    urls.lock().unwrap().queued.entry(720).or_default().push_front("https://example.com/form".into());
    let capabilities = ["tab-release", "tab-windows", "keep-open", "tab-pages"];
    let (h, seen, events) = connected_with_urls_and_capabilities("profile-restrict-url", 720, urls.clone(), &capabilities).await;
    let relay = h.handle.relay.clone();
    events.send(json!({ "method": "settings", "params": { "labs": { "restrictTabs": "on" } } })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 720 } })).unwrap();
    eventually("the lent tab and the lab", || relay.st().tabs.contains_key(&720) && relay.st().default_link().is_some_and(|l| l.lab_enabled("restrictTabs"))).await;
    assert_eq!(relay.st().tabs[&720].url, "https://example.com/form");
    (h, seen, events)
}

async fn restrict_to_example(h: &Harness) -> browse_core::ToolOutput {
    tool(&h.handle.relay, "tabs", json!({ "action": "restrict", "tab": 720, "allowedOrigins": ["example.com"] })).await
}

#[tokio::test]
async fn restrict_needs_a_fresh_url_when_the_debugger_fails_or_returns_an_empty_url() {
    let urls = TargetUrls::default();
    let (h, seen, events) = tab_to_restrict(&urls).await;
    let relay = &h.handle.relay;
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 721 } })).unwrap();
    eventually("another lent tab", || relay.st().tabs.contains_key(&721)).await;
    let lookups = seen.cdp("Target.getTargetInfo").len();
    for (answer, pages) in [("!error", json!({})), ("", json!({ "720": { "url": "" } }))] {
        urls.lock().unwrap().pages = Some(pages);
        urls.lock().unwrap().queued.insert(720, VecDeque::from([answer.to_string()]));
        let result = restrict_to_example(&h).await;
        assert!(result.is_error && tool_text(&result).contains("could not verify"), "{}", tool_text(&result));
        assert_eq!(relay.st().tabs[&720].options.allowed_origins, None);
        assert_eq!(relay.st().tabs[&720].url, "https://example.com/form");
    }
    assert_eq!(seen.commands("tabs.pages").len(), 2);
    assert_eq!(seen.cdp("Target.getTargetInfo").len(), lookups + 2, "only the requested tab is queried");

    // The fake debugger now answers about:blank, which is a verifiable page.
    let blank = restrict_to_example(&h).await;
    assert!(!blank.is_error, "{}", tool_text(&blank));
    assert_eq!(relay.st().tabs[&720].url, "about:blank");
}

#[tokio::test]
async fn restrict_requires_a_nonempty_url_from_the_direct_driver() {
    let h = harness().await;
    let relay = &h.handle.relay;
    let fake = drivers_tests::FakeBrowser::new();
    drivers_tests::register(relay, &fake).await;
    let info = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap();
    let target = relay.st().tabs[&info.tab].target_id.clone();
    // Direct drivers have no extension Lab switch. Exercise the lookup used after that gate.
    let fresh = || crate::tools::fresh_tab_page(relay, info.tab, true, &target);
    fake.set_page_reply(&target, Some(""));
    assert_eq!(fresh().await, None);
    fake.set_page_reply(&target, Some("https://example.com/now"));
    assert_eq!(fresh().await, Some(("https://example.com/now".into(), Some("Fake title".into()))));
    fake.set_page_reply(&target, None);
    assert_eq!(fresh().await, None);
    assert_eq!(relay.st().tabs[&info.tab].url, info.url, "the lookup alone must not update the cache");
}

#[tokio::test]
async fn restrict_refuses_a_reply_for_another_target_without_falling_back() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = tab_to_restrict(&urls).await;
    urls.lock().unwrap().target_prefix = Some("other-".into());
    let result = restrict_to_example(&h).await;
    assert!(result.is_error && tool_text(&result).contains("could not verify"), "{}", tool_text(&result));
    assert!(seen.commands("tabs.pages").is_empty());
    assert_eq!(h.handle.relay.st().tabs[&720].options.allowed_origins, None);
}

#[tokio::test]
async fn restrict_checks_the_browser_tab_list_when_the_debugger_is_detached() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = tab_to_restrict(&urls).await;
    let relay = &h.handle.relay;
    urls.lock().unwrap().queued.insert(720, VecDeque::from(["!error".into(), "!error".into()]));
    urls.lock().unwrap().pages = Some(json!({ "720": { "url": "https://evil.test/" } }));
    let outside = restrict_to_example(&h).await;
    assert!(outside.is_error && tool_text(&outside).contains("current page is outside"), "{}", tool_text(&outside));
    assert_eq!(relay.st().tabs[&720].options.allowed_origins, None);
    assert_eq!(relay.st().tabs[&720].url, "https://evil.test/");

    urls.lock().unwrap().pages = None;
    let inside = restrict_to_example(&h).await;
    assert!(!inside.is_error, "{}", tool_text(&inside));
    assert_eq!(relay.st().tabs[&720].options.allowed_origins, Some(vec!["example.com".to_string()]));
    assert_eq!(relay.st().tabs[&720].url, "https://example.com/now/720");
    assert_eq!(seen.commands("tabs.pages").len(), 2);
}

#[tokio::test]
async fn restrict_does_not_overwrite_a_navigation_with_an_older_debugger_reply() {
    let urls = TargetUrls::default();
    let (h, _seen, events) = tab_to_restrict(&urls).await;
    let relay = &h.handle.relay;
    // On the second pass the tab leaves evil.test and returns there during the lookup.
    for round_trip in [false, true] {
        let release = Arc::new(Notify::new());
        {
            let mut answers = urls.lock().unwrap();
            answers.queued.insert(720, VecDeque::from(["!hold:https://example.com/form".into()]));
            answers.held.insert(720, release.clone());
        }
        let navigate = async {
            eventually("the held URL lookup", || !urls.lock().unwrap().held.contains_key(&720)).await;
            let commit = |url: &str| {
                events.send(json!({ "method": "debugger.event", "params": { "tabId": 720, "method": "Page.frameNavigated", "params": { "frame": { "id": "T720", "url": url } } } })).unwrap();
            };
            if round_trip {
                commit("https://example.com/form");
                eventually("the intermediate page", || relay.st().tabs[&720].url == "https://example.com/form").await;
            }
            commit("https://evil.test/");
            eventually("the outside page", || relay.st().tabs[&720].url == "https://evil.test/").await;
            release.notify_one();
        };
        let (result, ()) = tokio::join!(restrict_to_example(&h), navigate);
        assert!(result.is_error && tool_text(&result).contains("changed while browse checked"), "{}", tool_text(&result));
        assert_eq!(relay.st().tabs[&720].url, "https://evil.test/");
        assert_eq!(relay.st().tabs[&720].options.allowed_origins, None);
    }
}

#[tokio::test]
async fn restrict_rejects_a_reply_after_the_tab_reconnects_or_is_lent_again() {
    for reconnect in [true, false] {
        let urls = TargetUrls::default();
        let (h, seen, _events) = tab_to_restrict(&urls).await;
        let relay = &h.handle.relay;
        let state = relay.st().tabs[&720].state.clone();
        urls.lock().unwrap().queued.insert(720, VecDeque::from(["https://example.com/old".into(), "https://example.com/form".into()]));
        reject_stale_reply(&h, &seen, async {
            if reconnect {
                let link = relay.st().links[0].clone();
                relay.link_closed(&link, "test");
                let socket = pair_with_token(h.handle.port(), &h.paths, "profile-restrict-url").await;
                let (_, events) = fake_extension_with_urls(socket, 720, urls.clone());
                events.send(json!({ "method": "debugger.attached", "params": { "tabId": 720 } })).unwrap();
                events.send(json!({ "method": "ready" })).unwrap();
                eventually("the restored tab", || relay.st().tabs.contains_key(&720)).await;
            } else {
                relay.close_or_release(720).await.unwrap();
                relay.toolbar_clicked(720, false).await;
            }
            let st = relay.st();
            let entry = &st.tabs[&720];
            assert_eq!(Arc::ptr_eq(&entry.state, &state), reconnect);
            assert_eq!(entry.target_id, "T720");
            assert_eq!(entry.nav_seq, 0);
            assert_eq!(entry.extension().unwrap().reattach_epoch, 0);
        }).await;
    }
}

/// Pause the tool after it sends the lookup. The fake extension answers in order, so by the ping reply
/// the URL is waiting in the tool's oneshot and disconnecting can't cancel it.
async fn reject_stale_reply(h: &Harness, seen: &Seen, change: impl Future<Output = ()>) {
    let relay = &h.handle.relay;
    let link = relay.st().links[0].clone();
    let lookups = seen.cdp("Target.getTargetInfo").len();
    let tabs = crate::tools().into_iter().find(|t| t.spec().name == "tabs").unwrap();
    let ctx = ToolContext { browser: Arc::new(h.handle.browser()), file_roots: Vec::new() };
    let args = json!({ "action": "restrict", "tab": 720, "allowedOrigins": ["example.com"] });
    let mut pending = std::pin::pin!(crate::serve::RELAY.scope(relay.clone(), tabs.call(ctx, args)));
    assert!(pending.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())).is_pending());
    link.call("ping", Value::Null, None).await.unwrap();
    assert_eq!(seen.cdp("Target.getTargetInfo").len(), lookups + 1);
    change.await;
    let error = pending.await.expect_err("the old reply must be rejected");
    assert!(error.to_string().contains("changed while browse checked"), "{error}");
    assert_eq!(relay.st().tabs[&720].options.allowed_origins, None);
    assert_eq!(relay.st().tabs[&720].url, "https://example.com/form");
}

#[tokio::test]
async fn restrict_rejects_a_round_trip_seen_only_by_detached_tab_refreshes() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = tab_to_restrict(&urls).await;
    let relay = &h.handle.relay;
    urls.lock().unwrap().queued.insert(720, VecDeque::from(["https://example.com/old".into(), "!error".into(), "!error".into()]));
    reject_stale_reply(&h, &seen, async {
        for url in ["https://evil.test/", "https://example.com/form"] {
            urls.lock().unwrap().pages = Some(json!({ "720": { "url": url } }));
            let list = tool(relay, "tabs", json!({ "action": "list" })).await;
            assert!(!list.is_error, "{}", tool_text(&list));
            assert_eq!(relay.st().tabs[&720].url, url);
        }
    }).await;
}

#[tokio::test]
async fn a_navigation_that_detaches_the_debugger_counts_even_at_the_same_url() {
    let (h, _seen, _events) = tab_to_restrict(&TargetUrls::default()).await;
    let relay = &h.handle.relay;
    for expected in 1..=2 {
        let url = "https://blocked.example/page";
        assert!(relay.debugger(720, None, "Page.navigate", json!({ "url": url }), None).await.is_err());
        assert_eq!(relay.st().tabs[&720].url, url);
        assert_eq!(relay.st().tabs[&720].nav_seq, expected);
    }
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
