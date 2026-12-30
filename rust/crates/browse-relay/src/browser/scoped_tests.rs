//! In-app panes behind `ScopedBrowser`, against a fake pane driver.

use browse_core::{ScopeId, SessionId, ToolCallRequest};

use super::*;
use crate::browser::ScopedBrowser;
use crate::presentation::parse_handoff_cursor;
use crate::relay::{Caller, IN_APP_UNAVAILABLE, PANE_TAB_BASE, PANE_TAB_MAX, PANE_TAB_STRIDE, PaneDriver, PaneHost, PaneId, TabIdMap, TabOwner};

struct FakePane {
    inner: Arc<FakeBrowser>,
    opened_for: Mutex<Vec<String>>,
    hang: AtomicBool,
    dead: AtomicBool,
    revoked: AtomicBool,
}

#[async_trait]
impl BrowserDriver for FakePane {
    fn info(&self) -> &DriverInfo {
        self.inner.info()
    }
    fn events(&self) -> broadcast::Receiver<BrowserEvent> {
        self.inner.events()
    }
    async fn open(&self, _: Option<&str>, _: &TabOptions) -> DriverResult<TargetId> {
        unreachable!("pane tabs open for a session")
    }
    async fn close(&self, target: &TargetId) -> DriverResult<()> {
        self.inner.close(target).await
    }
    async fn attach(&self, target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        self.inner.attach(target).await
    }
}

#[async_trait]
impl PaneDriver for FakePane {
    async fn open_for(&self, session: &SessionId, options: &TabOptions) -> DriverResult<TargetId> {
        self.opened_for.lock().unwrap().push(session.to_string());
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.inner.open(None, options).await
    }
    fn is_target_live(&self, _: &TargetId) -> bool {
        !self.dead.load(Ordering::SeqCst)
    }
    fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
    }
    async fn focus(&self, _: &TargetId) -> DriverResult<()> {
        Ok(())
    }
    fn url_from_frame_tree(&self) -> bool {
        true
    }
}

type Panes = Mutex<Vec<Arc<FakePane>>>;

fn caller(id: &str) -> Caller {
    Caller::OpenCode(SessionId::parse(id).unwrap())
}

fn install(relay: &Arc<Relay>) {
    let host = PaneHost { reg_id: 1, prefer_in_app: true, version: Some("1.0".into()) };
    relay.change_panes(|st| st.install_pane_host(&relay.instance_id, host));
}

fn sync(relay: &Arc<Relay>, panes: &Panes, prefer: bool, sessions: &[(&str, &str)]) {
    let map = sessions.iter().map(|(s, p)| (SessionId::parse(s).unwrap(), ScopeId::parse(p).unwrap())).collect();
    let make = |_: PaneId, _: &ScopeId| -> Arc<dyn PaneDriver> {
        let pane = Arc::new(FakePane { inner: FakeBrowser::without_windows(), opened_for: Mutex::default(), hang: false.into(), dead: false.into(), revoked: false.into() });
        panes.lock().unwrap().push(pane.clone());
        pane
    };
    relay.change_panes(|st| st.sync_panes(&relay.instance_id, relay.port, 1, prefer, &map, make));
}

fn fake_of(relay: &Relay, panes: &Panes, who: &Caller) -> Arc<FakePane> {
    let driver = relay.st().pane_of(who).unwrap().driver.clone();
    panes.lock().unwrap().iter().find(|p| std::ptr::addr_eq(Arc::as_ptr(p), Arc::as_ptr(&driver))).unwrap().clone()
}

fn pane_id(relay: &Relay, who: &Caller) -> PaneId {
    relay.st().pane_of(who).unwrap().id
}

async fn call(relay: &Arc<Relay>, who: &Caller, name: &str, arguments: Value) -> (bool, String) {
    let out = crate::serve::call_tool_as(relay, who.clone(), ToolCallRequest { name: name.into(), arguments }, None, None).await.unwrap();
    (out.is_error, super::super::tool_text(&out))
}

async fn ok(relay: &Arc<Relay>, who: &Caller, name: &str, arguments: Value) -> Value {
    let (failed, text) = call(relay, who, name, arguments).await;
    assert!(!failed, "{text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn pane_ids_own_their_range() {
    const { assert!(PANE_TAB_MAX < (1 << 53)) };
    assert_eq!(TabOwner::of(PANE_TAB_BASE - 1), TabOwner::Shared);
    assert_eq!(TabOwner::of(PANE_TAB_MAX + 1), TabOwner::Shared);
    assert!(matches!(TabOwner::of(PANE_TAB_BASE + PANE_TAB_STRIDE), TabOwner::Pane(p) if p.0.get() == 2));
    assert!(matches!(TabOwner::of(PANE_TAB_MAX), TabOwner::Pane(p) if p.0.get() == u32::MAX));
    let mut ids = TabIdMap::new();
    assert!(ids.relay_tab_id("k", DIRECT_TAB_BASE) < DIRECT_TAB_BASE);
    assert!(ids.relay_tab_id("k", PANE_TAB_BASE) < DIRECT_TAB_BASE);
    ids.seed(PANE_TAB_BASE + 1, "k", Some(5));
    assert_eq!(ids.owner_key(PANE_TAB_BASE + 1), None);
}

#[tokio::test]
async fn pane_tabs_are_invisible_to_everyone_else() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let panes = Panes::default();
    install(&relay);
    sync(&relay, &panes, true, &[("a", "a"), ("a-child", "a"), ("b", "b")]);
    let (a, b) = (caller("a"), caller("b"));
    let opened = ok(&relay, &caller("a-child"), "tabs", json!({ "action": "new", "url": "file:///tmp/x.html", "group": "g" })).await;
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!(TabOwner::of(tab), TabOwner::Pane(pane_id(&relay, &a)));
    assert_eq!(opened["browser"], "in-app");
    assert_eq!(opened["url"], "file:///tmp/x.html");
    let fake = fake_of(&relay, &panes, &a);
    assert_eq!(*fake.opened_for.lock().unwrap(), ["a-child"]);

    let own = ScopedBrowser::new(relay.clone(), a.clone());
    assert_eq!(own.tabs().await.unwrap().len(), 1);
    assert!(own.accepts_scheme("artifact") && own.open_grace(None, Some("https://x.test/")) == Duration::from_secs(60));
    assert!(relay.idle_candidates().is_empty());
    assert!(!relay.st().any_connected());

    let status = ok(&relay, &a, "status", json!({})).await;
    assert_eq!(status["extension"]["browsers"][0]["key"], "driver:in-app");
    assert_eq!(status["extension"]["browsers"][0]["default"], true);
    assert_eq!(status["extension"]["connected"], false);
    assert_eq!(status["tabs"][0]["tab"], tab);

    ok(&relay, &a, "handoff", json!({ "tab": tab, "message": "m", "wait": false })).await;
    assert!(!relay.idle(Duration::ZERO));
    assert_eq!(relay.show_handoff_tab_for(&a, Some(tab)).await.unwrap()["tab"], tab);

    own.set_busy(tab, "network", true);
    let unused = DIRECT_TAB_BASE + 1;
    for outsider in [b.clone(), Caller::Shared, caller("tui")] {
        let view = ScopedBrowser::new(relay.clone(), outsider.clone());
        let same = |text: String| text.replace(&tab.to_string(), "N");
        let expect = |text: String| text.replace(&unused.to_string(), "N");
        assert_eq!(same(view.tab_driver(tab).await.err().unwrap().to_string()), expect(view.tab_driver(unused).await.err().unwrap().to_string()));
        assert_eq!(same(view.state(tab).await.err().unwrap().to_string()), expect(view.state(unused).await.err().unwrap().to_string()));
        assert_eq!(same(view.check_input(tab, "scroll").await.unwrap_err()), expect(view.check_input(unused, "scroll").await.unwrap_err()));
        assert!(view.read_only(tab).await && !view.connected_locally(tab).await);
        assert_eq!(view.lab_enabled(tab, "pdf").await, view.lab_enabled(unused, "pdf").await);
        view.set_busy(tab, "network", false);
        assert!(relay.st().tab_busy(tab));
        for (name, args) in [
            ("handoff", json!({ "action": "cancel" })),
            ("handoff", json!({ "message": "m" })),
            ("demonstrate", json!({ "message": "m" })),
            ("tabs", json!({ "action": "close" })),
            ("tabs", json!({ "action": "close", "idleMinutes": 0 })),
            ("tabs", json!({ "action": "restrict", "allowedOrigins": ["example.com"] })),
        ] {
            let with = |id: i64| {
                let mut args = args.clone();
                args["tab"] = id.into();
                args
            };
            let (e1, t1) = call(&relay, &outsider, name, with(tab)).await;
            let (e2, t2) = call(&relay, &outsider, name, with(unused)).await;
            assert_eq!((e1, same(t1)), (e2, expect(t2)), "{name} {args}");
        }
        assert_eq!(ok(&relay, &outsider, "tabs", json!({ "action": "close", "group": "g" })).await["closed"], json!([]));
        let beside = TabOptions { window_of: Some(tab.to_string()), ..TabOptions::default() };
        assert!(view.open_tab(None, &beside).await.unwrap_err().to_string().contains("named for the window is gone"));
        let refused = relay.show_handoff_tab_for(&outsider, Some(tab)).await.unwrap_err();
        assert_eq!(same(refused.1), expect(relay.show_handoff_tab_for(&outsider, Some(unused)).await.unwrap_err().1));
    }
    let shared = h.handle.browser();
    assert_eq!(shared.open_tab(None, &TabOptions { browser: Some("in-app".into()), ..Default::default() }).await.unwrap_err().to_string(), IN_APP_UNAVAILABLE);

    let popup = fake.inner.popup(&fake.inner.opened()[0]);
    eventually("popup adopted", || own.tab_summaries().len() == 2).await;
    assert_eq!(ok(&relay, &a, "tabs", json!({ "browser": "in-app" })).await["tabs"].as_array().unwrap().len(), 2);
    assert_eq!(ok(&relay, &a, "tabs", json!({ "action": "close", "group": "g" })).await["closed"].as_array().unwrap().len(), 2);
    assert!(fake.inner.closed().contains(&popup));
}

#[tokio::test]
async fn routing_and_chosen_ids() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let panes = Panes::default();
    let a = caller("a");
    install(&relay);
    sync(&relay, &panes, false, &[("a", "a")]);
    let view = ScopedBrowser::new(relay.clone(), a.clone());
    // No external browser at all: in-app even without the preference.
    assert!(TabOwner::of(view.open_tab(None, &TabOptions::default()).await.unwrap().tab).is_pane());

    let external = FakeBrowser::new();
    let entry = register(&relay, &external).await;
    let shared = ok(&relay, &a, "tabs", json!({ "action": "new", "id": "work" })).await["tab"].as_i64().unwrap();
    assert!(!TabOwner::of(shared).is_pane());
    let hosted = view.open_tab(None, &TabOptions { initial_url: Some("artifact://r".into()), ..Default::default() }).await.unwrap();
    assert!(TabOwner::of(hosted.tab).is_pane());
    assert_eq!(view.tab_driver(hosted.tab).await.unwrap().navigate("artifact://r", None).await.map(|_| ()).ok(), Some(()));

    let named = TabOptions { browser: Some("firefox".into()), initial_url: Some("file:///tmp/a".into()), ..Default::default() };
    let refused = view.open_tab(None, &named).await.unwrap_err().to_string();
    assert_eq!(refused, "file: URLs can't open in \"firefox\"; omit browser or pass browser: \"in-app\".");
    let plain = TabOptions { initial_url: Some("artifact://r".into()), ..Default::default() };
    assert!(h.handle.browser().open_tab(None, &plain).await.is_err());
    let plain = TabOptions { initial_url: Some("file:///tmp/a".into()), ..Default::default() };
    assert!(h.handle.browser().open_tab(None, &plain).await.is_err());
    assert_eq!(external.opened().len(), 1, "refused before a blank tab opened");

    sync(&relay, &panes, true, &[("a", "a")]);
    assert_eq!(ok(&relay, &a, "tabs", json!({ "action": "new", "id": "work" })).await["tab"], shared, "an existing shared tab is reused");
    let both = ok(&relay, &a, "tabs", json!({ "action": "new", "id": "work", "browser": "in-app" })).await["tab"].as_i64().unwrap();
    assert_eq!(view.resolve_tab(&json!("work")).unwrap_err().to_string(), format!("Both in-app (tab {both}) and firefox (tab {shared}) are named `work`; pass the numeric tab id."));
    let only = ok(&relay, &a, "tabs", json!({ "action": "new", "id": "mine" })).await["tab"].as_i64().unwrap();
    assert_eq!(view.resolve_tab(&json!("mine")).unwrap(), only);
    assert!(h.handle.browser().resolve_tab(&json!("mine")).is_err());

    sync(&relay, &panes, false, &[("a", "a")]);
    relay.set_preferred_browser(Some("firefox".into())).unwrap();
    relay.disconnect_driver(&entry, false).await;
    relay.st().last_disconnected.clear();
    let error = view.open_tab(None, &TabOptions::default()).await.unwrap_err().to_string();
    assert!(error.ends_with("Or pass browser: \"in-app\" to open without your external browser's logins."), "{error}");
}

#[tokio::test]
async fn handoff_ids_are_capabilities() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let panes = Panes::default();
    let (a, none) = (caller("a"), Caller::Shared);
    install(&relay);
    sync(&relay, &panes, true, &[("a", "a")]);
    let tab = ok(&relay, &a, "tabs", json!({ "action": "new" })).await["tab"].as_i64().unwrap();
    let scope = format!("{}-p{}", relay.instance_id, pane_id(&relay, &a));
    let shared0 = format!("{}:0", relay.instance_id);
    let started = ok(&relay, &a, "handoff", json!({ "tab": tab, "message": "m", "wait": false })).await;
    assert_eq!(started["cursor"], format!("{scope}:0"));
    let id = started["handoffId"].as_str().unwrap().to_string();

    let waiting = relay.poll_handoff_events_for(&none, Some((&scope, 0)), Some(&id), None, None, 0).await;
    assert_eq!(waiting, json!({ "cursor": format!("{scope}:0"), "truncated": false, "events": [] }));
    let waiter = tokio::spawn({
        let (relay, id, scope) = (relay.clone(), id.clone(), scope.clone());
        async move { relay.poll_handoff_events_for(&Caller::Shared, Some((&scope, 0)), Some(&id), Some(tab), None, 5000).await }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    relay.finish_handoff(tab, "continued");
    let got = waiter.await.unwrap();
    assert_eq!(got["cursor"], format!("{scope}:1"));
    assert_eq!(got["events"][0]["data"]["outcome"], "continued");

    for cursor in [None, Some((relay.instance_id.as_str(), 0)), Some((scope.as_str(), 0)), Some(("old", 3))] {
        let got = relay.poll_handoff_events_for(&none, cursor, Some(&id), None, None, 0).await;
        assert_eq!(got["events"].as_array().unwrap().len(), 1, "{cursor:?}");
    }
    let (prefix, seq) = parse_handoff_cursor(got["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(relay.poll_handoff_events_for(&none, Some((prefix, seq)), Some(&id), None, None, 0).await["events"], json!([]));
    // Without the id, or with another, nothing of the pane shows.
    let blind = relay.poll_handoff_events_for(&none, None, Some("guess"), None, None, 0).await;
    assert_eq!(blind, json!({ "cursor": shared0, "truncated": false, "events": [] }));
    let blind = relay.poll_handoff_events_for(&none, Some((&relay.instance_id, 0)), None, Some(tab), None, 0).await;
    assert_eq!(blind, json!({ "cursor": shared0, "truncated": false, "events": [] }));
    assert_eq!(relay.poll_handoff_events_for(&a, Some((&scope, 0)), None, Some(tab), None, 0).await["events"].as_array().unwrap().len(), 1);
    assert_eq!(ok(&relay, &a, "handoff", json!({ "tab": tab, "action": "cancel", "handoffId": id })).await["outcome"], "continued");

    let second = relay.start_handoff(tab, "m", Duration::from_secs(30), None).await.unwrap();
    let closing = tokio::spawn({
        let (relay, id) = (relay.clone(), second.id.clone());
        async move { relay.poll_handoff_events_for(&Caller::Shared, None, Some(&id), None, None, 5000).await }
    });
    sync(&relay, &panes, true, &[]);
    let got = closing.await.unwrap();
    assert_eq!((&got["events"][0]["data"]["outcome"], &got["cursor"]), (&json!("closed"), &json!(format!("{scope}:2"))));
}

#[tokio::test]
async fn revocation_and_open_cleanup() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let panes = Panes::default();
    let (a, child) = (caller("a"), caller("child"));
    install(&relay);
    let (late, ()) = tokio::join!(
        call(&relay, &child, "tabs", json!({ "action": "new", "browser": "in-app" })),
        async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            sync(&relay, &panes, true, &[("a", "a"), ("child", "a")]);
        }
        ,
    );
    assert!(!late.0, "{}", late.1);
    let fake = fake_of(&relay, &panes, &a);
    let first = pane_id(&relay, &a);

    fake.dead.store(true, Ordering::SeqCst);
    let view = ScopedBrowser::new(relay.clone(), a.clone());
    assert!(view.open_tab(None, &TabOptions::default()).await.is_err());
    assert_eq!(fake.inner.closed().len(), 1, "a target closed before publishing is cleaned up");
    fake.dead.store(false, Ordering::SeqCst);

    fake.hang.store(true, Ordering::SeqCst);
    let hung = tokio::spawn({
        let relay = relay.clone();
        async move { call(&relay, &child, "tabs", json!({ "action": "new" })).await }
    });
    eventually("opening", || relay.st().calls.running.values().any(|c| c.opening_panes.contains(&first))).await;
    sync(&relay, &panes, true, &[("a", "a")]);
    assert!(hung.await.unwrap().1.contains("in-app browser session"));
    assert_eq!(pane_id(&relay, &a), first);

    sync(&relay, &panes, true, &[]);
    assert!(fake.revoked.load(Ordering::SeqCst));
    eventually("remote tabs close", || fake.inner.closed().len() == 2).await;
    sync(&relay, &panes, true, &[("a", "a")]);
    assert_ne!(pane_id(&relay, &a), first);
    assert!(view.tabs().await.unwrap().is_empty());
    relay.change_panes(|st| st.drop_pane_host(&relay.instance_id, 1));
    assert!(relay.st().panes.is_empty());
}

#[tokio::test]
async fn in_app_names_are_reserved() {
    let h = harness().await;
    let relay = h.handle.relay.clone();
    let (port, token) = (h.handle.port(), h.handle.token().to_string());
    let (status, _) = http(port, "POST", "/config", Some(&token), Some(json!({ "preferredBrowser": "In-App" }))).await;
    assert_eq!(status, 400);
    for key in ["driver:in-app:1", "driver:ffext:x"] {
        let body = json!({ "protocol": "webdriver-bidi", "url": "ws://127.0.0.1:1", "key": key });
        assert_eq!(http(port, "POST", "/drivers/connect", Some(&token), Some(body)).await.0, 400);
    }
    crate::paths::write_private_json(&h.paths.relay_config(), &json!({ "preferredBrowser": "in-app" })).unwrap();
    assert_eq!(crate::config::read_preferred_browser(&h.paths), None);

    let entry = relay.register_driver(FakeBrowser::new(), "driver:fake:2".into(), "In-App".into(), None, None, true).await.unwrap();
    assert_eq!(entry.id, "in-app-2");
    assert!(relay.st().browser_by_name("in-app").is_none() && relay.st().driver_by_name("in-app").is_none());
    relay.st().known.get_mut("driver:fake:2").unwrap().id = "in-app".into();
    assert_eq!(relay.st().identify(&h.paths, "driver:fake:2", "In-App", false).0, "in-app-2");
    crate::paths::write_private_json(&h.paths.browsers(), &json!({ "k": { "id": "in-app", "name": "in-app" } })).unwrap();
    let again = super::super::harness_at(h.paths.clone()).await;
    assert_eq!(again.handle.relay.st().known["k"].id, "in-app-2");
}
