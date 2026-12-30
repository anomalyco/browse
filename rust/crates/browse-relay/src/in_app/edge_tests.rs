//! Edge cases of panes: cleanup that reenters the state lock, opens that overlap or outlive their caller, and the one
//! wait a late session gets.

use std::sync::atomic::{AtomicUsize, Ordering};

use browse_core::{Tool, ToolOutput, ToolSpec};
use tokio::sync::mpsc;

use super::testing::*;
use super::wire::ErrorCode;
use crate::relay::{DIRECT_TAB_BASE, IN_APP_UNAVAILABLE};

const PAGE: &str = "https://example.com/";
const REVOKED: &str = "in-app browser session this ran in closed";

async fn alone() -> (Rig, Host, Client) {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a" })).await;
    let a = rig.client("a");
    (rig, host, a)
}

async fn family() -> (Rig, Host, Client) {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a", "kid": "a" })).await;
    let kid = rig.client("kid");
    (rig, host, kid)
}

async fn all_gone(rig: &Rig, host: &Host) {
    eventually("no tabs or targets left", || rig.live() == (0, 0) && host.open_targets() == 0).await;
}

fn script(code: &str) -> Value {
    json!({ "code": code, "timeoutMs": 120_000 })
}

// ---- Revocation ----

/// Releases its busy mark when dropped, as a running capture does.
struct Capture {
    browser: ScopedBrowser,
    tab: i64,
    dropped: Arc<AtomicUsize>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.browser.set_busy(self.tab, "network", false);
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

/// Opens `count` tabs holding a capture each; the first of them is closed again and lingers as a gone tab.
async fn capturing(a: &Client, count: usize) -> Arc<AtomicUsize> {
    let (view, dropped) = (a.view(), Arc::new(AtomicUsize::new(0)));
    for n in 0..count {
        let tab = view.open_tab(None, &TabOptions::default()).await.unwrap().tab;
        view.set_busy(tab, "network", true);
        let capture = Arc::new(Capture { browser: view.clone(), tab, dropped: dropped.clone() });
        view.state(tab).await.unwrap().get_or_insert(|| capture).await;
        if n == 0 {
            view.close_tab(tab).await.unwrap();
        }
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    dropped
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_panes_drops_tab_state_outside_the_lock() {
    let (rig, host, a) = alone().await;
    // More tabs than a pane remembers as gone.
    let dropped = capturing(&a, 70).await;
    host.sync(true, json!({})).await;
    eventually("every capture to drop", || dropped.load(Ordering::SeqCst) == 70).await;
    all_gone(&rig, &host).await;

    host.sync(true, json!({ "a": "a" })).await;
    let dropped = capturing(&a, 4).await;
    let next = rig.host(json!({ "a": "a" })).await;
    assert_eq!(host.closed_with().await, 4001);
    eventually("every capture to drop", || dropped.load(Ordering::SeqCst) == 4).await;

    let dropped = capturing(&a, 3).await;
    drop(next);
    eventually("every capture to drop", || dropped.load(Ordering::SeqCst) == 3).await;
}

#[tokio::test]
async fn a_local_revocation_tells_the_host_nothing() {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let (a, b) = (rig.client("a"), rig.client("b"));
    let tab = a.open(json!({})).await;
    let other = b.open(json!({})).await;
    let driver = rig.relay.st().pane_of(&who("a")).unwrap().driver.clone();
    rig.relay.revoke_pane(rig.pane("a").unwrap(), false);
    assert!(!rig.has(tab) && rig.pane("a").is_none());
    assert_eq!(rig.live(), (1, 1), "forgotten here at once");
    // Cleanup still under way doesn't reach the host either.
    driver.close(&"t1".into()).await.unwrap();

    rig.relay.revoke_pane(rig.pane("b").unwrap(), true);
    eventually("the other pane's close", || !host.closed().is_empty()).await;
    host.settle().await;
    assert_eq!(host.closed(), ["t2"]);
    assert!(!rig.has(other));
}

#[tokio::test]
async fn revoking_a_pane_twice_leaves_the_last_one_mapped() {
    let rig = Rig::new().await;
    let _host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let (a, b) = (rig.pane("a").unwrap(), rig.pane("b").unwrap());
    rig.relay.revoke_pane(a, false);
    for close_remote in [false, true] {
        rig.relay.revoke_pane(a, close_remote);
        assert_eq!((rig.pane("a"), rig.pane("b")), (None, Some(b)));
        let tab = rig.client("b").open(json!({})).await;
        assert_eq!(TabOwner::of(tab), TabOwner::Pane(b));
    }
}
#[tokio::test]
async fn sessions_move_between_panes_in_one_update() {
    let rig = Rig::new().await;
    let ids = ["s1", "s2", "s3", "s4", "s5", "s6"];
    let map = |turn: usize, groups: usize| Value::Object(ids.iter().enumerate().map(|(i, id)| (id.to_string(), json!(format!("g{}-{}", (i + turn) % 3, (i + turn) % groups)))).collect());
    let host = rig.host(map(0, 2)).await;
    for turn in 1..8 {
        let sessions = map(turn, 2 + turn % 2);
        host.sync(true, sessions.clone()).await;
        for id in ids {
            let st = rig.relay.st();
            let pane = st.pane_of(&who(id)).expect("every session keeps a pane");
            assert_eq!(pane.scope.as_str(), sessions[id].as_str().unwrap());
            assert!(pane.members.contains(id));
        }
    }
}

#[test]
fn reserved_prefixes_are_remapped_too() {
    let known = |id: &str| crate::relay::KnownBrowser { id: id.into(), name: "x".into() };
    let mut saved = std::collections::BTreeMap::from([
        ("1".to_string(), known("driver:in-app")),
        ("2".to_string(), known(" Driver:In-App:7")),
        ("3".to_string(), known("in-app-2")),
        ("4".to_string(), known("in-app")),
    ]);
    crate::relay::State::remap_reserved_ids(&mut saved);
    let ids: Vec<&str> = saved.values().map(|k| k.id.as_str()).collect();
    assert_eq!(ids, ["in-app-3", "in-app-4", "in-app-2", "in-app-5"]);
}

#[tokio::test]
async fn saved_tabs_in_the_direct_range_are_not_restored() {
    let rig = Rig::new().await;
    let saved = |tab: i64| serde_json::from_value(json!({ "tab": tab, "localTab": 12, "targetId": format!("T{tab}"), "browserKey": "k" })).unwrap();
    let mut st = rig.relay.st();
    st.load_restorable(vec![saved(DIRECT_TAB_BASE + 5)]);
    assert!(!st.tabs.has_any_restorable());
    assert_eq!(st.relay_tab_id("k", 12), 12);
}

// ---- Chosen ids ----

#[tokio::test]
async fn a_chosen_id_beside_a_tab_of_ones_own_pane() {
    let (_rig, host, a) = alone().await;
    let live = a.open(json!({ "id": "live" })).await;
    let gone = a.open(json!({})).await;
    a.ok("tabs", json!({ "action": "close", "tab": gone })).await;
    for named in [json!(live), json!("live")] {
        let args = json!({ "windowOf": named, "id": "beside" });
        // The same answer as without an id: the lock was taken once.
        let plain = a.err("tabs", new_tab(json!({ "windowOf": named }))).await;
        let named_error = a.err("tabs", new_tab(args)).await;
        assert!(!named_error.contains("state lock"), "{named_error}");
        assert_eq!(named_error, plain);
        assert_eq!(a.ok("tabs", new_tab(json!({ "windowOf": named, "id": "live" }))).await["existed"], true);
    }
    for named in [gone, gone + 100] {
        let error = a.err("tabs", new_tab(json!({ "windowOf": named, "id": "beside" }))).await;
        assert!(error.contains("named for the window is gone"), "{error}");
    }
    assert_eq!(host.open_targets(), 1);
}

#[tokio::test]
async fn a_reserved_id_opens_where_it_was_reserved() {
    let rig = Rig::new().await;
    register(&rig.relay, &FakeBrowser::new()).await;
    let host = rig.host(json!({ "a": "a" })).await;
    let (relay, late) = (&rig.relay, who("late"));
    let open = async |id: &str, url: Option<&str>, options: TabOptions, between: Value| {
        let mut claim = relay.claim_chosen(&late, id, url, &options).await.unwrap().expect("reserved");
        host.sync(true, between).await;
        relay.create_tab_for(&late, url, &options, None, claim.chosen(), claim.route()).await
    };

    // Reserved outside any pane, then the session joins one.
    let tab = open("out", None, TabOptions::default(), json!({ "a": "a", "late": "a" })).await.unwrap();
    assert!(!TabOwner::of(tab).is_pane());
    // Reserved outside beside a named browser, then the session leaves.
    let named = TabOptions { browser: Some("firefox".into()), ..Default::default() };
    assert!(!TabOwner::of(open("named", None, named, json!({ "a": "a" })).await.unwrap()).is_pane());
    // Reserved in a pane, then the session leaves: it fails rather than opening outside.
    host.sync(true, json!({ "a": "a", "late": "a" })).await;
    for (url, browser) in [(None, Some("in-app")), (Some("artifact://r"), None), (Some("file:///tmp/r.html"), None)] {
        host.sync(true, json!({ "a": "a", "late": "a" })).await;
        let options = TabOptions { browser: browser.map(Into::into), ..Default::default() };
        open("in", url, options, json!({ "a": "a" })).await.unwrap_err();
    }
    // A local page bound for a named external browser is refused before any id is looked at.
    host.sync(false, json!({ "a": "a", "late": "a" })).await;
    let refused = rig.client("late").err("tabs", new_tab(json!({ "id": "out", "browser": "firefox", "url": "artifact://r" }))).await;
    assert!(refused.starts_with("artifact: URLs can't open"), "{refused}");
    assert!(TabOwner::of(rig.client("late").open(json!({ "id": "page", "url": "file:///tmp/r.html" })).await).is_pane());
}

#[tokio::test]
async fn a_named_browser_rules_a_chosen_id_beside_a_tab() {
    let rig = Rig::new().await;
    register(&rig.relay, &FakeBrowser::new()).await;
    let host = rig.host(json!({ "a": "a" })).await;
    let shared = rig.nobody().open(json!({ "id": "work" })).await;
    let a = rig.client("a");
    let hosted = a.open(json!({ "id": "mine" })).await;
    let kept = |tab: i64| rig.relay.st().table_of(tab).get(&tab).unwrap().options.keep_open;
    let ask = |browser: &str, named: &str| new_tab(json!({ "browser": browser, "id": named, "windowOf": named, "keepOpen": true }));

    for outsider in [rig.nobody(), rig.client("tui")] {
        assert_eq!(outsider.err("tabs", ask("in-app", "work")).await, IN_APP_UNAVAILABLE);
        assert_eq!(outsider.err("tabs", new_tab(json!({ "browser": "in-app", "windowOf": "work" }))).await, IN_APP_UNAVAILABLE);
    }
    for (browser, named) in [("in-app", "work"), ("chrome", "work"), ("firefox", "mine")] {
        let refused = format!("windowOf: tab {named} is in another browser than {browser}.");
        assert_eq!(a.err("tabs", ask(browser, named)).await, refused);
        assert_eq!(a.err("tabs", new_tab(json!({ "browser": browser, "windowOf": named }))).await, refused);
    }
    assert!(!kept(shared) && !kept(hosted));
    assert_eq!(a.ok("tabs", ask("in-app", "mine")).await["tab"], hosted);
    assert_eq!(a.ok("tabs", ask("firefox", "work")).await["tab"], shared);

    // Reserved outside any pane beside a shared tab, whose name is also taken in the pane joined since.
    a.open(json!({ "id": "work", "browser": "in-app" })).await;
    let (late, options) = (who("late"), TabOptions { window_of: Some("work".into()), ..Default::default() });
    let mut claim = rig.relay.claim_chosen(&late, "next", None, &options).await.unwrap().expect("reserved");
    host.sync(true, json!({ "a": "a", "late": "a" })).await;
    let tab = rig.relay.create_tab_for(&late, None, &options, None, claim.chosen(), claim.route()).await.unwrap();
    assert!(!TabOwner::of(tab).is_pane());
}
// ---- Abandoned opens ----

type Opening = std::pin::Pin<Box<dyn Future<Output = Result<TargetId, ErrorCode>> + Send>>;

/// An open in `pane` the test polls, or drops, itself.
fn opening(rig: &Rig, pane: PaneId) -> Opening {
    let t = rig.transport();
    Box::pin(async move { t.open(pane, &"s".parse().unwrap(), &TabOptions::default(), Duration::from_secs(60)).await.map_err(|error| error.code) })
}

/// Starts an open whose call the host holds.
async fn held_open(rig: &Rig, host: &Host, pane: PaneId) -> Opening {
    host.hold("tabs.open");
    let mut open = opening(rig, pane);
    assert!(open.as_mut().now_or_never().is_none());
    host.held().await;
    open
}

/// An open in `pane` answered with `target`, which hasn't taken that answer yet.
async fn answered(rig: &Rig, host: &Host, pane: PaneId, target: &str) -> Opening {
    let open = held_open(rig, host, pane).await;
    let call = host.held().await;
    host.send(json!({ "id": call["id"], "result": { "targetId": target } }));
    host.refuse_held("refused"); // Only clears it: a second answer is ignored.
    host.settle().await;
    assert!(rig.transport().owns(pane, &target.into()));
    open
}

/// Returns once the relay handled what the host sent, and the host got every call sent before or because of it.
async fn delivered(rig: &Rig, host: &Host) {
    host.settle().await;
    assert!(rig.transport().probe(Duration::from_secs(20)).await);
}

#[tokio::test]
async fn an_abandoned_open_leaves_another_panes_reused_target() {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let (a, b) = (rig.pane("a").unwrap(), rig.pane("b").unwrap());
    for detach in [false, true] {
        let open = answered(&rig, &host, a, "t").await;
        if detach { rig.relay.revoke_pane(a, false) } else { host.close("t") }
        assert_eq!(answered(&rig, &host, b, "t").await.await, Ok("t".into()));
        drop(open);
        delivered(&rig, &host).await;
        assert!(host.closed().is_empty() && rig.transport().owns(b, &"t".into()), "detach: {detach}");
        host.close("t");
        host.settle().await;
    }
    // Its own target still closes.
    drop(answered(&rig, &host, b, "t").await);
    eventually("the close", || host.closed() == ["t"]).await;
}

#[tokio::test]
async fn only_a_remote_revocation_closes_a_late_target() {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a", "b": "b", "c": "c" })).await;
    for session in ["a", "b", "c"] {
        let pane = rig.pane(session).unwrap();
        let mut open = held_open(&rig, &host, pane).await;
        rig.relay.revoke_pane(pane, session == "c");
        assert_eq!(opening(&rig, pane).now_or_never(), Some(Err(ErrorCode::Disconnected)), "refused at once");
        match session {
            "a" => assert_eq!(open.as_mut().now_or_never(), Some(Err(ErrorCode::MissingTab)), "woken before the host answers"),
            "b" => drop(open),
            _ => assert!(open.as_mut().now_or_never().is_none()),
        }
        host.release();
        delivered(&rig, &host).await;
        let closed: &[&str] = if session == "c" { &["t3"] } else { &[] };
        assert_eq!(host.closed(), closed, "{session}");
    }
}
#[tokio::test]
async fn removing_a_subagent_mid_load_closes_its_new_tab() {
    let (rig, host, kid) = family().await;
    let pane = rig.pane("a").unwrap();
    let parents = rig.client("a").open(json!({})).await;
    host.hold("Page.navigate");
    let loading = kid.spawn("navigate", json!({ "url": PAGE }));
    host.held().await;
    assert_eq!(rig.live(), (2, 2));
    host.sync(true, json!({ "a": "a" })).await;
    assert!(loading.await.unwrap().err().contains(REVOKED));
    eventually("the unfinished tab to close", || rig.live() == (1, 1) && host.open_targets() == 1).await;
    assert_eq!(rig.pane("a"), Some(pane));
    assert!(rig.has(parents));
    assert_eq!(host.closed(), ["t2"]);
}

#[tokio::test]
async fn only_its_opener_abandons_a_tab_and_only_once() {
    let (rig, host, kid) = family().await;
    let (opener, bystander) = (kid.view(), kid.view());
    let tab = opener.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    host.sync(true, json!({ "a": "a" })).await;
    let unknown = crate::browser::unknown_tab_error(tab).to_string();
    assert_eq!(opener.close_tab(tab).await.unwrap_err().to_string(), unknown, "close_tab still needs membership");
    assert_eq!(bystander.abandon_new_tab(tab).await.unwrap_err().to_string(), unknown);
    assert!(rig.has(tab));
    opener.clone().abandon_new_tab(tab).await.unwrap();
    assert_eq!(opener.abandon_new_tab(tab).await.unwrap_err().to_string(), unknown);
    all_gone(&rig, &host).await;

    // Its pane gone, there is nothing left to close.
    host.sync(true, json!({ "a": "a", "kid": "a" })).await;
    let tab = opener.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    host.sync(true, json!({})).await;
    assert!(opener.abandon_new_tab(tab).await.is_err());
    all_gone(&rig, &host).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_failed_open_leaves_its_sibling_watched() {
    let (rig, host, kid) = family().await;
    host.hold("tabs.open");
    let code = "const open = () => browse.tabs({ action: 'new' }); const both = Promise.allSettled([open(), open()]); await both; return 'done'";
    let call = kid.spawn("execute", script(code));
    let marks = || rig.relay.st().calls.running.values().map(|c| c.opening_panes.len()).sum::<usize>();
    eventually("both opens", || host.holding() == 2).await;
    assert_eq!(marks(), 2);
    host.refuse_held("refused");
    eventually("the failed open to end", || marks() < 2).await;
    assert_eq!(marks(), 1);
    host.sync(true, json!({ "a": "a" })).await;
    assert!(timeout(Duration::from_secs(20), call).await.expect("stopped").unwrap().err().contains(REVOKED));
    host.release();
    eventually("the late target to close", || host.closed() == ["t1"]).await;
    all_gone(&rig, &host).await;
}

#[tokio::test]
async fn an_open_that_outlives_its_subagent_is_never_published() {
    let (rig, host, kid) = family().await;
    // Called directly, so nothing aborts it when the subagent leaves.
    for (step, url) in [("tabs.open", None), ("Page.getFrameTree", None), ("Page.navigate", Some(PAGE))] {
        host.sync(true, json!({ "a": "a", "kid": "a" })).await;
        host.hold(step);
        let view = kid.view();
        let opening = tokio::spawn(async move { view.open_tab(url, &TabOptions::default()).await });
        host.held().await;
        host.sync(true, json!({ "a": "a" })).await;
        host.release();
        assert_eq!(opening.await.unwrap().unwrap_err().to_string(), IN_APP_UNAVAILABLE, "{step}");
        all_gone(&rig, &host).await;
    }
}

// ---- First frames ----

#[tokio::test(start_paused = true)]
async fn a_pane_tab_needs_its_real_main_frame() {
    let (rig, host, a) = alone().await;
    host.script().tree_failures = 1;
    let tab = a.open(json!({ "allowedOrigins": ["example.com"] })).await;
    assert_eq!(rig.relay.st().table_of(tab).get(&tab).unwrap().main_frame.as_deref(), Some("t1-main"));
    host.go("t1", "t1-main", PAGE);
    eventually("the commit", || rig.url(tab) == PAGE).await;
    host.go("t1", "t1-main", "https://evil.test/");
    eventually("the allowlist", || host.cdp("Page.navigate").last().is_some_and(|c| c["url"] == "about:blank")).await;
    a.ok("tabs", json!({ "action": "close", "tab": tab })).await;
    all_gone(&rig, &host).await;

    let asked = || host.cdp("Page.getFrameTree").len();
    let before = asked();
    host.script().tree_failures = 100;
    assert!(a.err("tabs", new_tab(json!({}))).await.contains("not ready"));
    assert_eq!(asked() - before, 2, "retried once");
    all_gone(&rig, &host).await;

    host.script().tree_failures = 0;
    host.script().empty_tree = true;
    assert!(a.err("tabs", new_tab(json!({}))).await.contains("no main frame"));
    all_gone(&rig, &host).await;
    host.script().empty_tree = false;

    let before = asked();
    host.script().fail.insert("Page.getFrameTree", "missing_tab");
    a.err("tabs", new_tab(json!({}))).await;
    assert_eq!(asked() - before, 1, "a closed tab isn't asked again");
    host.script().fail.clear();
    all_gone(&rig, &host).await;

    host.hold("Page.getFrameTree");
    assert!(a.err("tabs", new_tab(json!({}))).await.contains("timed out"));
    host.release();
    all_gone(&rig, &host).await;
}

// ---- Handoff events ----

#[tokio::test]
async fn an_expired_event_stays_behind_a_reader_without_a_cursor() {
    let (rig, _host, a) = alone().await;
    let tab = a.open(json!({})).await;
    let shaped = |body: Value| (body["truncated"].clone(), body["events"].as_array().unwrap().len());
    for (id, on) in [("shared", 7), ("hosted", tab)] {
        let cursor = rig.relay.record_handoff_event(id.into(), on, "continued").cursor;
        for (only, wait) in [(None, 0), (Some(on), 0), (None, 20)] {
            let first = rig.relay.poll_handoff_events(None, Some(id), only, Some(0), wait).await;
            assert_eq!(first, json!({ "cursor": cursor, "truncated": false, "events": [] }), "{id}");
            let (_, at) = rig.http("GET", &format!("/events/handoff?handoffId={id}&tab={on}&maxAgeMs=0"), None).await;
            assert_eq!(at, first);
            let (_, next) = rig.http("GET", &format!("/events/handoff?handoffId={id}&cursor={cursor}&waitMs=20"), None).await;
            assert_eq!(shaped(next), (json!(false), 0), "{id}: the expired event isn't delivered later");
        }
    }
}

// ---- Late sessions ----

/// Holds a paused clock still while a script runs on its own thread, where it would otherwise leap ahead.
fn freeze_clock() -> std::sync::mpsc::Sender<()> {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    tokio::task::spawn_blocking(move || rx.recv());
    tx
}

/// Lets tasks run, without moving a frozen clock, until `check` holds.
async fn until(what: &str, check: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

/// An `execute` whose nested `navigate` and `tabs` report each call's browser just before running it.
fn watching_scripts(rig: &Rig) -> mpsc::UnboundedReceiver<ScopedBrowser> {
    struct Watched(Arc<dyn Tool>, mpsc::UnboundedSender<ScopedBrowser>);
    #[async_trait::async_trait]
    impl Tool for Watched {
        fn spec(&self) -> ToolSpec {
            self.0.spec()
        }
        async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
            let _ = self.1.send(ScopedBrowser::of(&*ctx.browser)?.into_owned());
            self.0.call(ctx, args).await
        }
    }
    let (tx, rx) = mpsc::unbounded_channel();
    let mut tools = rig.relay.tools.write().unwrap();
    let inner: Vec<Arc<dyn Tool>> = tools.iter().filter(|t| t.spec().name != "execute").map(|t| Arc::new(Watched(t.clone(), tx.clone())) as Arc<dyn Tool>).collect();
    tools.retain(|t| t.spec().name != "execute");
    tools.extend(browse_script::tools(&inner));
    rx
}

/// The browser of the next nested call, once that call waits for its session.
async fn waiting(rx: &mut mpsc::UnboundedReceiver<ScopedBrowser>) -> ScopedBrowser {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let browser = loop {
        assert!(std::time::Instant::now() < deadline, "no nested call");
        match rx.try_recv() {
            Ok(browser) => break browser,
            Err(_) => tokio::task::yield_now().await,
        }
    };
    until("the wait for a session", || browser.waited_late()).await;
    browser
}

#[tokio::test(start_paused = true)]
async fn nested_opens_wait_once_for_a_late_session() {
    let (rig, host, _) = alone().await;
    let mut calls = watching_scripts(&rig);
    let _frozen = freeze_clock();
    let pane = TabOwner::Pane(rig.pane("a").unwrap());

    let cases = [
        ("k1", "return (await browse.navigate({ url: 'artifact://report', readOnly: true })).tab", 0),
        ("k2", "return (await browse.tabs({ action: 'new', id: 'n', url: 'artifact://report' })).tab", 0),
        // Past navigate's own 40 s: only the extra time an in-app open gets covers this.
        ("k3", "return (await browse.navigate({ url: 'https://example.com/', browser: 'in-app', readOnly: true })).tab", 50),
    ];
    for (session, code, slow) in cases {
        let call = rig.client(session).spawn("execute", script(code));
        let browser = waiting(&mut calls).await;
        tokio::time::advance(Duration::from_millis(10)).await;
        host.hold("tabs.open");
        host.emit("sessions.sync", json!({ "preferInApp": true, "sessions": { "a": "a", session: "a" } }));
        until("the open to reach the host", || host.holding() == 1).await;
        assert_eq!(browser.open_grace(Some("in-app"), None), Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(slow)).await;
        host.release();
        until("the script to end", || call.is_finished()).await;
        let out = call.await.unwrap();
        assert!(!out.failed, "{session}: {}", out.text);
        let newest = rig.client("a").view().tab_infos().last().unwrap().tab;
        assert!(out.text.contains(&newest.to_string()) && TabOwner::of(newest) == pane, "{}", out.text);
    }

    // Several opens in one script, together and one after another, share a single wait.
    let code = "const ask = () => browse.tabs({ action: 'new', browser: 'in-app' }).catch(e => String(e.message || e)); \
                const both = await Promise.all([ask(), ask()]); return [...both, await ask(), await browse.navigate({ url: 'artifact://r' }).catch(() => 'no')].join('|')";
    let call = rig.client("tui").spawn("execute", script(code));
    waiting(&mut calls).await;
    waiting(&mut calls).await;
    tokio::time::advance(Duration::from_millis(251)).await;
    until("every refusal", || call.is_finished()).await;
    let out = call.await.unwrap();
    assert!(out.text.matches(IN_APP_UNAVAILABLE).count() == 3 && out.text.contains("|no"), "{}", out.text);
}

#[tokio::test(start_paused = true)]
async fn an_unannounced_session_waits_once_per_call() {
    let (rig, _host, _) = alone().await;
    let tui = rig.client("tui");
    let once = |began: Instant, what: &str| assert!((250..350).contains(&began.elapsed().as_millis()), "{what}: {:?}", began.elapsed());
    for (tool, args) in [
        ("navigate", json!({ "url": PAGE, "browser": "in-app" })),
        ("navigate", json!({ "url": "artifact://report" })),
        ("tabs", new_tab(json!({ "browser": "in-app" }))),
        ("tabs", new_tab(json!({ "browser": "in-app", "id": "x" }))),
        ("tabs", new_tab(json!({ "url": "artifact://report", "id": "x" }))),
        ("tabs", new_tab(json!({ "url": "artifact://report" }))),
    ] {
        let began = Instant::now();
        tui.err(tool, args.clone()).await;
        once(began, &args.to_string());
    }
    let late = TabOptions { browser: Some("in-app".into()), ..Default::default() };
    let view = tui.view();
    let began = Instant::now();
    let (one, two) = tokio::join!(view.open_tab(None, &late), view.open_tab(None, &late));
    assert!(view.open_tab(None, &late).await.is_err() && one.is_err() && two.is_err());
    once(began, "concurrent and later opens");
}

#[tokio::test(start_paused = true)]
async fn a_late_session_can_still_release_its_busy_marks() {
    let (rig, host, a) = alone().await;
    let tab = a.open(json!({})).await;
    let busy = || rig.relay.st().tab_busy(tab);
    for prepared in [true, false] {
        let view = rig.client("kid").view();
        assert!(view.admit(tab).is_none());
        let ((), ()) = tokio::join!(async { if prepared { view.prepare_open(Some("in-app"), None).await } }, async {
            sleep(Duration::from_millis(10)).await;
            host.sync(true, json!({ "a": "a", "kid": "a" })).await;
        });
        if !prepared {
            // Seen only through admission.
            assert!(view.admit(tab).is_some());
        }
        a.view().set_busy(tab, "network", true);
        host.sync(true, json!({ "a": "a" })).await;
        view.set_busy(tab, "network", false);
        assert!(!busy(), "prepared: {prepared}");
    }
}
