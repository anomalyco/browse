//! A whole relay with an in-app host: opening and losing tabs, replacing hosts, revoking sessions, handoffs and the
//! quirks of embedded browsers.

use browse_cdp::{Cdp, CdpError};
use browse_core::{Emulation, MediaOverride, NetworkOptions, PointerEvent};

use super::testing::*;
use crate::relay::IN_APP_UNAVAILABLE;

const REVOKED: &str = "in-app browser session this ran in closed";
const PAGE: &str = "https://example.com/";

async fn alone() -> (Rig, Host, Client) {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a" })).await;
    let a = rig.client("a");
    (rig, host, a)
}

async fn all_gone(rig: &Rig, host: &Host) {
    eventually("no tabs or targets left", || rig.live() == (0, 0) && host.open_targets() == 0).await;
}

// ---- Hosts ----

#[tokio::test(start_paused = true)]
async fn only_a_live_candidate_replaces_the_host() {
    let (rig, old, a) = alone().await;
    let tab = a.open(json!({})).await;
    for (first, wait, code) in [(json!({ "method": "nope" }), 0, 4002), (hello_with(json!({}), "driverVersion", json!(2)), 0, 4003), (hello(json!({})), 1600, 4002)] {
        let (mut ws, _) = rig.dial().await;
        send(&mut ws, first).await;
        sleep(Duration::from_millis(wait)).await;
        assert_eq!(next(&mut ws).await["close"], code);
    }
    let (mut ws, served) = rig.dial().await;
    send(&mut ws, hello(json!({}))).await;
    drop(ws);
    served.await.unwrap();
    assert!(rig.has(tab) && a.view().tab_driver(tab).await.is_ok(), "the incumbent is untouched");

    // A live host gives way, and so does a silent one.
    let (mut ws, served) = rig.dial().await;
    send(&mut ws, hello(json!({ "a": "a" }))).await;
    assert_eq!(next(&mut ws).await["event"], "relay.ready");
    assert_eq!(old.closed_with().await, 4001);
    assert!(!rig.has(tab));
    let new = rig.host(json!({ "b": "b" })).await;
    assert_eq!(next(&mut ws).await["close"], 4001);
    served.await.unwrap();
    assert!(rig.pane("a").is_none() && rig.pane("b").is_some(), "the old host's exit leaves the new one");

    let tab = rig.client("b").open(json!({})).await;
    drop(new);
    eventually("the host to leave", || rig.relay.st().pane_registry.in_app.is_none()).await;
    assert!(!rig.has(tab) && rig.relay.st().panes.is_empty());
}

#[tokio::test]
async fn tabs_open_close_and_spawn_popups_in_their_own_pane() {
    let rig = Rig::new().await;
    let host = rig.host(json!({ "a": "a", "kid": "a", "b": "b" })).await;
    let (a, kid, b) = (rig.client("a"), rig.client("kid"), rig.client("b"));
    let opened = kid.post("tabs", new_tab(json!({ "id": "work", "url": PAGE, "keepVisible": true }))).await.ok();
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!((&opened["browser"], &opened["url"], &opened["title"]), (&json!("in-app"), &json!(PAGE), &json!("Fake page")));
    assert_eq!(host.calls("tabs.open"), [json!({ "sessionId": "kid", "options": { "keepVisible": true } })]);
    assert_eq!(TabOwner::of(tab), TabOwner::Pane(rig.pane("a").unwrap()));

    host.popup("pop", "t1");
    eventually("the popup", || a.view().tab_infos().len() == 2).await;
    assert!(a.view().tab_infos().iter().any(|t| t.opener == Some(tab)));
    assert!(b.view().tab_infos().is_empty() && rig.nobody().view().tab_infos().is_empty());

    // Without a caller a tab opens for the scope's root.
    let entry = rig.relay.st().pane_entry(&who("kid")).unwrap();
    let extra = entry.driver.open(None, &TabOptions::default()).await.unwrap();
    assert_eq!(host.calls("tabs.open")[1]["sessionId"], "a");
    entry.driver.release(&extra).await.unwrap();
    assert_eq!(host.calls("tabs.release"), [json!({ "targetId": extra.as_str() })]);

    host.close("pop");
    eventually("the user's close", || a.view().tab_infos().len() == 1).await;
    assert_eq!(a.ok("tabs", json!({ "action": "close", "tab": "work" })).await, json!({ "closed": [tab] }));
    all_gone(&rig, &host).await;

    let tab = a.open(json!({})).await;
    host.emit("tabs.crashed", json!({ "targetId": rig.target(tab) }));
    eventually("the crash", || rig.relay.st().table_of(tab).is_crashed(tab)).await;
    host.script().fail.insert("tabs.open", "refused");
    assert!(a.err("tabs", new_tab(json!({}))).await.contains("host says no"));
}

#[tokio::test]
async fn shutdown_closes_every_pane_tab() {
    let (rig, host, a) = alone().await;
    a.open(json!({})).await;
    a.open(json!({})).await;
    rig.handle.stop();
    assert_eq!(host.closed_with().await, 1000);
    assert_eq!(host.closed().len(), 2);
    assert!(rig.relay.st().panes.is_empty());
}

#[tokio::test]
async fn showing_a_waiting_tab_focuses_it() {
    let (rig, host, a) = alone().await;
    let tab = a.open(json!({})).await;
    assert_eq!(a.http("POST", "/tabs/show", Some(json!({ "tab": tab }))).await.0, 404);
    a.handoff(tab).await;
    assert_eq!(a.http("POST", "/tabs/show", Some(json!({ "tab": tab }))).await.1["tab"], tab);
    assert_eq!(host.calls("tabs.focus"), [json!({ "targetId": "t1" })]);
    host.script().fail.insert("tabs.focus", "refused");
    assert_eq!(a.http("POST", "/tabs/show", Some(json!({}))).await.0, 502);

    let _plain = rig.host_with(hello_with(json!({ "a": "a" }), "capabilities", json!([]))).await;
    let tab = a.open(json!({})).await;
    a.handoff(tab).await;
    assert_eq!(a.http("POST", "/tabs/show", Some(json!({ "tab": tab }))).await.0, 422);
}

// ---- Nothing leaks ----

#[tokio::test]
async fn a_target_that_closes_while_opening_is_never_published() {
    let (rig, host, a) = alone().await;
    host.script().close_early = true;
    a.err("tabs", new_tab(json!({}))).await;
    all_gone(&rig, &host).await;
    host.script().close_early = false;

    host.hold("Page.getFrameTree");
    let opening = a.spawn("tabs", new_tab(json!({})));
    let held = host.held().await;
    host.close(held["params"]["targetId"].as_str().unwrap());
    opening.await.unwrap().err();
    host.release();
    all_gone(&rig, &host).await;
}

#[tokio::test]
async fn dropping_an_opener_at_any_point_closes_its_tab() {
    let (rig, host, a) = alone().await;
    let cases = [
        ("tabs.open", "tabs", new_tab(json!({ "url": PAGE }))),
        ("Page.getFrameTree", "tabs", new_tab(json!({ "url": PAGE }))),
        // The relay's own first load, and browse-page's load of a tab it opened blank.
        ("Page.navigate", "tabs", new_tab(json!({ "url": PAGE }))),
        ("Page.navigate", "navigate", json!({ "url": PAGE, "readOnly": true })),
        ("Page.navigate", "navigate", json!({ "url": PAGE })),
    ];
    for (at, (step, tool, args)) in cases.into_iter().enumerate() {
        host.hold(step);
        let call = a.spawn(tool, args);
        host.held().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        sleep(Duration::from_millis(10)).await;
        host.release();
        eventually(step, || host.closed().len() == at + 1).await;
        all_gone(&rig, &host).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_first_open_fits_inside_navigate() {
    let (rig, host, a) = alone().await;
    assert_eq!(a.view().open_grace(None, Some(PAGE)), Duration::from_secs(60));
    assert_eq!(a.view().open_grace(Some("chrome"), Some(PAGE)), Duration::ZERO);
    assert_eq!(rig.nobody().view().open_grace(Some("in-app"), Some(PAGE)), Duration::ZERO);

    for read_only in [true, false] {
        host.hold("tabs.open");
        let args = json!({ "url": PAGE, "readOnly": read_only, "waitUntil": "load" });
        let (out, ()) = tokio::join!(a.post_paused(&rig, "navigate", args), async {
            host.held().await;
            sleep(Duration::from_secs(50)).await;
            host.release();
        });
        let out = out.ok();
        assert_eq!(out["browser"], "in-app", "{out}");
        assert!(rig.has(out["tab"].as_i64().unwrap()));
        // Loads browse-page waits for mix in the wall clock, which a simulated clock leaves behind.
        if read_only {
            assert_eq!(out["url"], PAGE);
        }
    }
}

// ---- Sessions come and go ----

async fn hold(rig: &Rig, client: &Client, tab: i64) -> tokio::task::JoinHandle<Out> {
    let before = rig.relay.st().calls.running.values().filter(|c| c.tabs.contains(&tab)).count();
    let call = client.spawn("hold", json!({ "tab": tab }));
    eventually("the call", || rig.relay.st().calls.running.values().filter(|c| c.tabs.contains(&tab)).count() > before).await;
    call
}

#[tokio::test]
async fn removing_a_subagent_stops_only_its_own_calls() {
    let rig = Rig::new().await;
    register(&rig.relay, &FakeBrowser::new()).await;
    let host = rig.host(json!({ "a": "a", "kid": "a" })).await;
    let (a, kid) = (rig.client("a"), rig.client("kid"));
    let (pane, tab) = (rig.pane("a"), kid.open(json!({})).await);
    let shared = kid.open(json!({ "browser": "firefox" })).await;
    let bound = kid.view();

    let (parents, kids, outside) = (hold(&rig, &a, tab).await, hold(&rig, &kid, tab).await, hold(&rig, &kid, shared).await);
    bound.set_busy(tab, "network", true);
    host.sync(true, json!({ "a": "a" })).await;
    assert!(kids.await.unwrap().err().contains(REVOKED));
    assert!(!parents.is_finished() && !outside.is_finished());
    assert_eq!(rig.pane("a"), pane);

    assert!(bound.tab_driver(tab).await.is_err());
    bound.set_busy(tab, "network", false);
    assert!(rig.relay.st().table_of(tab).get(&tab).unwrap().busy_keys.is_empty(), "its own busy mark is released");
    parents.abort();
    outside.abort();
}

#[tokio::test(start_paused = true)]
async fn removing_the_last_session_ends_the_pane_for_good() {
    let (rig, host, a) = alone().await;
    let pane = rig.pane("a").unwrap();
    let tab = a.open(json!({ "id": "work" })).await;
    let raw = rig.raw_cdp(tab);
    let running = hold(&rig, &a, tab).await;
    host.hold("tabs.open");
    let opening = a.spawn("navigate", json!({ "url": PAGE }));
    host.held().await;
    sleep(Duration::from_secs(50)).await;
    assert!(rig.relay.st().calls.running.values().any(|c| c.opening_panes.contains(&pane)));

    host.sync(true, json!({})).await;
    assert!(opening.await.unwrap().err().contains(REVOKED));
    assert!(running.await.unwrap().err().contains(REVOKED));
    assert!(matches!(raw.send("Page.enable", json!({}), None).await, Err(CdpError::TargetClosed)));
    host.release(); // The late target closes too.
    eventually("both closes", || host.closed().len() == 2).await;
    all_gone(&rig, &host).await;

    host.sync(true, json!({ "a": "a" })).await;
    assert_ne!(rig.pane("a").unwrap(), pane);
    assert!(a.view().tab_infos().is_empty());
    assert!(a.err("snapshot", json!({ "tab": tab })).await.contains("isn't a browse tab"));
    let again = a.ok("tabs", new_tab(json!({ "id": "work" }))).await;
    assert!(again.get("existed").is_none() && again["tab"] != tab);
}

#[tokio::test(start_paused = true)]
async fn an_explicit_request_waits_briefly_for_a_late_session() {
    let (rig, host, _) = alone().await;
    for (session, tool, args) in [
        ("k1", "navigate", json!({ "url": PAGE, "browser": "in-app" })),
        ("k2", "tabs", new_tab(json!({ "browser": "in-app", "id": "x" }))),
        ("k3", "navigate", json!({ "url": "artifact://report" })),
    ] {
        let late = rig.client(session);
        let (out, ()) = tokio::join!(late.call(tool, args), async {
            sleep(Duration::from_millis(10)).await;
            host.sync(true, json!({ "a": "a", session: "a" })).await;
        });
        assert_eq!(TabOwner::of(out.ok()["tab"].as_i64().unwrap()), TabOwner::Pane(rig.pane("a").unwrap()));
    }
    let began = Instant::now();
    assert_eq!(rig.client("tui").err("navigate", json!({ "url": PAGE, "browser": "in-app" })).await, IN_APP_UNAVAILABLE);
    assert!(began.elapsed() >= Duration::from_millis(250));
    register(&rig.relay, &FakeBrowser::new()).await;
    let began = Instant::now();
    let implicit = rig.client("tui").open(json!({})).await;
    assert!(!TabOwner::of(implicit).is_pane() && began.elapsed() < Duration::from_millis(250), "no wait without naming it");
    let began = Instant::now();
    assert_eq!(rig.nobody().err("tabs", new_tab(json!({ "browser": "in-app" }))).await, IN_APP_UNAVAILABLE);
    assert!(began.elapsed() < Duration::from_millis(250));
}

// ---- Reading and touching pages ----

fn wheels(host: &Host) -> usize {
    host.cdp("Input.dispatchMouseEvent").iter().filter(|e| e["type"] == "mouseWheel").count()
}

#[tokio::test(start_paused = true)]
async fn default_scrolling_reaches_the_host_from_detached_tasks() {
    let (_rig, host, a) = alone().await;
    let tab = a.call("navigate", json!({ "url": PAGE, "waitUntil": "load" })).await.ok()["tab"].as_i64().unwrap();
    assert!(a.view().human_input(tab).await);
    let out = a.ok("scroll", json!({ "tab": tab, "deltaY": 400 })).await;
    assert_eq!(out["scrollY"], 400.0);
    assert!(wheels(&host) > 1, "several notches, each sent from a task of its own");
}

#[tokio::test(start_paused = true)]
async fn a_read_only_tab_scrolls_and_emulates_media_only() {
    let (_rig, host, a) = alone().await;
    let opened = a.ok("navigate", json!({ "url": PAGE, "readOnly": true })).await;
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!(opened["url"], PAGE);
    assert_eq!(a.ok("scroll", json!({ "tab": tab, "deltaY": 300 })).await["scrollY"], 300.0);
    assert!(wheels(&host) > 1);

    for (tool, args) in [("click", json!({ "tab": tab, "x": 5, "y": 5 })), ("navigate", json!({ "tab": tab, "url": "https://example.org/" }))] {
        assert!(a.err(tool, args).await.contains("read-only"), "{tool}");
    }
    let driver = a.view().tab_driver(tab).await.unwrap();
    assert!(driver.navigate("https://example.org/", None).await.is_err());
    assert!(driver.pointer(PointerEvent::Move { x: 1.0, y: 1.0, modifiers: Default::default() }).await.is_err());
    driver.emulate(Emulation::Media(MediaOverride { media: "print".into(), features: Vec::new() })).await.unwrap();
    assert!(!host.cdp("Emulation.setEmulatedMedia").is_empty());
    assert!(driver.emulate(Emulation::Offline(true)).await.is_err());
    assert_eq!(host.cdp("Page.navigate").len(), 1);
    assert!(host.cdp("Input.dispatchMouseEvent").iter().all(|e| e["type"] == "mouseWheel"));
}

#[tokio::test]
async fn ending_a_capture_turns_its_domains_off() {
    let (_rig, host, a) = alone().await;
    let driver = a.view().tab_driver(a.open(json!({})).await).await.unwrap();
    driver.capture().network(NetworkOptions::default()).await.unwrap().stop().await;
    assert_eq!(host.cdp("Network.disable").len(), 1);
    driver.capture().console().await.unwrap().stop().await;
    assert_eq!(host.cdp("Log.disable").len(), 1);
    drop(driver.capture().network(NetworkOptions::default()).await.unwrap());
    drop(driver.capture().console().await.unwrap());
    eventually("cleanup after a drop", || host.cdp("Network.disable").len() == 2 && host.cdp("Log.disable").len() == 2).await;
}

// ---- Quirks of embedded browsers ----

#[tokio::test]
async fn frame_tree_hosts_report_the_url_from_their_frames() {
    let rig = Rig::new().await;
    let masked = "app://masked/page";
    for (source, want) in [("frame-tree", "artifact://report"), ("location-href", masked)] {
        let host = rig.host_with(hello_with(json!({ "a": "a" }), "urlSource", json!(source))).await;
        host.script().href = Some(masked.into());
        let a = rig.client("a");
        let tab = a.open(json!({ "url": "artifact://report" })).await;
        assert_eq!(rig.url(tab), want, "{source}");
        host.go("t1", "t1-main", "artifact://next");
        eventually("the commit", || rig.url(tab) == "artifact://next").await;
        let listed = a.ok("tabs", json!({})).await;
        let want = if source == "frame-tree" { "artifact://next" } else { masked };
        assert_eq!((&listed["tabs"][0]["url"], &listed["tabs"][0]["title"]), (&json!(want), &json!("Fake page")));
        let frames = a.view().tab_driver(tab).await.unwrap().frames().await.unwrap();
        assert_eq!(frames[0].parent, None);
    }
}

fn main_frame(rig: &Rig, tab: i64) -> String {
    rig.relay.st().table_of(tab).get(&tab).unwrap().main_frame.clone().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_swapped_main_frame_is_followed_everywhere() {
    let (rig, host, a) = alone().await;
    // The first load ends when the swapped frame loads.
    host.script().swap_frames = true;
    let began = Instant::now();
    let tab = a.open(json!({ "url": PAGE, "allowedOrigins": ["example.com"] })).await;
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    host.script().swap_frames = false;
    eventually("the swapped frame", || main_frame(&rig, tab) == "t1-swap1").await;

    // The observer follows, and enforces the allowlist.
    host.go("t1", "second", "https://example.com/two");
    eventually("the second swap", || main_frame(&rig, tab) == "second" && rig.url(tab).ends_with("/two")).await;
    host.cdp_event("t1", "Page.navigatedWithinDocument", json!({ "frameId": "second", "url": "https://example.com/three" }));
    eventually("a change within the document", || rig.url(tab).ends_with("/three")).await;
    host.go("t1", "third", "https://evil.test/");
    eventually("the allowlist", || host.cdp("Page.navigate").last().unwrap()["url"] == "about:blank").await;
    eventually("the blank page", || rig.url(tab) == "about:blank").await;

    // A demonstration records it.
    let demo = a.spawn("demonstrate", json!({ "tab": tab, "message": "Show me" }));
    eventually("the demonstration", || rig.relay.st().table_of(tab).has_handoff(tab)).await;
    host.go("t1", "fourth", "https://example.com/four");
    eventually("the fourth swap", || main_frame(&rig, tab) == "fourth").await;
    sleep(Duration::from_millis(20)).await;
    host.proceed().await;
    let shown = demo.await.unwrap().ok();
    assert_eq!(shown["steps"], json!([{ "kind": "navigation", "url": "https://example.com/four" }]));
}

#[tokio::test(start_paused = true)]
async fn a_blank_platform_is_asked_again_but_not_behind_a_dialog() {
    let (_rig, host, a) = alone().await;
    host.script().platform = "";
    let tab = a.open(json!({})).await;
    let ctx = a.ctx();
    let state = browse_page::state::tab(&ctx, tab).await.unwrap();
    let asked = || host.evaluated("navigator.platform");
    let page = state.page(&ctx).await.unwrap();
    assert_eq!((page.platform(), asked()), (None, 1));

    host.script().platform = "MacIntel";
    host.cdp_event("t1", "Page.javascriptDialogOpening", json!({ "type": "alert", "message": "Hi", "url": PAGE }));
    eventually("the dialog", || page.dialog().is_some()).await;
    assert_eq!((state.page(&ctx).await.unwrap().platform(), asked()), (None, 1));
    host.cdp_event("t1", "Page.javascriptDialogClosed", json!({ "result": true }));
    eventually("the dialog to close", || page.dialog().is_none()).await;
    assert_eq!(state.page(&ctx).await.unwrap().platform().as_deref(), Some("MacIntel"));
    state.page(&ctx).await.unwrap();
    assert_eq!(asked(), 2);
}

// ---- Handoff events ----

async fn poll(client: &Client, query: &str) -> Value {
    let (status, body) = client.http("GET", &format!("/events/handoff?{query}"), None).await;
    assert_eq!(status, 200, "{body}");
    body
}

fn outcome(body: &Value) -> &str {
    assert_eq!(body["truncated"], false, "{body}");
    body["events"][0]["data"]["outcome"].as_str().unwrap_or_else(|| panic!("{body}"))
}

#[tokio::test]
async fn a_handoff_id_delivers_its_event_without_a_session() {
    let (rig, host, a) = alone().await;
    let (anyone, tab) = (rig.nobody(), a.open(json!({})).await);
    let shared = format!("{}:0", rig.relay.instance_id);
    let scope = format!("{}-p{}", rig.relay.instance_id, rig.pane("a").unwrap());

    // Finished before anyone asked.
    let id = a.handoff(tab).await;
    host.proceed().await;
    eventually("the outcome", || rig.relay.st().ring_of(tab).seq == 1).await;
    let body = poll(&anyone, &format!("handoffId={id}")).await;
    assert_eq!((outcome(&body), &body["cursor"]), ("continued", &json!(format!("{scope}:1"))));
    // Replayed from just before it, as a resuming stream does.
    let (prefix, seq) = crate::parse_handoff_cursor(body["cursor"].as_str().unwrap()).unwrap();
    assert_eq!(poll(&anyone, &format!("handoffId={id}&tab={tab}&cursor={prefix}:{}", seq - 1)).await, body);
    assert_eq!(poll(&anyone, &format!("handoffId={id}&cursor={scope}:1")).await["events"], json!([]));
    assert_eq!(poll(&anyone, &format!("handoffId={id}&tab={}", tab + 1)).await["events"], json!([]));

    // Finished while waiting.
    for (n, cursor) in [(2, String::new()), (3, format!("&cursor={scope}:0")), (4, format!("&cursor={shared}"))] {
        let id = a.handoff(tab).await;
        let waiting = poll(&anyone, &format!("handoffId={id}{cursor}")).await;
        let expect = if cursor.contains("-p") { format!("{scope}:0") } else { shared.clone() };
        assert_eq!(waiting, json!({ "cursor": expect, "truncated": false, "events": [] }));
        let query = format!("handoffId={id}{cursor}&waitMs=15000");
        let began = Instant::now();
        let (body, ()) = tokio::join!(poll(&anyone, &query), async {
            sleep(Duration::from_millis(30)).await;
            rig.relay.finish_handoff(tab, "continued");
        });
        assert!(began.elapsed() < Duration::from_secs(10), "woken");
        assert_eq!((outcome(&body), &body["cursor"]), ("continued", &json!(format!("{scope}:{n}"))));
    }

    // Closed with its session.
    let id = a.handoff(tab).await;
    let query = format!("handoffId={id}&cursor={scope}:4&waitMs=15000");
    let (body, ()) = tokio::join!(poll(&anyone, &query), async {
        sleep(Duration::from_millis(30)).await;
        host.sync(true, json!({})).await;
    });
    assert_eq!((outcome(&body), &body["cursor"]), ("closed", &json!(format!("{scope}:5"))));
    assert_eq!(poll(&anyone, &format!("handoffId={id}&cursor={scope}:4")).await, body);
}

#[tokio::test]
async fn streams_without_a_handoff_id_reveal_nothing_of_other_panes() {
    let rig = Rig::new().await;
    let _host = rig.host(json!({ "a": "a", "b": "b" })).await;
    let (a, b, anyone) = (rig.client("a"), rig.client("b"), rig.nobody());
    let (mine, theirs) = (a.open(json!({})).await, b.open(json!({})).await);
    let shared = |seq: u64| format!("{}:{seq}", rig.relay.instance_id);
    let scope = format!("{}-p{}", rig.relay.instance_id, rig.pane("a").unwrap());

    rig.relay.record_handoff_event("s1".into(), 7, "continued");
    rig.relay.record_handoff_event("keep".into(), mine, "continued");
    for i in 0..300 {
        rig.relay.record_handoff_event(format!("f{i}"), theirs, "continued");
    }
    assert_eq!(poll(&anyone, &format!("cursor={}", shared(0))).await["events"].as_array().unwrap().len(), 1, "not evicted");
    assert_eq!(outcome(&poll(&anyone, "handoffId=keep").await), "continued");

    let quiet = json!({ "cursor": shared(1), "truncated": false, "events": [] });
    for outsider in [&anyone, &b, &rig.other("claude-code", Some("a"))] {
        assert_eq!(poll(outsider, &format!("tab={mine}")).await, quiet);
        assert_eq!(poll(outsider, &format!("tab={mine}&cursor={}&waitMs=20", shared(1))).await, quiet);
        assert_eq!(poll(outsider, "handoffId=guess").await, quiet);
        let stale = poll(outsider, &format!("tab={mine}&cursor={scope}:0")).await;
        assert_eq!(stale, json!({ "cursor": shared(1), "truncated": true, "events": [] }));
        assert_eq!(poll(outsider, &format!("tab={mine}&cursor={}-p999999999:0", rig.relay.instance_id)).await, stale);
    }
    assert_eq!(outcome(&poll(&a, &format!("tab={mine}&cursor={scope}:0")).await), "continued");
}

#[tokio::test]
async fn a_busy_pane_keeps_the_relay_awake() {
    let (rig, _host, a) = alone().await;
    let tab = a.open(json!({})).await;
    assert!(rig.handle.idle(Duration::ZERO));
    a.view().set_busy(tab, "network", true);
    assert!(!rig.handle.idle(Duration::ZERO));
    a.view().set_busy(tab, "network", false);
    let id = a.handoff(tab).await;
    assert!(!rig.handle.idle(Duration::ZERO));
    assert_eq!(a.ok("handoff", json!({ "tab": tab, "action": "cancel", "handoffId": id })).await["outcome"], "cancelled");
    eventually("idle again", || rig.handle.idle(Duration::ZERO)).await;
    crate::serve::reap_idle(&rig.relay, Some(Duration::ZERO)).await;
    assert!(rig.has(tab), "in-app tabs are never reaped");
}
