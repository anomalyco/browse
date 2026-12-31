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
async fn empty_or_blank_allowed_origins_are_rejected_and_persisted_empty_fails_closed() {
    for raw in [vec![], vec![", ".to_string()], vec!["  ".to_string(), " , ".to_string()]] {
        let opts = TabOptions { allowed_origins: Some(raw.clone()), ..TabOptions::default() };
        let err = crate::Relay::normalize_options(&opts).unwrap_err().to_string();
        assert!(err.contains("allowedOrigins"), "{raw:?}: {err}");
    }
    let unset = crate::Relay::normalize_options(&TabOptions::default()).unwrap();
    assert_eq!(unset.allowed_origins, None);

    // A persisted empty or unparseable allowlist must refuse every http(s) origin instead of becoming unrestricted.
    for raw in [vec![], vec!["example.com/not-an-origin".to_string()]] {
        let opts = TabOptions { allowed_origins: Some(raw.clone()), ..TabOptions::default() };
        let parsed = crate::observe::rules(&opts).expect("present allowlist must stay enforced");
        assert!(parsed.is_empty(), "{raw:?}");
        assert!(!crate::observe::url_allowed(&opts, "https://example.com/"), "{raw:?}");
        assert!(crate::observe::url_allowed(&opts, "about:blank"), "{raw:?}");
        let wider = crate::domain::parse_origin_patterns(&["example.com".to_string()]).unwrap();
        let err = crate::domain::check_narrower(Some(&parsed), &wider).unwrap_err();
        assert!(err.contains("(none)"), "{raw:?}: {err}");
    }
}

#[tokio::test]
async fn tabs_new_existing_chosen_id_rejects_empty_allowed_origins_without_mutating_keep_open() {
    let (h, _seen, _events) = connected("profile-chosen-empty-allowlist", 620).await;
    let relay = h.handle.relay.clone();
    let created = tool(&relay, "tabs", json!({ "action": "new", "id": "work" })).await;
    assert!(!created.is_error, "{}", tool_text(&created));
    let tab = text(&serde_json::to_value(&created).unwrap())["tab"].as_i64().unwrap();
    assert!(!relay.st().tabs[&tab].options.keep_open);

    for raw in [json!([]), json!([", "])] {
        let refused = tool(&relay, "tabs", json!({ "action": "new", "id": "work", "allowedOrigins": raw, "keepOpen": true })).await;
        assert!(refused.is_error, "{raw}: expected rejection, got {}", tool_text(&refused));
        assert!(tool_text(&refused).contains("allowedOrigins"), "{raw}: {}", tool_text(&refused));
        assert!(!relay.st().tabs[&tab].options.keep_open, "{raw}: keepOpen must not be mutated on invalid allowedOrigins");
    }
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
    let target = relay.st().tabs[&info.tab].target_id().to_string();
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
        let (state, old_epoch) = {
            let st = relay.st();
            let entry = &st.tabs[&720];
            (entry.state.clone(), entry.attachment_epoch)
        };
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
                relay.toolbar_clicked(720).await;
            }
            let st = relay.st();
            let entry = &st.tabs[&720];
            assert_eq!(Arc::ptr_eq(&entry.state, &state), reconnect);
            assert_eq!(entry.target_id(), "T720");
            assert_eq!(entry.nav_seq, 0);
            assert_ne!(entry.attachment_epoch, old_epoch);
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
    let mut pending = std::pin::pin!(tabs.call(ctx, args));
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

/// Narrows lent tab 710 to example.com, restarts the relay, and reconnects an extension answering from `urls`.
async fn restart_with_a_narrowed_lent_tab(profile: &str, urls: TargetUrls) -> (Harness, Arc<Seen>) {
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-{profile}-{}", browse_core::rand::random_hex(6))));
    let first = harness_at(paths.clone()).await;
    let socket = pair_with_token(first.handle.port(), &paths, profile).await;
    let first_urls = TargetUrls::default();
    first_urls.lock().unwrap().queued.insert(710, std::iter::repeat_n("https://example.com/form".to_string(), 20).collect());
    let (_seen, events) = fake_extension_with_urls(socket, 710, first_urls);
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
    let socket = pair_with_token(second.handle.port(), &paths, profile).await;
    let (seen, events) = fake_extension_with_urls(socket, 710, urls);
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 710 } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = second.handle.relay.clone();
    eventually("the lent tab to come back", || relay.st().tabs.contains_key(&710)).await;
    (second, seen)
}

#[tokio::test]
async fn a_narrowed_lent_tab_keeps_its_list_across_a_relay_restart() {
    let (h, seen) = restart_with_a_narrowed_lent_tab("profile-lent-restrict", TargetUrls::default()).await;
    let st = h.handle.relay.st();
    let entry = st.tabs.get(&710).unwrap();
    assert_eq!(entry.owner, crate::relay::Owner::User, "still the user's tab");
    assert_eq!(entry.options.allowed_origins, Some(vec!["example.com".to_string()]), "the narrowed list comes back");
    drop(st);
    eventually("the main frame lookup", || !seen.cdp("Page.getFrameTree").is_empty()).await;
}

/// Issue #960, after a relay restart: the page a prerender swapped into the narrowed tab is judged when the tab is
/// taken over, though it is the user's tab and nothing on it moves.
#[tokio::test]
async fn a_narrowed_lent_tab_on_a_prerendered_page_is_blanked_after_a_relay_restart() {
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(710, VecDeque::from(["https://example.com/form".to_string()]));
    urls.lock().unwrap().frame_trees.insert(710, json!({ "frameTree": { "frame": { "id": "PRERENDERED", "url": "http://localhost:9001/target" } } }));
    let (h, seen) = restart_with_a_narrowed_lent_tab("profile-lent-prerender", urls).await;
    let relay = &h.handle.relay;
    eventually("the tab to be sent back", || seen.cdp("Page.navigate").iter().any(|c| c["params"]["tabId"] == 710 && c["params"]["params"]["url"] == "about:blank")).await;
    let st = relay.st();
    assert_eq!(st.tabs[&710].main_frame.as_deref(), Some("PRERENDERED"));
    assert_eq!(st.tabs[&710].owner, crate::relay::Owner::User);
    assert!(st.tabs[&710].warnings.iter().any(|w| w.contains("Domain allowlist")));
}

/// Issue #960: Chrome swaps a page prerendered before the tab was lent into it without a `Page.frameNavigated`; only
/// later events name its new main frame. browse asks for the frame tree then, and judges that page like any other.
#[tokio::test]
async fn a_prerendered_page_swapped_into_a_narrowed_tab_is_checked() {
    let urls = TargetUrls::default();
    let (h, seen, events) = tab_to_restrict(&urls).await;
    let relay = &h.handle.relay;
    urls.lock().unwrap().queued.insert(720, VecDeque::from(["https://example.com/form".to_string()]));
    let narrowed = restrict_to_example(&h).await;
    assert!(!narrowed.is_error, "{}", tool_text(&narrowed));
    let tree = |main: &str, url: &str| json!({ "frameTree": { "frame": { "id": main, "url": url }, "childFrames": [{ "frame": { "id": "AD", "parentId": main, "url": "https://example.com/ad" } }] } });
    let event = |frame: &str| json!({ "method": "debugger.event", "params": { "tabId": 720, "method": "Page.lifecycleEvent", "params": { "frameId": frame, "name": "load" } } });
    let lookups = || seen.cdp("Page.getFrameTree").len();

    // An iframe that was there before the tab was lent: one lookup, and the same main frame is left alone.
    urls.lock().unwrap().frame_trees.insert(720, tree("T720", "https://example.com/form"));
    events.send(event("AD")).unwrap();
    eventually("the frame tree", || lookups() == 1 && relay.st().tabs[&720].extension().is_some_and(|e| !e.frame_lookup)).await;
    events.send(event("AD")).unwrap();
    events.send(event("T720")).unwrap();

    urls.lock().unwrap().frame_trees.insert(720, tree("PRERENDERED", "http://localhost:9001/target"));
    events.send(event("PRERENDERED")).unwrap();
    eventually("the tab to be sent back", || seen.cdp("Page.navigate").iter().any(|c| c["params"]["params"]["url"] == "about:blank")).await;
    assert_eq!(lookups(), 2, "known frames don't ask again");
    assert_eq!(relay.st().tabs[&720].main_frame.as_deref(), Some("PRERENDERED"));
    assert!(relay.st().tabs[&720].warnings.iter().any(|w| w.contains("Domain allowlist")));
}

/// A popup attaches before its first navigation commits and reports no URL yet: that is nothing to check, so it stays
/// open and the first document that really commits decides. Once one did, a later disallowed navigation blanks it
/// rather than closing it (cli/src/session-manager/navigation-guard.ts).
#[tokio::test]
async fn a_popup_without_a_committed_document_stays_open() {
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(101, VecDeque::from(["".to_string(), "".to_string()]));
    let (h, seen, events) = connected_with_urls("profile-popup-blank", 100, urls).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let options = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };
    let opener = browser.open_tab(None, &options).await.unwrap().tab;
    events.send(json!({ "method": "tabs.opened", "params": { "tabId": 101, "openerTabId": opener } })).unwrap();
    eventually("the popup to attach", || seen.commands("debugger.attach").iter().any(|c| c["params"]["tabId"] == 101)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(relay.st().tabs.contains_key(&101), "a popup whose first document hasn't committed is not closed");
    assert!(seen.commands("tabs.remove").iter().all(|c| c["params"]["tabId"] != 101));
    let asked = |see: &Seen| see.cdp("Target.getTargetInfo").iter().filter(|c| c["params"]["tabId"] == 101).count();
    assert!(asked(&seen) >= 2, "the attach URL is asked again now that the tab's events are routed");
    events.send(json!({ "method": "debugger.event", "params": { "tabId": 101, "method": "Page.frameNavigated", "params": { "frame": { "id": "T101", "url": "https://example.com/shop" } } } })).unwrap();
    eventually("the committed url", || relay.st().tabs.get(&101).is_some_and(|t| t.url == "https://example.com/shop")).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(relay.st().tabs.contains_key(&101), "an allowed first document keeps the popup open");
    events.send(json!({ "method": "debugger.event", "params": { "tabId": 101, "method": "Page.frameNavigated", "params": { "frame": { "id": "T101", "url": "https://evil.test/" } } } })).unwrap();
    eventually("the popup to be blanked", || seen.cdp("Page.navigate").iter().any(|c| c["params"]["tabId"] == 101 && c["params"]["params"]["url"] == "about:blank")).await;
    assert!(relay.st().tabs.contains_key(&101), "a popup that already committed is blanked, not closed");
    assert!(seen.commands("tabs.remove").iter().all(|c| c["params"]["tabId"] != 101));
}

/// Once a popup's first document commits, the allowlist decides it as before: a disallowed one closes the popup.
#[tokio::test]
async fn a_popups_first_document_must_be_allowed() {
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(106, VecDeque::from(["".to_string()]));
    let (h, seen, events) = connected_with_urls("profile-popup-refused", 105, urls).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let options = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };
    let opener = browser.open_tab(None, &options).await.unwrap().tab;
    events.send(json!({ "method": "tabs.opened", "params": { "tabId": 106, "openerTabId": opener } })).unwrap();
    eventually("the popup to attach", || relay.st().tabs.contains_key(&106)).await;
    events.send(json!({ "method": "debugger.event", "params": { "tabId": 106, "method": "Page.frameNavigated", "params": { "frame": { "id": "T106", "url": "https://evil.test/" } } } })).unwrap();
    eventually("the popup to close", || seen.commands("tabs.remove").iter().any(|c| c["params"]["tabId"] == 106)).await;
    eventually("the popup to leave the tabs list", || !relay.st().tabs.contains_key(&106)).await;
    assert!(relay.st().tabs[&opener].warnings.iter().any(|w| w.contains("Domain allowlist")), "a closed popup's news goes to its opener");
}

/// A disallowed commit in the gap between setup_tab's snapshot and the tab being in st.tabs never reaches
/// observe_navigation: asking Target.getTargetInfo again after the attach catches it.
#[tokio::test]
async fn a_commit_before_the_popup_is_routed_still_closes_it() {
    let urls = TargetUrls::default();
    urls.lock().unwrap().queued.insert(111, VecDeque::from(["".to_string(), "https://evil.test/".to_string()]));
    let (h, seen, events) = connected_with_urls("profile-popup-gap", 110, urls).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let options = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };
    let opener = browser.open_tab(None, &options).await.unwrap().tab;
    events.send(json!({ "method": "tabs.opened", "params": { "tabId": 111, "openerTabId": opener } })).unwrap();
    eventually("the popup to close", || seen.commands("tabs.remove").iter().any(|c| c["params"]["tabId"] == 111)).await;
    eventually("the popup to leave the tabs list", || !relay.st().tabs.contains_key(&111)).await;
    assert!(relay.st().tabs[&opener].warnings.iter().any(|w| w.contains("Domain allowlist")), "a closed popup's news goes to its opener");
}

/// A `Page.getFrameTree` lookup (or its fenced remediation) from a superseded link must not warn, blank, or close the
/// successor link's tab sharing the same relay tab id.
#[tokio::test]
async fn a_stale_frame_lookup_does_not_touch_a_successor_links_tab() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let profile = "profile-stale-frame";
    let mut socket1 = pair_with_token(h.handle.port(), &h.paths, profile).await;
    send(&mut socket1, json!({ "method": "ready" })).await;
    eventually("first link", || relay.st().connected()).await;
    let link1 = relay.st().links[0].clone();

    let options = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };
    let (tab, epoch1) = {
        use crate::relay::{TabInit, TabKey};
        let mut st = relay.st();
        let tab = st.relay_tab_id(&link1.key, 730);
        let epoch = st.next_epoch();
        let mut init = TabInit::test_extension("T730-old", epoch);
        init.url = "https://example.com/".into();
        init.options = options.clone();
        init.fresh_popup = true;
        st.tabs.publish(TabKey { id: tab, link_key: link1.key.clone(), target_id: "T730-old".into(), chosen: None }, init);
        st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap().frame_lookup = true;
        (tab, epoch)
    };
    relay.look_up_main_frame(&link1, tab, 730, epoch1, Some("https://evil.test/".into()));
    let stale_req_id = loop {
        let msg = next(&mut socket1).await;
        if msg["method"] == "debugger.sendCommand" && msg["params"]["method"] == "Page.getFrameTree" {
            break msg["id"].as_u64().unwrap();
        }
    };

    // Same-link reattach/eviction advances attachment_epoch: the in-flight lookup and a new stale-epoch lookup must
    // not mutate, warn, blank, or close the replacement attachment, nor clear its own in-flight `frame_lookup`.
    let epoch2 = {
        let mut st = relay.st();
        let next_epoch = st.next_epoch();
        let entry = st.tabs.get_mut(&tab).unwrap();
        entry.attachment_epoch = next_epoch;
        entry.extension_mut().unwrap().frame_lookup = true;
        next_epoch
    };
    link1.handle_response(&json!({
        "id": stale_req_id,
        "result": { "frameTree": { "frame": { "id": "PRERENDERED", "url": "https://evil.test/" } } },
    }));
    relay.look_up_main_frame(&link1, tab, 730, epoch1, Some("https://evil.test/".into()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let st = relay.st();
        let entry = st.tabs.get(&tab).expect("same-link replacement stays open");
        assert!(entry.warnings.is_empty(), "stale-epoch lookup must not warn same-link replacement");
        assert!(!st.tabs.is_closing(tab) && entry.fresh_popup, "stale-epoch lookup must not close or clear fresh_popup");
        assert_eq!(entry.main_frame.as_deref(), Some("T730-old"));
        assert!(entry.extension().unwrap().frame_lookup, "stale-epoch lookup must not clear replacement frame_lookup");
    }

    relay.look_up_main_frame(&link1, tab, 730, epoch2, Some("https://evil.test/".into()));
    let req_id = loop {
        let msg = next(&mut socket1).await;
        assert_ne!(msg["method"], "tabs.remove", "stale-epoch lookup must not remove same-link replacement");
        if msg["method"] == "debugger.sendCommand" {
            let cdp = msg["params"]["method"].as_str().unwrap_or("");
            assert!(cdp != "Page.stopLoading" && cdp != "Page.navigate", "stale-epoch lookup must not blank same-link replacement");
            if cdp == "Page.getFrameTree" {
                break msg["id"].as_u64().unwrap();
            }
        }
    };

    // Detach link1 without rejecting its pending RPC yet so a late Ok reply arrives after link2 owns tab 730.
    let detached = {
        let mut st = relay.st();
        crate::tabs::detach_link_locked(&mut st, &link1).expect("link1 active")
    };
    let socket2 = pair_with_token(h.handle.port(), &h.paths, profile).await;
    let (seen2, events2) = fake_extension(socket2, 730);
    events2.send(json!({ "method": "ready" })).unwrap();
    eventually("second link", || relay.st().links.iter().any(|l| !Arc::ptr_eq(l, &link1) && l.connected())).await;
    let opened = h.handle.browser().open_tab(None, &options).await.unwrap();
    assert_eq!(opened.tab, tab);
    let opened_epoch = {
        let mut st = relay.st();
        let entry = st.tabs.get_mut(&tab).unwrap();
        entry.fresh_popup = true;
        entry.attachment_epoch
    };

    link1.handle_response(&json!({
        "id": req_id,
        "result": { "frameTree": { "frame": { "id": "PRERENDERED", "url": "https://evil.test/" } } },
    }));
    relay.look_up_main_frame(&link1, tab, 730, opened_epoch, Some("https://evil.test/".into()));
    relay.spawn_allowlist_remediation(tab, "https://evil.test/", false, Some((link1.clone(), 730, opened_epoch)));
    relay.spawn_allowlist_remediation(tab, "https://evil.test/", true, Some((link1.clone(), 730, opened_epoch)));
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(seen2.cdp("Page.stopLoading").is_empty(), "stale lookup must not stop successor tab");
    assert!(seen2.cdp("Page.navigate").is_empty(), "stale lookup must not blank successor tab");
    assert!(seen2.commands("tabs.remove").is_empty(), "stale lookup must not close successor tab");
    {
        let st = relay.st();
        let entry = st.tabs.get(&tab).expect("successor tab stays open");
        assert!(entry.warnings.is_empty(), "stale lookup must not warn successor tab");
        assert!(!st.tabs.is_closing(tab), "stale lookup must not mark successor tab closing");
        assert!(entry.fresh_popup, "stale lookup must not clear successor fresh_popup");
        assert_ne!(entry.main_frame.as_deref(), Some("PRERENDERED"));
    }
    relay.finish_link_closed(&link1, detached, "Extension replaced");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fenced_allowlist_remediation_never_blanks_or_removes_a_replacement_attachment() {
    use crate::link::{CloseCause, RpcError};
    use crate::relay::{AttachEvent, BlockCause, ExtAttribution, TabInit, TabKey};

    type Gate = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);
    #[derive(Default)]
    struct Gates {
        stop: Option<Gate>,
        remove: Option<Gate>,
    }

    let h = harness().await;
    let relay = h.handle.relay.clone();
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-fenced-remediation").await;
    let (mut sink, mut stream) = socket.split();
    let (replies, mut replies_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(message) = replies_rx.recv().await {
            if sink.send(Message::Text(message.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    let seen = Arc::new(Seen::default());
    let gates = Arc::new(Mutex::new(Gates::default()));
    let (record, gates_rx, reply_tx) = (seen.clone(), gates.clone(), replies.clone());
    tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else { continue };
            let command: Value = serde_json::from_str(&text).unwrap();
            record.0.lock().unwrap().push(command.clone());
            let Some(id) = command["id"].as_u64() else { continue };
            let params = &command["params"];
            let result = match command["method"].as_str().unwrap_or("") {
                "tabs.create" => json!({ "tabId": 810, "windowId": 1310, "rule": "last-focused" }),
                "tabs.remove" => {
                    let gate = gates_rx.lock().unwrap().remove.take();
                    if let Some((entered, release)) = gate {
                        let tx = reply_tx.clone();
                        tokio::spawn(async move {
                            let _ = entered.send(());
                            let _ = release.await;
                            let _ = tx.send(json!({ "id": id, "result": {} }));
                        });
                        continue;
                    }
                    json!({})
                }
                "debugger.sendCommand" => match params["method"].as_str().unwrap_or("") {
                    "Target.getTargetInfo" => {
                        let tab = params["tabId"].as_i64().unwrap();
                        json!({ "targetInfo": { "targetId": format!("T{tab}"), "type": "page", "url": "about:blank", "title": "", "attached": true } })
                    }
                    "Page.stopLoading" => {
                        let gate = gates_rx.lock().unwrap().stop.take();
                        if let Some((entered, release)) = gate {
                            let tx = reply_tx.clone();
                            tokio::spawn(async move {
                                let _ = entered.send(());
                                let _ = release.await;
                                let _ = tx.send(json!({ "id": id, "result": {} }));
                            });
                            continue;
                        }
                        json!({})
                    }
                    _ => json!({}),
                },
                _ => json!({}),
            };
            let _ = reply_tx.send(json!({ "id": id, "result": result }));
        }
    });
    replies.send(json!({ "method": "ready" })).unwrap();
    eventually("the browser to connect", || relay.st().connected()).await;

    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let (link, local) = relay.st().browser_tab(tab).unwrap();

    let replace = |target_id: &str, block: bool| {
        let mut st = relay.st();
        let next = st.next_epoch();
        let link_key = st.tabs[&tab].link_key().to_string();
        st.tabs.publish(TabKey { id: tab, link_key, target_id: target_id.into(), chosen: None }, TabInit::test_extension(target_id, next));
        if block {
            st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap().apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Explicit("replacement".into()) }));
        }
        next
    };

    // 1. Same-link/local replacement before blanking: neither stopLoading nor navigate is enqueued, and
    //    `debugger_on_fenced` rejects the stale epoch instead of snapshotting the replacement's.
    let stale = relay.st().tabs[&tab].attachment_epoch;
    let epoch = replace("T-before-blank", false);
    relay.remediate_allowlist_fenced(&link, tab, local, stale, false).await;
    let err = relay.debugger_on_fenced(&link, tab, local, Some(stale), None, "Page.stopLoading", json!({}), None).await.unwrap_err();
    assert!(matches!(err, RpcError::Closed { cause: CloseCause::TargetClosed, interrupted: false, .. }), "{err:?}");
    link.call("ping", Value::Null, None).await.unwrap();
    assert!(seen.cdp("Page.stopLoading").is_empty());
    assert!(seen.cdp("Page.navigate").is_empty());

    // 2. Replacement while `Page.stopLoading` is in flight: the stale `Ok` reply must not clear the replacement's
    //    block, and `Page.navigate(about:blank)` must not be enqueued.
    let (stop_entered_tx, stop_entered_rx) = tokio::sync::oneshot::channel();
    let (stop_release_tx, stop_release_rx) = tokio::sync::oneshot::channel();
    gates.lock().unwrap().stop = Some((stop_entered_tx, stop_release_rx));
    let (r, l) = (relay.clone(), link.clone());
    let blanking = tokio::spawn(async move { r.remediate_allowlist_fenced(&l, tab, local, epoch, false).await });
    stop_entered_rx.await.unwrap();
    let epoch = replace("T-mid-blank", true);
    let _ = stop_release_tx.send(());
    blanking.await.unwrap();
    link.call("ping", Value::Null, None).await.unwrap();
    assert_eq!(seen.cdp("Page.stopLoading").len(), 1);
    assert!(seen.cdp("Page.navigate").is_empty(), "replacement must not be navigated to about:blank");
    {
        let st = relay.st();
        let attach = &st.tabs[&tab].extension().unwrap().attach;
        assert!(attach.is_protected_ui(), "stale stopLoading reply must not clear replacement block");
        assert_eq!(attach.blocking_ext_id(), Some("replacement"));
    }

    // 3. Same-link/local replacement before popup removal: `tabs.remove` is not enqueued and `closing` stays false.
    let stale_popup = epoch;
    let epoch = replace("T-before-remove", false);
    relay.remediate_allowlist_fenced(&link, tab, local, stale_popup, true).await;
    link.call("ping", Value::Null, None).await.unwrap();
    assert!(seen.commands("tabs.remove").is_empty());
    assert!(!relay.st().tabs.is_closing(tab));

    // 4. Replacement while `tabs.remove` is in flight: the stale reply must not remove the replacement tab.
    let (remove_entered_tx, remove_entered_rx) = tokio::sync::oneshot::channel();
    let (remove_release_tx, remove_release_rx) = tokio::sync::oneshot::channel();
    gates.lock().unwrap().remove = Some((remove_entered_tx, remove_release_rx));
    let (r, l) = (relay.clone(), link.clone());
    let closing = tokio::spawn(async move { r.remediate_allowlist_fenced(&l, tab, local, epoch, true).await });
    remove_entered_rx.await.unwrap();
    assert!(relay.st().tabs.is_closing(tab));
    let _ = replace("T-mid-remove", false);
    let _ = remove_release_tx.send(());
    closing.await.unwrap();
    {
        let st = relay.st();
        let entry = st.tabs.get(&tab).expect("stale tabs.remove reply must not drop replacement");
        assert_eq!(entry.target_id(), "T-mid-remove");
        assert!(!st.tabs.is_closing(tab));
    }

    // 5. Replacement committed while holding `State` as remediation contends for it: neither blanking nor popup
    //    removal can enqueue against the superseded epoch.
    for popup in [false, true] {
        let stale = relay.st().tabs[&tab].attachment_epoch;
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let r_lock = relay.clone();
        let holder = std::thread::spawn(move || {
            let mut st = r_lock.st();
            let _ = locked_tx.send(());
            go_rx.recv().unwrap();
            let next = st.next_epoch();
            let link_key = st.tabs[&tab].link_key().to_string();
            let target_id = format!("T-contended-{popup}");
            st.tabs.publish(TabKey { id: tab, link_key, target_id: target_id.clone(), chosen: None }, TabInit::test_extension(&target_id, next));
        });
        locked_rx.await.unwrap();
        let (r, l) = (relay.clone(), link.clone());
        let task = tokio::spawn(async move { r.remediate_allowlist_fenced(&l, tab, local, stale, popup).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        go_tx.send(()).unwrap();
        holder.join().unwrap();
        task.await.unwrap();
        link.call("ping", Value::Null, None).await.unwrap();
    }
    assert_eq!(seen.cdp("Page.stopLoading").len(), 1);
    assert!(seen.cdp("Page.navigate").is_empty());
    assert_eq!(seen.commands("tabs.remove").len(), 1);
    assert!(!relay.st().tabs.is_closing(tab));

    // 6. Matching epoch still blanks and closes the tab normally.
    let current = relay.st().tabs[&tab].attachment_epoch;
    relay.remediate_allowlist_fenced(&link, tab, local, current, false).await;
    assert_eq!(seen.cdp("Page.stopLoading").len(), 2);
    assert_eq!(seen.cdp("Page.navigate").len(), 1);
    assert_eq!(seen.cdp("Page.navigate")[0]["params"]["params"]["url"], "about:blank");
    relay.remediate_allowlist_fenced(&link, tab, local, current, true).await;
    assert_eq!(seen.commands("tabs.remove").len(), 2);
    assert!(!relay.st().tabs.contains_key(&tab));
}

#[tokio::test]
async fn policy_check_navigation_enforces_away_allowlist_and_fails_closed_when_gone() {
    use browse_core::{TabPolicy, TabState};
    use crate::browser::RelayTabPolicy;
    use crate::relay::{KnownOwner, Owner};

    let (h, _seen, _events) = connected("profile-policy-away", 800).await;
    let relay = h.handle.relay.clone();
    let strict = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };

    {
        let mut st = relay.st();
        assert!(st.tabs.insert_reconnect(
            "T-rec".into(),
            KnownOwner {
                tab: 851,
                owner: Owner::Relay,
                browser: "profile-policy-away".into(),
                options: strict.clone(),
                opener: None,
                state: Arc::new(TabState::default()),
                created_at: String::new(),
                chosen: None,
            },
        ));
        assert!(st.tabs.insert_restorable(crate::registry::PersistedTab {
            tab: 852,
            local_tab: Some(852),
            target_id: "T-rest".into(),
            browser_key: "profile-policy-away".into(),
            opener: None,
            options: strict.clone(),
            created_at: String::new(),
            chosen: None,
            lent: false,
        }));
    }

    for tab in [851, 852] {
        let policy = RelayTabPolicy { relay: relay.clone(), tab };
        assert!(policy.check_navigation("https://example.com/ok").await.is_ok(), "tab {tab} allows listed origin");
        let err = policy.check_navigation("https://evil.test/").await.unwrap_err();
        assert!(err.contains("allowlist"), "tab {tab} must enforce allowlist while away: {err}");
    }

    // A gone tab and an unknown tab both fail closed instead of defaulting to an empty allowlist.
    let live = h.handle.browser().open_tab(None, &strict).await.unwrap().tab;
    relay.remove_tab(live, crate::tabs::Release { gone: true, ..Default::default() }, "target-closed");
    assert!(relay.st().tabs.gone_tab(live).is_some());
    let browser = h.handle.browser();
    for tab in [live, 9999] {
        let policy = RelayTabPolicy { relay: relay.clone(), tab };
        assert!(policy.is_read_only(), "tab {tab} must fail closed as read-only");
        let input_err = policy.check_input("click").unwrap_err();
        assert!(input_err.contains("is closed"), "tab {tab} policy input must fail closed: {input_err}");
        assert!(browser.read_only(tab).await, "browser.read_only({tab}) must fail closed");
        let browser_err = browser.check_input(tab, "click").await.unwrap_err();
        assert!(browser_err.contains("is closed"), "browser.check_input({tab}) must fail closed: {browser_err}");
        let err = policy.check_navigation("https://example.com/").await.unwrap_err();
        assert!(err.contains("is closed"), "tab {tab} must fail closed: {err}");
    }
}
