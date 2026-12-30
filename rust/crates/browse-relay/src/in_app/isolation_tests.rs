//! Who sees what: pane tabs don't exist for anyone else, names don't collide, and new tabs go where they should.

use browse_cdp::{Cdp, CdpError};

use super::testing::*;
use crate::browser::unknown_tab_error;
use crate::relay::{DIRECT_TAB_BASE, IN_APP_UNAVAILABLE};

const UNUSED: i64 = DIRECT_TAB_BASE + 1;
const PAGE: &str = "https://example.com/";
const FILE: &str = "file:///tmp/page.html";
const HINT: &str = " Or pass browser: \"in-app\" to open without your external browser's logins.";

struct Scene {
    rig: Rig,
    host: Host,
    a: Client,
    b: Client,
    outsiders: Vec<Client>,
    chrome: String,
}

/// Panes a and b beside a connected Chrome, and everyone who may not see a's tabs.
async fn scene() -> Scene {
    let rig = Rig::new().await;
    let (chrome, _) = rig.chrome("profile-1").await;
    let host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let outsiders = vec![rig.client("b"), rig.client("tui"), rig.other("claude-code", Some("a")), rig.nobody()];
    Scene { a: rig.client("a"), b: rig.client("b"), rig, host, outsiders, chrome }
}

fn probes(handoff: &str) -> Vec<(&'static str, &'static str, Value)> {
    vec![
        ("snapshot", "tab", json!({})),
        ("click", "tab", json!({ "x": 5, "y": 5 })),
        ("scroll", "tab", json!({ "deltaY": 100 })),
        ("pdf", "tab", json!({ "path": "x.pdf" })),
        ("navigate", "tab", json!({ "url": PAGE })),
        ("tabs", "tab", json!({ "action": "close" })),
        ("tabs", "tab", json!({ "action": "close", "idleMinutes": 0 })),
        ("tabs", "tab", json!({ "action": "restrict", "allowedOrigins": ["example.com"] })),
        ("tabs", "windowOf", json!({ "action": "new" })),
        ("tabs", "windowOf", json!({ "action": "new", "id": "beside" })),
        ("handoff", "tab", json!({ "action": "cancel" })),
        ("handoff", "tab", json!({ "action": "cancel", "handoffId": handoff })),
        ("handoff", "tab", json!({ "message": "Hi" })),
        ("demonstrate", "tab", json!({ "message": "Hi" })),
        ("execute", "tab", json!({ "code": "return 1" })),
    ]
}

fn masked(text: &str, tab: i64) -> String {
    text.replace(&tab.to_string(), "N")
}

fn with(args: &Value, key: &str, tab: i64) -> Value {
    let mut args = args.clone();
    args[key] = tab.into();
    args
}

/// Every way `client` can name `tab`, and what each answers with the id masked.
async fn answers(client: &Client, tab: i64, handoff: &str) -> Vec<String> {
    let probes = probes(handoff);
    let mut out = Vec::new();
    for (tool, key, args) in &probes {
        let got = client.post(tool, with(args, key, tab)).await;
        out.push(format!("{tool} {args}: {} {}", got.failed, masked(&got.text, tab)));
    }
    let inner: Vec<Value> = probes.iter().filter(|p| p.0 != "execute").map(|(tool, key, args)| json!([tool, with(args, key, tab)])).collect();
    let code = format!(
        "const out = []; for (const [t, a] of {}) try {{ out.push(JSON.stringify(await browse[t](a))) }} \
         catch (e) {{ out.push(String(e.message || e)) }} return JSON.stringify(out)",
        Value::Array(inner)
    );
    let got = client.post("execute", json!({ "code": code })).await;
    assert!(!got.failed && got.text.contains("isn't a browse tab"), "{}", got.text);
    out.push(masked(&got.text, tab));

    let (status, body) = client.http("POST", "/tabs/show", Some(json!({ "tab": tab }))).await;
    out.push(format!("{status} {}", masked(&body.to_string(), tab)));

    let view = client.view();
    view.set_busy(tab, "foreign", true);
    view.set_busy(tab, "mine", false);
    let err = |r: anyhow::Result<()>| r.unwrap_err().to_string();
    let direct = [
        format!("{:?}", (view.read_only(tab).await, view.connected_locally(tab).await, view.human_input(tab).await, view.lab_enabled(tab, "pdf").await)),
        err(view.tab_driver(tab).await.map(drop)),
        err(view.state(tab).await.map(drop)),
        err(view.close_tab(tab).await),
        err(view.bring_to_front(tab).await),
        err(view.handoff(tab, "Hi").await.map(drop)),
        view.check_input(tab, "scroll").await.unwrap_err(),
    ];
    out.extend(direct.iter().map(|d| masked(d, tab)));
    out
}

#[tokio::test]
async fn foreign_tabs_look_exactly_like_unused_ids() {
    let Scene { rig, host, a, outsiders, .. } = scene().await;
    let live = a.open(json!({ "group": "g" })).await;
    let gone = a.open(json!({ "group": "g" })).await;
    a.ok("tabs", json!({ "action": "close", "tab": gone })).await;
    let waiting = a.open(json!({ "group": "g" })).await;
    let handoff = a.handoff(waiting).await;
    a.view().set_busy(live, "mine", true);
    rig.relay.st().table_of_mut(live).get_mut(&live).unwrap().add_warning("private news".into());
    let before = host.calls("cdp.send").len();

    for outsider in &outsiders {
        let expected = answers(outsider, UNUSED, &handoff).await;
        assert!(expected[2].ends_with("Tab N is closed"), "{}", expected[2]);
        for tab in [live, gone, waiting] {
            let got = answers(outsider, tab, &handoff).await;
            for (got, expected) in got.iter().zip(&expected) {
                assert_eq!(got, expected);
            }
        }
        assert_eq!(outsider.post("tabs", json!({ "action": "close", "group": "g" })).await.ok(), json!({ "closed": [] }));
        assert_eq!(outsider.post("tabs", json!({})).await.ok()["tabs"], json!([]));
        let status = outsider.status().await;
        assert_eq!(status["targets"], json!([]));
        assert!(!outsider.post("status", json!({})).await.text.contains(&live.to_string()));
    }
    assert_eq!(host.calls("cdp.send").len(), before, "nothing reached the host");
    let st = rig.relay.st();
    let entry = st.table_of(live).get(&live).unwrap();
    assert_eq!(entry.busy_keys.iter().collect::<Vec<_>>(), ["mine"]);
    assert_eq!(entry.warnings, ["private news"]);
    assert!(st.table_of(waiting).has_handoff(waiting));
}

#[tokio::test]
async fn outsiders_neither_take_warnings_nor_hold_user_waits() {
    let Scene { rig, a, outsiders, host: _host, .. } = scene().await;
    let tab = a.open(json!({ "id": "mine" })).await;
    rig.stall("demonstrate");
    for outsider in &outsiders {
        let held = outsider.spawn("demonstrate", json!({ "tab": tab, "message": "Hi" }));
        eventually("the stalled call", || !rig.relay.st().calls.running.is_empty()).await;
        sleep(Duration::from_millis(10)).await;
        assert!(rig.relay.st().calls.user_waits.is_empty());
        assert!(!rig.relay.st().tab_user_wait_busy(tab));
        a.handoff(tab).await;
        a.ok("handoff", json!({ "tab": "mine", "action": "cancel" })).await;
        held.abort();
        let _ = held.await;
        eventually("the call to end", || rig.relay.st().calls.running.is_empty()).await;
    }
    // The owner's own wait is held.
    let held = a.spawn("demonstrate", json!({ "tab": tab, "message": "Hi" }));
    eventually("the owner's wait", || rig.relay.st().tab_user_wait_busy(tab)).await;
    assert!(a.err("handoff", json!({ "tab": "mine", "message": "Hi" })).await.contains("is busy"));
    held.abort();

    rig.relay.st().table_of_mut(tab).get_mut(&tab).unwrap().add_warning("private news".into());
    for outsider in &outsiders {
        assert!(!outsider.post("execute", json!({ "code": format!("try {{ await browse.eval({{ tab: {tab}, expression: '1' }}) }} catch {{}} return 1") })).await.text.contains("private news"));
    }
    assert!(a.call("handoff", json!({ "tab": tab, "action": "cancel" })).await.text.contains("Warning: private news"));
}

#[tokio::test]
async fn shared_machinery_never_sees_panes() {
    let Scene { rig, a, b, host: _host, .. } = scene().await;
    let shared = rig.nobody().open(json!({ "group": "g", "id": "outer" })).await;
    let tab = a.open(json!({ "group": "g", "url": "https://bank.com/", "id": "inner" })).await;
    let other = b.open(json!({ "group": "g", "url": PAGE })).await;
    let twin = a.open(json!({ "group": "g", "url": PAGE })).await;
    let third = a.open(json!({ "url": "https://other.test/" })).await;

    // Cookie scoping stays within one table.
    let cdp = rig.handle.browser().cdp(shared).await.unwrap();
    assert_eq!(cdp.send("Network.getCookies", json!({}), None).await.unwrap()["cookies"], json!([]));
    let cookies = async |tab| rig.raw_cdp(tab).send("Network.getCookies", json!({}), None).await.unwrap()["cookies"].clone();
    assert_eq!(cookies(other).await, json!([{ "domain": "example.com" }]));
    assert_eq!(cookies(twin).await, json!([{ "domain": "example.com" }, { "domain": "bank.com" }]));
    assert_eq!(cookies(third).await, json!([]));
    assert!(matches!(rig.raw_cdp(tab).send("Browser.close", json!({}), None).await, Err(CdpError::Protocol(_))));

    rig.relay.persist_now();
    let saved = std::fs::read_to_string(rig.paths.tab_registry(0)).unwrap();
    assert!(saved.contains("outer") && !saved.contains("inner") && !saved.contains(&tab.to_string()), "{saved}");

    for name in ["in-app".to_string(), "driver:in-app".into(), format!("driver:in-app:{}", rig.pane("a").unwrap())] {
        assert_eq!(rig.http("POST", "/drivers/disconnect", Some(json!({ "browser": name }))).await.1, json!({ "disconnected": false }));
    }
    for i in 0..crate::drivers::MAX_DRIVERS {
        rig.relay.register_driver(FakeBrowser::new(), format!("driver:fake:{i}"), format!("Fake {i}"), None, None, true).await.unwrap();
    }
    assert!(rig.relay.register_driver(FakeBrowser::new(), "driver:fake:x".into(), "Fake".into(), None, None, true).await.is_err());
    assert!(rig.has(tab));
}

// ---- Labs ----

/// Runs `test` again in a process whose relay has these labs on; true inside that process.
fn with_labs(test: &str) -> bool {
    if crate::settings::labs_override().contains(&"pdf") {
        return true;
    }
    let name = format!("in_app::isolation_tests::{test}");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &name, "--test-threads", "1"])
        .env("OPENCODE_BROWSER_LABS", "pdf,restrictTabs")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}{}", String::from_utf8_lossy(&out.stderr));
    false
}

#[test]
fn labs_from_the_environment_reach_pane_tabs_and_reveal_nothing() {
    if !with_labs("labs_from_the_environment_reach_pane_tabs_and_reveal_nothing") {
        return;
    }
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let Scene { rig: _rig, host, a, outsiders, .. } = scene().await;
        let tab = a.open(json!({ "url": PAGE })).await;
        assert_eq!(a.ok("pdf", json!({ "tab": tab })).await, "printed");

        let narrowed = a.ok("tabs", json!({ "action": "restrict", "tab": tab, "allowedOrigins": ["example.com"] })).await;
        assert_eq!(narrowed["allowedOrigins"], json!(["example.com"]));
        for url in [FILE, "artifact://report"] {
            assert!(a.err("navigate", json!({ "tab": tab, "url": url })).await.contains("URLs are not allowed for this tab"));
            assert!(a.err("tabs", new_tab(json!({ "url": url, "allowedOrigins": ["example.com"] }))).await.contains("URLs are not allowed for this tab"));
        }
        assert_eq!(host.open_targets(), 1);

        let asked = |id: i64| [("pdf", json!({ "tab": id })), ("tabs", json!({ "action": "restrict", "tab": id, "allowedOrigins": ["example.com"] }))];
        for outsider in &outsiders {
            assert!(outsider.view().lab_enabled(tab, "pdf").await && outsider.view().lab_enabled(UNUSED, "pdf").await);
            for ((tool, args), (_, baseline)) in asked(tab).into_iter().zip(asked(UNUSED)) {
                let got = outsider.post(tool, args).await.err();
                assert_eq!(got, unknown_tab_error(tab).to_string());
                assert_eq!(masked(&got, tab), masked(&outsider.post(tool, baseline).await.err(), UNUSED));
            }
        }
    });
}

#[tokio::test]
async fn an_extensions_labs_dont_reach_pane_tabs() {
    let Scene { rig, a, b, host: _host, .. } = scene().await;
    let link = rig.relay.st().links[0].clone();
    rig.relay.apply_extension_settings(&link, &json!({ "labs": { "pdf": "on", "restrictTabs": "on" } }));
    let shared = a.open(json!({ "browser": link.id })).await;
    let tab = a.open(json!({ "url": PAGE })).await;
    assert!(a.view().lab_enabled(shared, "pdf").await && !a.view().lab_enabled(tab, "pdf").await);
    assert_eq!(a.err("pdf", json!({ "tab": tab })).await, "pdf is off");
    assert!(a.err("tabs", json!({ "action": "restrict", "tab": tab, "allowedOrigins": ["example.com"] })).await.contains("Labs feature"));
    assert_eq!(b.err("pdf", json!({ "tab": tab })).await, "pdf is off");
}

// ---- Names ----

#[tokio::test]
async fn each_pane_has_its_own_chosen_ids() {
    let Scene { rig, a, b, chrome, host: _host, .. } = scene().await;
    let (mine, theirs) = (a.open(json!({ "id": "work" })).await, b.open(json!({ "id": "work" })).await);
    assert_ne!(mine, theirs);
    assert_eq!(a.view().resolve_tab(&json!("work")).unwrap(), mine);
    assert_eq!(b.view().resolve_tab(&json!("work")).unwrap(), theirs);
    assert!(rig.nobody().view().resolve_tab(&json!("work")).is_err());
    let reused = a.ok("tabs", new_tab(json!({ "id": "work" }))).await;
    assert_eq!((&reused["tab"], &reused["existed"]), (&json!(mine), &json!(true)));

    let shared = a.open(json!({ "id": "work", "browser": chrome })).await;
    let both = |tab: i64| format!("Both in-app (tab {tab}) and {chrome} (tab {shared}) are named `work`; pass the numeric tab id.");
    assert_eq!(a.err("snapshot", json!({ "tab": "work" })).await, both(mine));
    assert_eq!(a.err("handoff", json!({ "tab": "work", "action": "cancel" })).await, both(mine));
    assert_eq!(b.err("tabs", new_tab(json!({ "id": "work" }))).await, both(theirs));
    assert_eq!(rig.client("tui").view().resolve_tab(&json!("work")).unwrap(), shared);

    b.ok("tabs", json!({ "action": "close", "tab": theirs })).await;
    let reused = b.ok("tabs", new_tab(json!({ "id": "work" }))).await;
    assert_eq!((&reused["tab"], &reused["existed"]), (&json!(shared), &json!(true)), "a shared tab is reused even where in-app is the default");
    let kept = b.open(json!({ "id": "kept" })).await;
    let script = "return (await browse.handoff({ tab: 'kept', action: 'cancel' })).tab";
    assert!(b.post("execute", json!({ "code": script })).await.text.contains(&kept.to_string()));
}

#[tokio::test]
async fn no_external_browser_answers_to_in_app() {
    let paths = fresh_paths();
    let saved = json!({ "driver:fake:1": { "id": "in-app", "name": "In-App" }, "profile-1": { "id": "in-app", "name": "Test Chrome" } });
    crate::paths::write_private_json(&paths.browsers(), &saved).unwrap();
    crate::paths::write_private_json(&paths.relay_config(), &json!({ "preferredBrowser": "in-app" })).unwrap();
    let rig = Rig::at(paths).await;
    assert_eq!(rig.relay.st().preferred_browser, None, "a hand-edited preference is ignored");
    let mut ids: Vec<String> = rig.relay.st().known.values().map(|k| k.id.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["in-app-2", "in-app-3"]);
    let offline = rig.nobody().err("tabs", new_tab(json!({ "browser": "in-app" }))).await;
    assert_eq!(offline, IN_APP_UNAVAILABLE);
    let named = rig.nobody().err("tabs", new_tab(json!({ "browser": ids[0] }))).await;
    assert!(named.contains(&ids[0]) && named != IN_APP_UNAVAILABLE, "{named}");

    let entry = rig.relay.register_driver(FakeBrowser::new(), "driver:fake:1".into(), "In-App".into(), None, None, true).await.unwrap();
    assert_eq!(entry.id, "in-app-2");
    let (chrome, _) = rig.chrome("profile-1").await;
    assert_eq!(chrome, "in-app-3");
    assert_eq!(rig.client("tui").err("tabs", new_tab(json!({ "browser": "In-App" }))).await, IN_APP_UNAVAILABLE);
    assert_eq!(rig.nobody().ok("tabs", json!({ "browser": "in-app" })).await["tabs"], json!([]));

    let (status, body) = rig.http("POST", "/config", Some(json!({ "preferredBrowser": "in-app" }))).await;
    assert_eq!((status, &body["error"]), (400, &json!(crate::config::IN_APP_NOT_PREFERRED)));
    for key in ["driver:in-app", "driver:in-app:3", "driver:ffext:x"] {
        let (status, body) = rig.http("POST", "/drivers/connect", Some(json!({ "protocol": "webdriver-bidi", "url": "ws://127.0.0.1:9", "key": key }))).await;
        assert_eq!(status, 400);
        assert!(body["error"].as_str().unwrap().contains("reserved"), "{body}");
    }
}

// ---- Routing and status ----

fn desktop(rig: &Rig, session: &str) -> Client {
    rig.client(session).with(browse_core::CLIENT_HEADER, "opencode-desktop")
}

fn defaults(status: &Value) -> Vec<(String, bool)> {
    status["browsers"].as_array().unwrap().iter().map(|b| (b["id"].as_str().unwrap().to_string(), b["default"].as_bool().unwrap())).collect()
}

fn hosted(tab: i64) -> bool {
    TabOwner::of(tab).is_pane()
}

#[tokio::test]
async fn status_shows_a_session_its_own_pane_only() {
    let rig = Rig::new().await;
    let _host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let tab = rig.client("a").open(json!({ "id": "work", "url": PAGE })).await;
    let status = desktop(&rig, "a").status().await;
    assert_eq!((&status["connected"], &status["browserConnected"], &status["activeTargets"]), (&json!(false), &json!(true), &json!(1)));
    assert!(status.get("nextStep").is_none());
    assert_eq!(status["browsers"], json!([{
        "id": "in-app", "name": "OpenCode Desktop (in-app)", "driver": "cdp-in-app", "protocol": "cdp-in-app", "transport": "in-app",
        "endpoint": format!("ws://127.0.0.1:{}/in-app", rig.relay.port), "local": true, "key": "driver:in-app",
        "connected": true, "default": true, "version": "2.0", "tabs": 1,
    }]));
    let target = &status["targets"][0];
    assert_eq!((&target["tab"], &target["id"], &target["browser"]), (&json!(tab), &json!("work"), &json!("in-app")));

    assert_eq!(desktop(&rig, "b").status().await["targets"], json!([]));
    let plain = rig.http("GET", "/extension/status", None).await.1;
    assert_eq!((&plain["browsers"], &plain["targets"]), (&json!([]), &json!([])));
    let headerless = rig.nobody().with(browse_core::SESSION_HEADER, "a");
    for stranger in [headerless, desktop(&rig, "tui"), desktop(&rig, "a").with(browse_core::SESSION_HEADER, "bad id"), rig.other("claude-code", Some("a")), rig.other("opencoder", Some("a"))] {
        assert_eq!(stranger.status().await, plain);
    }
    let tool = rig.client("a").post("status", json!({})).await.ok();
    assert_eq!(tool["extension"]["browsers"][0]["id"], "in-app");
    assert_eq!(tool["tabs"][0]["tab"], tab);
}

#[tokio::test]
async fn the_hosts_preference_decides_where_tabs_open() {
    let Scene { rig, host, a, chrome, .. } = scene().await;
    rig.relay.set_preferred_browser(Some(chrome.clone())).unwrap();
    assert_eq!(defaults(&desktop(&rig, "a").status().await), [(chrome.clone(), false), ("in-app".into(), true)]);
    assert!(hosted(a.open(json!({})).await), "in-app beats the relay's preference");
    assert!(!hosted(a.open(json!({ "browser": chrome })).await));

    host.sync(false, json!({ "a": "a", "b": "b" })).await;
    assert_eq!(defaults(&desktop(&rig, "a").status().await), [(chrome, true), ("in-app".into(), false)]);
    assert!(!hosted(a.open(json!({})).await));
    assert!(!hosted(a.open(json!({ "id": "fresh" })).await));
    assert!(hosted(a.open(json!({ "browser": "in-app" })).await));
    let local = a.ok("navigate", json!({ "url": FILE })).await["tab"].as_i64().unwrap();
    assert!(hosted(local), "local pages open in-app");
    assert!(!hosted(rig.client("tui").open(json!({})).await));
}

#[tokio::test(start_paused = true)]
async fn an_offline_paired_browser_is_not_silently_replaced() {
    let rig = Rig::new().await;
    let host = rig.host_with(hello_with(json!({ "a": "a" }), "preferInApp", json!(false))).await;
    let a = rig.client("a");
    assert!(hosted(a.open(json!({})).await), "with no other browser at all");
    assert!(rig.relay.pane_default_for(&who("a")));

    crate::pairing::issue_browser_token(&rig.paths, "profile-1", None, None).unwrap();
    rig.relay.set_age_for_test(Duration::from_secs(600));
    assert!(!rig.relay.pane_default_for(&who("a")));
    assert_eq!(defaults(&a.view().status()), [("in-app".to_string(), false)]);
    for (tool, args) in [("tabs", new_tab(json!({}))), ("tabs", new_tab(json!({ "id": "x" }))), ("navigate", json!({ "url": PAGE }))] {
        let refused = a.err(tool, args).await;
        assert!(refused.starts_with("The paired browser isn't connected") && refused.ends_with(HINT), "{refused}");
    }
    rig.relay.set_preferred_browser(Some("elsewhere".into())).unwrap();
    let refused = a.err("tabs", new_tab(json!({}))).await;
    assert!(refused.starts_with("Preferred browser") && refused.ends_with(HINT), "{refused}");
    assert!(!a.err("tabs", new_tab(json!({ "browser": "elsewhere" }))).await.ends_with(HINT));
    assert_eq!(host.calls("tabs.open").len(), 1);
}

// ---- Local schemes ----

#[tokio::test]
async fn local_pages_open_in_app_and_nowhere_else() {
    let rig = Rig::new().await;
    let external = FakeBrowser::new();
    let entry = register(&rig.relay, &external).await;
    let host = rig.host(json!({ "a": "a" })).await;
    let a = rig.client("a");
    let shared = a.open(json!({ "browser": "firefox" })).await;
    let inner = rig.relay.st().pane_entry(&who("a")).unwrap();
    let outer = a.view().tab_driver(shared).await.unwrap();
    let tab = a.open(json!({})).await;
    let driver = a.view().tab_driver(tab).await.unwrap();

    for (scheme, url) in [("file", FILE), ("artifact", "artifact://report")] {
        // Routing, the direct driver's own check, and later navigation in the tab.
        assert!(hosted(a.ok("navigate", json!({ "url": url })).await["tab"].as_i64().unwrap()));
        let made = rig.relay.create_tab_direct(inner.clone(), Some(url), &TabOptions::default(), None, None).await.unwrap();
        assert_eq!(rig.url(made), url);
        driver.navigate(url, None).await.unwrap();

        let refusal = format!("{scheme}: URLs can't open in \"firefox\"; omit browser or pass browser: \"in-app\".");
        assert_eq!(a.err("navigate", json!({ "url": url, "browser": "firefox" })).await, refusal);
        assert_eq!(a.err("tabs", new_tab(json!({ "url": url, "browser": "firefox", "id": "x" }))).await, refusal);
        assert!(a.err("navigate", json!({ "url": url, "windowOf": shared })).await.contains(&format!("{scheme}: URLs can't open")));
        rig.client("tui").err("navigate", json!({ "url": url })).await;
        rig.nobody().err("tabs", new_tab(json!({ "url": url }))).await;
        assert!(rig.relay.create_tab_direct(entry.clone(), Some(url), &TabOptions::default(), None, None).await.is_err());
        assert!(outer.navigate(url, None).await.is_err());
        a.err("navigate", json!({ "tab": shared, "url": url })).await;
    }
    assert_eq!(external.opened().len(), 1, "no external tab was opened for a refused page");

    let opens = host.calls("tabs.open").len();
    for url in ["view-source:https://example.com/", "filesystem:https://example.com/temporary/x", "chrome://settings"] {
        a.err("navigate", json!({ "url": url, "browser": "in-app" })).await;
        assert!(a.err("tabs", new_tab(json!({ "url": url }))).await.contains("browse blocked"));
        assert!(rig.relay.create_tab_direct(inner.clone(), Some(url), &TabOptions::default(), None, None).await.is_err());
        assert!(driver.navigate(url, None).await.is_err());
        assert!(rig.raw_cdp(tab).send("Page.navigate", json!({ "url": url }), None).await.is_err());
    }
    assert_eq!(host.calls("tabs.open").len(), opens);
}

#[tokio::test]
async fn a_refused_local_page_never_flashes_a_chrome_tab() {
    let rig = Rig::new().await;
    let (chrome, seen) = rig.chrome("profile-1").await;
    let _host = rig.host(json!({ "a": "a" })).await;
    rig.client("a").err("navigate", json!({ "url": FILE, "browser": chrome })).await;
    rig.nobody().err("navigate", json!({ "url": FILE })).await;
    rig.client("tui").err("navigate", json!({ "url": "view-source:https://example.com/" })).await;
    assert!(!seen.0.lock().unwrap().iter().any(|c| c["method"] == "tabs.create"));
}
