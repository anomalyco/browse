//! Focus emulation policy: skipped on read-only tabs and inspection-only CDP commands, enabled for interactive input,
//! held across short pauses on agent-owned tabs, dropped on handoff/detach, and re-asserted on prerender swaps.

use super::*;

fn start_call(relay: &Arc<crate::relay::Relay>, id: u64, tab: i64) -> tokio::task::JoinHandle<()> {
    let task = tokio::spawn(async { std::future::pending::<()>().await });
    relay.call_started(id, task.abort_handle(), None, None, true);
    relay.st().calls.running.get_mut(&id).unwrap().tabs.insert(tab);
    task
}

fn focus_commands_for(seen: &Seen, tab: i64) -> Vec<bool> {
    seen.cdp("Emulation.setFocusEmulationEnabled")
        .into_iter()
        .filter(|c| c["params"]["tabId"] == tab)
        .map(|c| c["params"]["params"]["enabled"] == json!(true))
        .collect()
}

#[tokio::test]
async fn read_only_tab_and_inspection_commands_do_not_enable_focus_emulation() {
    let (h, seen, _events) = connected("profile-focus-readonly", 810).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // A read-only tab never enables focus emulation, even when busy or calling focus_for_call directly.
    let ro = browser.open_tab(Some("about:blank"), &TabOptions { read_only: true, ..TabOptions::default() }).await.unwrap().tab;
    let ro_cdp = browser.cdp(ro).await.unwrap();
    let ro_before = focus_commands_for(&seen, ro).len();
    browser.set_busy(ro, "work", true);
    relay.focus_for_call(ro).await;
    for (method, params) in [
        ("Runtime.evaluate", json!({ "expression": "1" })),
        ("Runtime.callFunctionOn", json!({ "functionDeclaration": "() => 1", "executionContextId": 1 })),
        ("Accessibility.getFullAXTree", json!({})),
        ("Page.captureScreenshot", json!({})),
    ] {
        ro_cdp.send(method, params, None).await.unwrap();
    }
    assert!(!relay.st().tabs[&ro].is_focused());
    assert_eq!(focus_commands_for(&seen, ro).len(), ro_before, "read-only tab must not send setFocusEmulationEnabled");
    browser.set_busy(ro, "work", false);

    // On a writable tab, snapshot/eval/screenshot/pdf CDP commands still leave focus emulation off.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let before = focus_commands_for(&seen, tab).len();
    browser.set_busy(tab, "work", true);
    for (method, params) in [
        ("Page.getFrameTree", json!({})),
        ("Page.createIsolatedWorld", json!({ "frameId": format!("T{tab}"), "worldName": "browse" })),
        ("Runtime.callFunctionOn", json!({ "functionDeclaration": "() => 1", "executionContextId": 1 })),
        ("Runtime.evaluate", json!({ "expression": "document.title" })),
        ("Accessibility.getFullAXTree", json!({})),
        ("DOM.getDocument", json!({})),
        ("Page.captureScreenshot", json!({})),
        ("Page.printToPDF", json!({})),
    ] {
        cdp.send(method, params, None).await.unwrap();
    }
    assert!(!relay.st().tabs[&tab].is_focused());
    assert_eq!(focus_commands_for(&seen, tab).len(), before, "inspection-only CDP commands must not toggle focus emulation");

    // Interactive Input.* enables focus emulation before the input command goes out.
    let from = seen.0.lock().unwrap().len();
    cdp.send(
        "Input.dispatchMouseEvent",
        json!({ "type": "mousePressed", "x": 5, "y": 5, "button": "left", "clickCount": 1 }),
        None,
    )
    .await
    .unwrap();
    assert!(relay.st().tabs[&tab].is_focused());
    assert_eq!(&focus_commands_for(&seen, tab)[before..], &[true]);
    let sent: Vec<String> = seen
        .0
        .lock()
        .unwrap()
        .iter()
        .skip(from)
        .filter(|c| c["method"] == "debugger.sendCommand" && c["params"]["tabId"] == tab)
        .filter_map(|c| c["params"]["method"].as_str().map(str::to_string))
        .collect();
    assert_eq!(sent, vec!["Emulation.setFocusEmulationEnabled", "Input.dispatchMouseEvent"]);
}

#[tokio::test]
async fn two_calls_over_two_seconds_apart_do_not_flap_agent_tab_focus() {
    let (h, seen, _events) = connected("profile-focus-no-flap", 820).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let before = focus_commands_for(&seen, tab).len();

    let call1 = start_call(&relay, 1, tab);
    cdp.send(
        "Input.dispatchMouseEvent",
        json!({ "type": "mousePressed", "x": 5, "y": 5, "button": "left", "clickCount": 1 }),
        None,
    )
    .await
    .unwrap();
    assert!(relay.st().tabs[&tab].is_focused());
    relay.call_finished(1);
    call1.abort();

    // Also start and finish an interactive call on a user-lent tab so both idle paths are exercised in one wait.
    let lent = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    relay.st().tabs.get_mut(&lent).unwrap().owner = crate::relay::Owner::User;
    let lent_cdp = browser.cdp(lent).await.unwrap();
    let lent_before = focus_commands_for(&seen, lent).len();
    let call_lent = start_call(&relay, 2, lent);
    lent_cdp
        .send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None)
        .await
        .unwrap();
    assert!(relay.st().tabs[&lent].is_focused());
    relay.call_finished(2);
    call_lent.abort();

    // Wait 2.2 s (past the 1.5 s presentation idle delay).
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(!relay.st().tab_busy(tab));
    assert!(relay.st().tabs[&tab].is_focused(), "agent-owned tab must keep focus emulation across a 2.2 s pause");

    let call2 = start_call(&relay, 3, tab);
    cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    relay.call_finished(3);
    call2.abort();
    assert_eq!(&focus_commands_for(&seen, tab)[before..], &[true], "agent-owned tab must not flap focus between calls");

    // The lent tab releases focus emulation after the short idle delay.
    eventually_within("lent tab drops focus after idle", Duration::from_secs(5), || {
        !relay.st().tabs[&lent].is_focused() && focus_commands_for(&seen, lent).get(lent_before..) == Some(&[true, false][..])
    })
    .await;
}

#[tokio::test]
async fn handoff_and_detach_release_held_focus_emulation() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-focus-release", 830, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // Handoff releases focus held during the post-call idle window.
    let tab1 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp1 = browser.cdp(tab1).await.unwrap();
    let call1 = start_call(&relay, 1, tab1);
    cdp1.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    relay.call_finished(1);
    call1.abort();
    assert!(relay.st().tabs[&tab1].is_focused());

    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move {
        handoff_relay.run_handoff(tab1, "Finish step", Duration::from_secs(30)).await
    });
    eventually("handoff clears held focus", || {
        relay.st().tabs.has_handoff(tab1)
            && !relay.st().tabs[&tab1].is_focused()
            && focus_commands_for(&seen, tab1).last() == Some(&false)
    })
    .await;
    let handoff_id = relay.st().tabs.handoff(tab1).unwrap().id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab1, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");

    // Detach clears focus held during the post-call idle window, and detach_tab drops the tab.
    let tab2 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp2 = browser.cdp(tab2).await.unwrap();
    let call2 = start_call(&relay, 2, tab2);
    cdp2.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    relay.call_finished(2);
    call2.abort();
    assert!(relay.st().tabs[&tab2].is_focused());

    // Refuse the immediate background reattach so tab2 stays detached as it does while protected UI remains open.
    answers.lock().unwrap().refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab2, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("debugger.detached clears held focus", || {
        relay.st().tabs.get(&tab2).is_some_and(|t| t.extension().is_some_and(|e| e.attach.is_detached()) && !t.is_focused())
    })
    .await;
    let detaches_before = seen.commands("debugger.detach").iter().filter(|c| c["params"]["tabId"] == tab2).count();
    relay.detach_tab(tab2, "test").await.unwrap();
    assert!(!relay.st().tabs.contains_key(&tab2));
    assert!(seen.commands("debugger.detach").iter().filter(|c| c["params"]["tabId"] == tab2).count() > detaches_before);
}

#[tokio::test]
async fn prerender_main_frame_swap_reasserts_focus_unless_waiting() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-focus-prerender", 840, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let opts = TabOptions { allowed_origins: Some(vec!["example.com".into()]), ..TabOptions::default() };
    let tab = browser.open_tab(None, &opts).await.unwrap().tab;

    browser.set_busy(tab, "work", true);
    relay.focus_for_call(tab).await;
    assert!(relay.st().tabs[&tab].is_focused());
    let before = focus_commands_for(&seen, tab).len();

    let (link, local, epoch) = {
        let st = relay.st();
        let (link, local) = st.browser_tab(tab).unwrap();
        (link, local, st.tabs[&tab].attachment_epoch)
    };

    // Swapping in a prerendered main frame re-asserts focus emulation while focused and not in handoff.
    urls.lock()
        .unwrap()
        .frame_trees
        .insert(tab, json!({ "frameTree": { "frame": { "id": "PRERENDER-1", "url": "https://example.com/next" } } }));
    relay.look_up_main_frame(&link, tab, local, epoch, None);
    eventually("prerender swap reasserts focus", || {
        relay.st().tabs[&tab].main_frame.as_deref() == Some("PRERENDER-1")
            && focus_commands_for(&seen, tab).get(before..) == Some(&[true][..])
    })
    .await;

    // An unchanged main frame does not send a redundant setFocusEmulationEnabled.
    let after_swap = focus_commands_for(&seen, tab).len();
    let lookups_before = seen.cdp("Page.getFrameTree").len();
    relay.st().tabs.get_mut(&tab).unwrap().extension_mut().unwrap().frame_lookup = true;
    relay.look_up_main_frame(&link, tab, local, epoch, None);
    eventually("same-frame lookup finishes", || {
        seen.cdp("Page.getFrameTree").len() > lookups_before && relay.st().tabs[&tab].extension().is_some_and(|e| !e.frame_lookup)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(focus_commands_for(&seen, tab).len(), after_swap, "unchanged main frame must not reassert focus");

    // During a handoff, a prerender swap updates main_frame without re-enabling focus emulation.
    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Complete check", Duration::from_secs(30)).await
    });
    eventually("handoff disables focus", || {
        relay.st().tabs.has_handoff(tab) && focus_commands_for(&seen, tab).last() == Some(&false)
    })
    .await;
    let during_handoff = focus_commands_for(&seen, tab).len();
    urls.lock()
        .unwrap()
        .frame_trees
        .insert(tab, json!({ "frameTree": { "frame": { "id": "PRERENDER-2", "url": "https://example.com/after" } } }));
    relay.look_up_main_frame(&link, tab, local, epoch, None);
    eventually("handoff prerender swap updates main_frame", || {
        relay.st().tabs[&tab].main_frame.as_deref() == Some("PRERENDER-2")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(focus_commands_for(&seen, tab).len(), during_handoff, "prerender swap during handoff must not reassert focus");

    let handoff_id = relay.st().tabs.handoff(tab).unwrap().id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");
}

#[tokio::test]
async fn unrestricted_focused_tab_reasserts_focus_on_prerender_lifecycle_event() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-focus-prerender-open", 845, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let lifecycle = |frame: &str| {
        json!({
            "method": "debugger.event",
            "params": { "tabId": tab, "method": "Page.lifecycleEvent", "params": { "frameId": frame, "name": "load" } }
        })
    };

    // An unfocused unrestricted tab does not look up the frame tree on an unannounced frame.
    let lookups_before = seen.cdp("Page.getFrameTree").len();
    events.send(lifecycle("UNFOCUSED-FRAME")).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(seen.cdp("Page.getFrameTree").len(), lookups_before);

    // Once focused, a Page.lifecycleEvent naming a swapped-in prerendered frame (without frameNavigated) triggers
    // the frame-tree lookup and re-asserts focus emulation even with no allowedOrigins configured.
    browser.set_busy(tab, "work", true);
    relay.focus_for_call(tab).await;
    assert!(relay.st().tabs[&tab].is_focused());
    let before = focus_commands_for(&seen, tab).len();
    urls.lock()
        .unwrap()
        .frame_trees
        .insert(tab, json!({ "frameTree": { "frame": { "id": "PRERENDER-OPEN", "url": "https://example.com/prerendered" } } }));
    events.send(lifecycle("PRERENDER-OPEN")).unwrap();
    eventually("unrestricted prerender lifecycleEvent reasserts focus", || {
        relay.st().tabs[&tab].main_frame.as_deref() == Some("PRERENDER-OPEN")
            && focus_commands_for(&seen, tab).get(before..) == Some(&[true][..])
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_input_waits_for_in_flight_focus_enable_without_overtaking() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = connected_with_urls("profile-focus-order", 850, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    browser.set_busy(tab, "work", true);

    let hold = Arc::new(Notify::new());
    let hold_move = Arc::new(Notify::new());
    {
        let mut u = urls.lock().unwrap();
        u.hold_focus_enable.insert(tab, hold.clone());
        u.hold_mouse_move.insert(tab, hold_move.clone());
    }
    let before = focus_commands_for(&seen, tab).len();
    let from = seen.0.lock().unwrap().len();

    let cdp_move = cdp.clone();
    let move_task = tokio::spawn(async move {
        cdp_move
            .send("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": 10, "y": 20 }), None)
            .await
            .unwrap();
    });
    eventually("focus enable sent", || focus_commands_for(&seen, tab).len() == before + 1).await;

    let cdp_down = cdp.clone();
    let down_task = tokio::spawn(async move {
        cdp_down
            .send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": 10, "y": 20, "button": "left", "clickCount": 1 }),
                None,
            )
            .await
            .unwrap();
    });

    // While setFocusEmulationEnabled(true) is still awaiting its reply, neither mouseMoved nor mousePressed may go out,
    // and no duplicate enable may be sent.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mouse_while_held = seen.cdp("Input.dispatchMouseEvent").into_iter().filter(|c| c["params"]["tabId"] == tab).count();
    assert_eq!(mouse_while_held, 0, "mousePressed must wait for the in-flight focus enable");
    assert_eq!(focus_commands_for(&seen, tab).len(), before + 1, "only one focus enable should be sent");

    // Releasing focus enable lets mouseMoved enqueue, then immediately frees mousePressed without waiting for
    // mouseMoved's reply (which is still held).
    hold.notify_one();
    tokio::time::timeout(Duration::from_secs(5), down_task)
        .await
        .expect("mousePressed must not wait for mouseMoved's ACK")
        .unwrap();
    assert!(!move_task.is_finished(), "mouseMoved reply is still held");
    hold_move.notify_one();
    move_task.await.unwrap();
    assert!(relay.st().tabs[&tab].is_focused());

    let sent: Vec<String> = seen
        .0
        .lock()
        .unwrap()
        .iter()
        .skip(from)
        .filter(|c| c["method"] == "debugger.sendCommand" && c["params"]["tabId"] == tab)
        .filter_map(|c| {
            let method = c["params"]["method"].as_str()?;
            if method == "Input.dispatchMouseEvent" {
                Some(format!("{method}:{}", c["params"]["params"]["type"].as_str().unwrap_or("")))
            } else {
                Some(method.to_string())
            }
        })
        .collect();
    assert_eq!(
        sent,
        vec![
            "Emulation.setFocusEmulationEnabled",
            "Input.dispatchMouseEvent:mouseMoved",
            "Input.dispatchMouseEvent:mousePressed",
        ]
    );

    // Even after setFocusEmulationEnabled(true) commits, waiters stay held until the leader drops its enqueue guard.
    let guard_tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(guard_tab, "work", true);
    let guard = relay.focus_for_call(guard_tab).await;
    assert!(guard.is_some() && relay.st().tabs[&guard_tab].is_focused());
    let r_wait = relay.clone();
    let blocked = tokio::spawn(async move {
        let _ = r_wait.focus_for_call(guard_tab).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!blocked.is_finished(), "waiter must stay blocked until the leader drops its enqueue guard");
    drop(guard);
    tokio::time::timeout(Duration::from_secs(5), blocked).await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelled_or_failed_focus_enable_leaves_unfocused_and_lets_waiters_retry() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = connected_with_urls("profile-focus-retry", 855, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // Cancelling the leader while it waits on focus_lock (before any RPC) leaves focus off and lets a waiter retry.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(tab, "work", true);
    let before = focus_commands_for(&seen, tab).len();
    let focus_lock = relay.st().tabs[&tab].extension().unwrap().focus_lock.clone();
    let held = focus_lock.lock_owned().await;

    let r_leader = relay.clone();
    let leader = tokio::spawn(async move {
        let _ = r_leader.focus_for_call(tab).await;
    });
    eventually("leader registers in-flight enable", || {
        relay.st().tabs[&tab].extension().is_some_and(|e| e.focus_enabling.is_some())
    })
    .await;
    assert!(!relay.st().tabs[&tab].is_focused(), "focus must not be committed before enable succeeds");
    assert_eq!(focus_commands_for(&seen, tab).len(), before);

    let r_waiter = relay.clone();
    let waiter = tokio::spawn(async move {
        let _ = r_waiter.focus_for_call(tab).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!waiter.is_finished());

    leader.abort();
    let _ = leader.await;
    assert!(!relay.st().tabs[&tab].is_focused(), "cancelled leader must not leave focused = true");
    assert_eq!(focus_commands_for(&seen, tab).len(), before, "no enable RPC while focus_lock is held");

    drop(held);
    tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();
    assert!(relay.st().tabs[&tab].is_focused(), "waiter must retry and commit focus after leader cancellation");
    assert_eq!(&focus_commands_for(&seen, tab)[before..], &[true]);

    // An RPC error leaves focused = false and lets a concurrent waiter retry on the same attachment.
    let tab2 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(tab2, "work", true);
    let before2 = focus_commands_for(&seen, tab2).len();
    let hold = Arc::new(Notify::new());
    {
        let mut u = urls.lock().unwrap();
        u.hold_focus_enable.insert(tab2, hold.clone());
        u.fail_focus_enable.insert(tab2, "focus emulation temporarily unavailable".into());
    }
    let r1 = relay.clone();
    let t1 = tokio::spawn(async move {
        let guard = r1.focus_for_call(tab2).await;
        assert!(!r1.st().tabs[&tab2].is_focused(), "failed enable RPC must not commit focused = true");
        drop(guard);
    });
    eventually("first focus enable sent", || focus_commands_for(&seen, tab2).len() == before2 + 1).await;

    let r2 = relay.clone();
    let t2 = tokio::spawn(async move {
        let _ = r2.focus_for_call(tab2).await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!t2.is_finished());
    assert_eq!(focus_commands_for(&seen, tab2).len(), before2 + 1);

    hold.notify_one();
    tokio::time::timeout(Duration::from_secs(5), t1).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), t2).await.unwrap().unwrap();
    assert!(relay.st().tabs[&tab2].is_focused(), "waiter must retry and succeed after leader RPC error");
    assert_eq!(&focus_commands_for(&seen, tab2)[before2..], &[true, true]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selector_click_enables_focus_before_resolution_directly_and_in_execute() {
    let urls = TargetUrls::default();
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-test-{}", browse_core::rand::random_hex(6))));
    let options = ServeOptions { port: Some(0), paths: paths.clone(), version: "0.0.0-test".into(), ..ServeOptions::default() };
    let mut tools = crate::tools();
    tools.extend(browse_page::tools());
    let execute = browse_script::tools(&tools);
    tools.extend(execute);
    let h = Harness { handle: start(options, tools).await.unwrap(), paths };
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-focus-selector").await;
    let (seen, events) = fake_extension_with_urls(socket, 860, urls.clone());
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = h.handle.relay.clone();
    eventually("the browser to connect", || relay.st().connected()).await;
    let browser = h.handle.browser();

    let root_methods_since = |tab: i64, from: usize| -> Vec<String> {
        seen.0
            .lock()
            .unwrap()
            .iter()
            .skip(from)
            .filter(|c| c["method"] == "debugger.sendCommand" && c["params"]["tabId"] == tab && c["params"].get("sessionId").is_none())
            .filter_map(|c| c["params"]["method"].as_str().map(str::to_string))
            .collect()
    };

    // Direct selector click acquires focus emulation on its first root CDP command, before selector resolution.
    let tab1 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    urls.lock()
        .unwrap()
        .frame_trees
        .insert(tab1, json!({ "frameTree": { "frame": { "id": format!("T{tab1}"), "url": "https://example.com/" } } }));
    let before1 = focus_commands_for(&seen, tab1).len();
    let _ = tool(&relay, "eval", json!({ "tab": tab1, "expression": "1" })).await;
    assert!(!relay.st().tabs[&tab1].is_focused());
    assert_eq!(focus_commands_for(&seen, tab1).len(), before1, "eval must not enable focus emulation");

    let from1 = seen.0.lock().unwrap().len();
    let _ = tool(&relay, "click", json!({ "tab": tab1, "selector": "#missing", "timeout": 100 })).await;
    let sent1 = root_methods_since(tab1, from1);
    assert_eq!(sent1.first().map(String::as_str), Some("Emulation.setFocusEmulationEnabled"), "got {sent1:?}");
    assert!(sent1.len() >= 2, "expected selector resolution command after focus enable, got {sent1:?}");
    assert_eq!(&focus_commands_for(&seen, tab1)[before1..], &[true]);
    assert!(relay.st().tabs[&tab1].is_focused());

    // Inside execute, inspection-only sub-tools leave focus off, while an interactive sub-tool enables focus before
    // its first root CDP command (selector resolution).
    let tab2 = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    urls.lock()
        .unwrap()
        .frame_trees
        .insert(tab2, json!({ "frameTree": { "frame": { "id": format!("T{tab2}"), "url": "https://example.com/" } } }));
    let before2 = focus_commands_for(&seen, tab2).len();
    let ro_exec = tool(
        &relay,
        "execute",
        json!({ "tab": tab2, "code": "try { await browse.eval({ expression: '1' }); } catch (_) {} return 'ok'" }),
    )
    .await;
    assert!(!ro_exec.is_error, "{}", tool_text(&ro_exec));
    assert!(!relay.st().tabs[&tab2].is_focused());
    assert_eq!(focus_commands_for(&seen, tab2).len(), before2, "read-only execute must not enable focus emulation");

    let from2 = seen.0.lock().unwrap().len();
    let click_exec = tool(
        &relay,
        "execute",
        json!({ "tab": tab2, "code": "try { await browse.click({ selector: '#missing', timeout: 100 }); } catch (_) {} return 'ok'" }),
    )
    .await;
    assert!(!click_exec.is_error, "{}", tool_text(&click_exec));
    let sent2 = root_methods_since(tab2, from2);
    assert_eq!(sent2.first().map(String::as_str), Some("Emulation.setFocusEmulationEnabled"), "got {sent2:?}");
    assert!(sent2.len() >= 2, "expected selector resolution command after focus enable, got {sent2:?}");
    assert_eq!(&focus_commands_for(&seen, tab2)[before2..], &[true]);
    assert!(relay.st().tabs[&tab2].is_focused());

    // A cold `execute` navigation (`page.goto` / `page.goBack`, which bypasses `check_input`) also acquires focus
    // emulation on its very first root CDP command, before cold-driver setup or `Page.getNavigationHistory`.
    for code in [
        "try { await page.goto('https://example.com/next', { timeout: 100 }); } catch (_) {} return 'ok'",
        "try { await page.goBack({ timeout: 100 }); } catch (_) {} return 'ok'",
    ] {
        let cold = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
        urls.lock()
            .unwrap()
            .frame_trees
            .insert(cold, json!({ "frameTree": { "frame": { "id": format!("T{cold}"), "url": "https://example.com/" } } }));
        let before = focus_commands_for(&seen, cold).len();
        let from = seen.0.lock().unwrap().len();
        let out = tool(&relay, "execute", json!({ "tab": cold, "code": code })).await;
        assert!(!out.is_error, "{}", tool_text(&out));
        let sent = root_methods_since(cold, from);
        assert_eq!(sent.first().map(String::as_str), Some("Emulation.setFocusEmulationEnabled"), "{code}: got {sent:?}");
        assert!(sent.len() >= 2, "{code}: expected driver/navigation command after focus enable, got {sent:?}");
        assert_eq!(&focus_commands_for(&seen, cold)[before..], &[true], "{code}");
        assert!(relay.st().tabs[&cold].is_focused(), "{code}");
    }
}

#[tokio::test]
async fn stale_idle_timer_does_not_clear_focus_after_attachment_change() {
    let (h, seen, _events) = connected("profile-focus-idle-fence", 870).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    let mut tracked = Vec::new();
    for id in [1u64, 2u64] {
        let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
        relay.st().tabs.get_mut(&tab).unwrap().owner = crate::relay::Owner::User;
        let cdp = browser.cdp(tab).await.unwrap();
        let before = focus_commands_for(&seen, tab).len();
        let call = start_call(&relay, id, tab);
        cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
        assert!(relay.st().tabs[&tab].is_focused());
        relay.call_finished(id);
        call.abort();
        tracked.push((tab, before));
    }
    let (tab_epoch, before_epoch) = tracked[0];
    let (tab_lock, before_lock) = tracked[1];

    // Simulate a replacement attachment on the same tab id: bumped attachment_epoch on one, new focus_lock
    // (ExtensionTab identity) on the other, without changing idle_epoch.
    {
        let mut st = relay.st();
        let next = st.next_epoch();
        st.tabs.get_mut(&tab_epoch).unwrap().attachment_epoch = next;
        st.tabs.get_mut(&tab_lock).unwrap().extension_mut().unwrap().focus_lock = Arc::new(tokio::sync::Mutex::new(()));
    }

    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(relay.st().tabs[&tab_epoch].is_focused(), "stale idle timer must not clear focus after attachment_epoch change");
    assert!(relay.st().tabs[&tab_lock].is_focused(), "stale idle timer must not clear focus on a new ExtensionTab");
    assert_eq!(&focus_commands_for(&seen, tab_epoch)[before_epoch..], &[true]);
    assert_eq!(&focus_commands_for(&seen, tab_lock)[before_lock..], &[true]);
}

#[tokio::test]
async fn crash_recovery_clears_held_focus_and_reasserts_keep_visible() {
    let (h, seen, events) = connected("profile-focus-crash", 880).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let event = |tab: i64, method: &str| {
        json!({ "method": "debugger.event", "params": { "tabId": tab, "method": method, "params": {} } })
    };

    // Normal agent-owned tab holding focus after a finished call: crash + reload bumps attachment_epoch (invalidating
    // pending idle timers), so held focus is cleared and disabled on the reloaded renderer.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let before = focus_commands_for(&seen, tab).len();
    let call1 = start_call(&relay, 1, tab);
    cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    relay.call_finished(1);
    call1.abort();
    assert!(relay.st().tabs[&tab].is_focused());
    let epoch_before = relay.st().tabs[&tab].attachment_epoch;

    events.send(event(tab, "Inspector.targetCrashed")).unwrap();
    eventually("tab marked crashed", || relay.st().tabs.is_crashed(tab)).await;
    events.send(event(tab, "Inspector.targetReloadedAfterCrash")).unwrap();
    eventually("crash recovery clears held focus", || {
        let st = relay.st();
        !st.tabs.is_crashed(tab)
            && st.tabs[&tab].attachment_epoch != epoch_before
            && !st.tabs[&tab].is_focused()
            && focus_commands_for(&seen, tab).get(before..) == Some(&[true, false][..])
    })
    .await;

    // A subsequent interactive call re-enables focus emulation on the recovered tab.
    let call2 = start_call(&relay, 2, tab);
    cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "b" }), None).await.unwrap();
    relay.call_finished(2);
    call2.abort();
    assert!(relay.st().tabs[&tab].is_focused());
    assert_eq!(&focus_commands_for(&seen, tab)[before..], &[true, false, true]);

    // A keepVisible agent-owned tab retains focus and re-asserts it on the reloaded renderer.
    let kv = browser.open_tab(Some("about:blank"), &TabOptions { keep_visible: true, ..TabOptions::default() }).await.unwrap().tab;
    let kv_cdp = browser.cdp(kv).await.unwrap();
    let kv_before = focus_commands_for(&seen, kv).len();
    let call3 = start_call(&relay, 3, kv);
    kv_cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    relay.call_finished(3);
    call3.abort();
    assert!(relay.st().tabs[&kv].is_focused());

    events.send(event(kv, "Inspector.targetCrashed")).unwrap();
    eventually("keepVisible tab marked crashed", || relay.st().tabs.is_crashed(kv)).await;
    events.send(event(kv, "Inspector.targetReloadedAfterCrash")).unwrap();
    eventually("keepVisible tab reasserts focus on recovery", || {
        !relay.st().tabs.is_crashed(kv)
            && relay.st().tabs[&kv].is_focused()
            && focus_commands_for(&seen, kv).get(kv_before..) == Some(&[true, true][..])
    })
    .await;
}

#[tokio::test]
async fn cancelling_or_timing_out_dispatched_focus_enable_sends_compensating_disable() {
    let urls = TargetUrls::default();
    let (h, seen, _events) = connected_with_urls("profile-focus-compensate", 890, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // Pre-dispatch cancel (sole sender aborted while waiting on focus_lock) sends neither enable nor disable.
    let pre = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(pre, "work", true);
    let pre_before = focus_commands_for(&seen, pre).len();
    let focus_lock = relay.st().tabs[&pre].extension().unwrap().focus_lock.clone();
    let held = focus_lock.lock_owned().await;
    let r_pre = relay.clone();
    let pre_task = tokio::spawn(async move {
        let _ = r_pre.focus_for_call(pre).await;
    });
    eventually("pre-dispatch leader registered", || {
        relay.st().tabs[&pre].extension().is_some_and(|e| e.focus_enabling.is_some())
    })
    .await;
    pre_task.abort();
    let _ = pre_task.await;
    drop(held);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!relay.st().tabs[&pre].is_focused());
    assert_eq!(&focus_commands_for(&seen, pre)[pre_before..], &[] as &[bool], "pre-dispatch cancel must not send enabled: false");

    // Post-dispatch cancel (sole sender aborted after enabled: true is sent, before its reply) sends enabled: false.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    browser.set_busy(tab, "work", true);
    let before = focus_commands_for(&seen, tab).len();
    let hold = Arc::new(Notify::new());
    urls.lock().unwrap().hold_focus_enable.insert(tab, hold.clone());
    let sender = tokio::spawn(async move {
        let _ = cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await;
    });
    eventually("focus enable dispatched", || focus_commands_for(&seen, tab).get(before..) == Some(&[true][..])).await;
    sender.abort();
    let _ = sender.await;
    assert!(!relay.st().tabs[&tab].is_focused());
    eventually("compensating focus disable sent after cancel", || {
        focus_commands_for(&seen, tab).get(before..) == Some(&[true, false][..])
    })
    .await;
    hold.notify_one();
    assert!(!relay.st().tabs[&tab].is_focused());
    assert!(seen.cdp("Input.dispatchKeyEvent").into_iter().all(|c| c["params"]["tabId"] != tab));

    // A 3 s timeout on setFocusEmulationEnabled(true) also sends a compensating enabled: false.
    let slow = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(slow, "work", true);
    let slow_before = focus_commands_for(&seen, slow).len();
    let slow_hold = Arc::new(Notify::new());
    urls.lock().unwrap().hold_focus_enable.insert(slow, slow_hold.clone());
    let guard = tokio::time::timeout(Duration::from_secs(6), relay.focus_for_call(slow)).await.expect("focus enable times out");
    assert!(!relay.st().tabs[&slow].is_focused());
    drop(guard);
    eventually("compensating focus disable sent after timeout", || {
        focus_commands_for(&seen, slow).get(slow_before..) == Some(&[true, false][..])
    })
    .await;
    slow_hold.notify_one();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_starting_during_focus_enable_blocks_queued_writable_commands() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-focus-handoff-race", 895, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // Warm, unfocused tab with a driver already attached.
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let driver = browser.tab_driver(tab).await.unwrap();
    let cdp = browser.cdp(tab).await.unwrap();
    browser.set_busy(tab, "work", true);
    assert!(!relay.st().tabs[&tab].is_focused());

    let before = focus_commands_for(&seen, tab).len();
    let hold = Arc::new(Notify::new());
    urls.lock().unwrap().hold_focus_enable.insert(tab, hold.clone());

    let cdp_back = cdp.clone();
    let back_task = tokio::spawn(async move {
        cdp_back.send("Page.navigateToHistoryEntry", json!({ "entryId": 1 }), None).await
    });
    eventually("focus enable sent", || focus_commands_for(&seen, tab).len() == before + 1).await;

    // Concurrent reload and key input pass GuardedTabDriver's check by numeric tab ID, then wait on focus_for_call.
    let reload_driver = browser.tab_driver(tab).await.unwrap();
    let reload_task = tokio::spawn(async move { reload_driver.reload(false).await });
    let key_driver = browser.tab_driver(tab).await.unwrap();
    let key_task = tokio::spawn(async move {
        key_driver
            .key(browse_core::KeyEvent {
                down: true,
                key: "a".into(),
                code: "KeyA".into(),
                text: "a".into(),
                modifiers: browse_core::Modifiers::default(),
                mac: false,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!back_task.is_finished() && !reload_task.is_finished() && !key_task.is_finished());

    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Sign in", Duration::from_secs(30)).await
    });
    eventually("handoff active", || relay.st().tabs.has_handoff(tab)).await;

    hold.notify_one();
    let back_err = tokio::time::timeout(Duration::from_secs(5), back_task).await.unwrap().unwrap().unwrap_err().to_string();
    let reload_err = tokio::time::timeout(Duration::from_secs(5), reload_task).await.unwrap().unwrap().unwrap_err().to_string();
    let key_err = tokio::time::timeout(Duration::from_secs(5), key_task).await.unwrap().unwrap().unwrap_err().to_string();
    assert!(back_err.contains("browse blocked Page.navigateToHistoryEntry: a handoff is waiting on the user in this tab"), "{back_err}");
    assert!(reload_err.contains("browse blocked Page.reload: a handoff is waiting on the user in this tab"), "{reload_err}");
    assert!(key_err.contains("browse blocked Input.dispatchKeyEvent: a handoff is waiting on the user in this tab"), "{key_err}");

    for method in ["Page.navigateToHistoryEntry", "Page.reload", "Input.dispatchKeyEvent"] {
        assert!(seen.cdp(method).into_iter().all(|c| c["params"]["tabId"] != tab), "{method} must not reach the extension during handoff");
    }
    assert!(!relay.st().tabs[&tab].is_focused());
    eventually("focus emulation disabled after handoff", || focus_commands_for(&seen, tab).last() == Some(&false)).await;

    // Inspection commands and answering a blocking JS dialog remain allowed during the handoff.
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
    driver.answer_dialog(true, None).await.unwrap();

    let handoff_id = relay.st().tabs.handoff(tab).unwrap().id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");
}

#[tokio::test]
async fn focus_enable_not_enqueued_during_handoff_or_stale_epoch() {
    let (h, seen, events) = connected("profile-focus-enqueue-fence", 900).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    browser.set_busy(tab, "work", true);
    let before = focus_commands_for(&seen, tab).len();
    let (link, local, stale_epoch) = {
        let st = relay.st();
        let (link, local) = st.browser_tab(tab).unwrap();
        (link, local, st.tabs[&tab].attachment_epoch)
    };

    // Epoch changing while focus_for_call waits on focus_lock skips enqueue with no compensating disable.
    let focus_lock = relay.st().tabs[&tab].extension().unwrap().focus_lock.clone();
    let held = focus_lock.lock_owned().await;
    let r_epoch = relay.clone();
    let epoch_task = tokio::spawn(async move { let _ = r_epoch.focus_for_call(tab).await; });
    eventually("focus leader registered", || relay.st().tabs[&tab].extension().is_some_and(|e| e.focus_enabling.is_some())).await;
    let current_epoch = {
        let mut st = relay.st();
        let next = st.next_epoch();
        st.tabs.get_mut(&tab).unwrap().attachment_epoch = next;
        next
    };
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), epoch_task).await.unwrap().unwrap();

    // Enqueue-lock fence also refuses a stale attachment_epoch before link.enqueue.
    let stale_err = relay
        .debugger_on_inner(
            &link, tab, local, Some(stale_epoch), None, "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }), Some(Duration::from_secs(3)), None, true,
        )
        .await
        .unwrap_err();
    assert!(matches!(stale_err, crate::link::RpcError::Closed { interrupted: false, .. }), "{stale_err:?}");

    // Active handoff refuses enabled: true under the same enqueue lock and leaves focus off.
    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move { handoff_relay.run_handoff(tab, "Sign in", Duration::from_secs(30)).await });
    eventually("handoff active", || relay.st().tabs.has_handoff(tab)).await;
    let handoff_err = relay
        .debugger_on_inner(
            &link, tab, local, Some(current_epoch), None, "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": true }), Some(Duration::from_secs(3)), None, true,
        )
        .await
        .unwrap_err();
    assert!(matches!(handoff_err, crate::link::RpcError::Wire { kind: browse_core::WireError::Protocol { .. }, .. }), "{handoff_err:?}");
    assert!(handoff_err.to_string().contains("browse blocked Emulation.setFocusEmulationEnabled: a handoff is waiting on the user in this tab"), "{handoff_err}");
    assert!(relay.focus_for_call(tab).await.is_none());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!relay.st().tabs[&tab].is_focused());
    assert_eq!(&focus_commands_for(&seen, tab)[before..], &[] as &[bool]);

    let handoff_id = relay.st().tabs.handoff(tab).unwrap().id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drag_handoff_during_initial_move_refuses_press_and_disarms_intercept() {
    let urls = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-focus-drag-handoff", 905, urls.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(Some("about:blank"), &TabOptions::default()).await.unwrap().tab;
    let driver = browser.tab_driver(tab).await.unwrap();
    let cdp = browser.cdp(tab).await.unwrap();
    browser.set_busy(tab, "work", true);

    let hold_move = Arc::new(Notify::new());
    urls.lock().unwrap().hold_mouse_move.insert(tab, hold_move.clone());
    let drag_task = tokio::spawn(async move {
        driver.drag((10.0, 20.0), (80.0, 90.0), &[], browse_core::Modifiers::default()).await
    });
    eventually("drag initial mouseMoved sent", || {
        seen.cdp("Input.dispatchMouseEvent")
            .into_iter()
            .any(|c| c["params"]["tabId"] == tab && c["params"]["params"]["type"] == "mouseMoved")
    })
    .await;

    let handoff_relay = relay.clone();
    let handoff_task = tokio::spawn(async move { handoff_relay.run_handoff(tab, "Sign in", Duration::from_secs(30)).await });
    eventually("handoff active", || relay.st().tabs.has_handoff(tab)).await;

    hold_move.notify_one();
    match tokio::time::timeout(Duration::from_secs(5), drag_task).await.unwrap().unwrap() {
        browse_core::DragDelivery::NotSent(err) => {
            assert!(err.to_string().contains("browse blocked Input.dispatchMouseEvent: a handoff is waiting on the user in this tab"), "{err}");
        }
        other => panic!("expected drag press refused as NotSent, got {other:?}"),
    }
    assert!(
        seen.cdp("Input.dispatchMouseEvent")
            .into_iter()
            .all(|c| c["params"]["tabId"] != tab || c["params"]["params"]["type"] != "mousePressed"),
        "mousePressed must not reach the extension during handoff"
    );
    let intercepts: Vec<Value> = seen
        .cdp("Input.setInterceptDrags")
        .into_iter()
        .filter(|c| c["params"]["tabId"] == tab)
        .map(|c| c["params"]["params"].clone())
        .collect();
    assert_eq!(intercepts, vec![json!({ "enabled": true }), json!({ "enabled": false })]);

    for blocked in [json!({ "enabled": true }), json!({ "enabled": false, "extra": true })] {
        let err = cdp.send("Input.setInterceptDrags", blocked, None).await.unwrap_err().to_string();
        assert!(err.contains("browse blocked Input.setInterceptDrags: a handoff is waiting on the user in this tab"), "{err}");
    }

    let handoff_id = relay.st().tabs.handoff(tab).unwrap().id.clone();
    events.send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } })).unwrap();
    assert_eq!(handoff_task.await.unwrap().unwrap().outcome, "continued");
}
