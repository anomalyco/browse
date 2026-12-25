//! Issue #651 / #740: bounded eviction budget (reset only on substantive input, shared across concurrent callers
//! inside `reattach_lock`), and passive extension child frames staying `Attached` until Chrome refuses a command.

use super::*;

#[tokio::test]
async fn reopening_autofill_menu_stops_after_bounded_evictions_and_input_resets_the_budget() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-651-reopen", 960, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();

    let budget = browse_core::EvictionBudget::new(tab);
    let scoped = cdp.with_eviction(budget.clone()).unwrap();

    // A menu that opens once per input is evicted each time: substantive input restarts the count.
    mock.lock().unwrap().detach_on_next_call = 2;
    for _ in 0..2 {
        let err = scoped.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
        assert!(err.to_string().contains("was cut off when another extension's UI took the debugger"), "{err}");
    }
    scoped.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    assert_eq!(mock.lock().unwrap().evictions, 2);

    // A menu that reopens whenever browse reattaches: evicted up to the limit, then reported.
    mock.lock().unwrap().detach_on_next_call = usize::MAX;
    let limit = browse_core::PROTECTED_UI_EVICTION_LIMIT as usize;
    for _ in 0..limit {
        let err = scoped.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
        assert!(err.to_string().contains("was cut off"), "{err}");
    }
    let err = scoped.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
    assert!(err.to_string().contains("Another extension's popup") && err.to_string().contains("reopened"), "{err}");
    assert_eq!(mock.lock().unwrap().evictions, 2 + limit, "no eviction past the limit");

    // Another view created from the same budget shares the spent counter.
    let nested = cdp.with_eviction(budget).unwrap();
    let nested_err = nested.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
    assert!(nested_err.to_string().contains("reopened"), "{nested_err}");
    assert_eq!(mock.lock().unwrap().evictions, 2 + limit);
    assert!(relay.st().tabs.contains_key(&tab), "the tab stays the agent's");
}

#[tokio::test]
async fn only_substantive_input_resets_eviction_budget() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-651-substantive", 962, mock).await;
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let budget = browse_core::EvictionBudget::new(tab);
    let scoped = cdp.with_eviction(budget.clone()).unwrap();

    let drain = |b: &browse_core::EvictionBudget| {
        for _ in 0..browse_core::PROTECTED_UI_EVICTION_LIMIT {
            assert!(b.take(tab));
        }
        assert!(!b.take(tab));
    };
    drain(&budget);

    for (method, params) in [
        ("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": 10, "y": 10 })),
        ("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": 10, "y": 10, "button": "left" })),
        ("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "a" })),
    ] {
        scoped.send(method, params, None).await.unwrap();
        assert!(!budget.take(tab), "{method} must not reset eviction budget");
    }

    scoped
        .send("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": 10, "y": 10, "button": "left" }), None)
        .await
        .unwrap();
    drain(&budget);

    scoped.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await.unwrap();
    drain(&budget);
}

#[tokio::test]
async fn concurrent_cdp_calls_share_one_eviction_slot() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-651-concurrent", 964, mock.clone()).await;
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    // Put the tab into Blocked(ProtectedUi) without starting a background reattach loop.
    mock.lock().unwrap().command_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    assert!(cdp.send("Runtime.evaluate", json!({ "expression": "0" }), None).await.is_err());

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    mock.lock().unwrap().attach_gate = Some((entered_tx, release_rx));

    let budget = browse_core::EvictionBudget::new(tab);
    let scoped = cdp.with_eviction(budget.clone()).unwrap();
    let (s1, s2, s3) = (scoped.clone(), scoped.clone(), scoped.clone());
    let t1 = tokio::spawn(async move { s1.send("Page.enable", json!({}), None).await });
    let t2 = tokio::spawn(async move { s2.send("Page.setLifecycleEventsEnabled", json!({ "enabled": true }), None).await });
    let t3 = tokio::spawn(async move { s3.send("Page.getFrameTree", json!({}), None).await });

    entered_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _ = release_tx.send(());

    t1.await.unwrap().unwrap();
    t2.await.unwrap().unwrap();
    t3.await.unwrap().unwrap();

    assert_eq!(mock.lock().unwrap().evictions, 1, "only one eviction should run");
    for _ in 0..(browse_core::PROTECTED_UI_EVICTION_LIMIT - 1) {
        assert!(budget.take(tab), "only 1 budget slot should have been spent");
    }
    assert!(!budget.take(tab));
}

#[tokio::test]
async fn passive_extension_frame_stays_attached_until_chrome_refuses_and_reports_ext_id() {
    let (h, _seen, events) = connected("profile-740-passive", 990).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let mut sub = cdp.events();
    let page = |method: &str, params: Value| json!({ "method": "debugger.event", "params": { "tabId": tab, "method": method, "params": params } });
    let ext_id = "hdokiejnpimakedhajhdlceglbepkgno";

    events.send(page("Page.frameAttached", json!({ "frameId": "LP", "parentFrameId": "T990" }))).unwrap();
    events
        .send(page(
            "Page.frameNavigated",
            json!({ "frame": { "id": "LP", "parentId": "T990", "url": format!("chrome-extension://{ext_id}/icon.html?v=1") } }),
        ))
        .unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), sub.recv()).await.unwrap().unwrap().method, "Page.frameAttached");
    let retracted = tokio::time::timeout(Duration::from_secs(2), sub.recv()).await.unwrap().unwrap();
    assert_eq!((retracted.method.as_str(), retracted.params["frameId"].as_str()), ("Page.frameDetached", Some("LP")));

    eventually("passive frame tracked", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.passive_frames.contains_key("LP"))
    })
    .await;
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.is_attached()));

    // Normal command succeeds, and a timeout on a merely-passive-frame tab is NOT rewritten to ProtectedUi.
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
    let timed_out = relay.debugger(tab, None, "Hang.method", json!({}), Some(Duration::from_millis(120))).await.unwrap_err();
    assert!(matches!(timed_out, crate::link::RpcError::Timeout { .. }), "{timed_out:?}");

    // Once Chrome returns ProtectedUi, AttachState becomes Blocked(ProtectedUi { ext_id }) and the message names it.
    let err = cdp.send("Protected.method", json!({}), None).await.unwrap_err();
    assert!(err.to_string().contains(&format!("extension {ext_id}")), "{err}");
    assert_eq!(
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).and_then(|e| e.attach.blocking_ext_id().map(str::to_string)).as_deref(),
        Some(ext_id)
    );

    // A later Ok(_) clears Blocked back to Attached even while the passive frame remains tracked.
    cdp.send("Runtime.evaluate", json!({ "expression": "2" }), None).await.unwrap();
    let st = relay.st();
    let ext = st.tabs.get(&tab).unwrap().extension().unwrap();
    assert!(ext.attach.is_attached());
    assert!(ext.passive_frames.contains_key("LP"));
}

#[tokio::test]
async fn healthy_passive_frame_does_not_abort_slow_command() {
    let (h, seen, events) = connected("profile-740-healthy-slow", 991).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let page = |method: &str, params: Value| json!({ "method": "debugger.event", "params": { "tabId": tab, "method": method, "params": params } });
    events.send(page("Page.frameAttached", json!({ "frameId": "LP", "parentFrameId": "T991" }))).unwrap();
    events.send(page("Page.frameNavigated", json!({ "frame": { "id": "LP", "parentId": "T991", "url": "chrome-extension://lastpass/icon.html" } }))).unwrap();
    eventually("passive frame tracked", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.passive_frames.contains_key("LP"))
    })
    .await;

    let probes_before = seen.cdp("Target.getTargetInfo").len();
    // Target.getTargetInfo keeps answering Ok, so the slow command stays in flight past the 3 s probe window.
    let res = tokio::time::timeout(Duration::from_millis(3400), cdp.send("Hang.method", json!({}), None)).await;
    assert!(res.is_err(), "healthy passive frame must not abort a slow command: {res:?}");
    assert!(seen.cdp("Target.getTargetInfo").len() > probes_before, "liveness probe should have run");
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.is_attached()));
}

#[tokio::test]
async fn stale_reattach_loop_does_not_retry_or_remove_newer_owner() {
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-stale-reattach", 992, answers.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    // Start background loop 1 with a ProtectedUi refusal so it sleeps for 2 s holding token t1.
    answers.lock().unwrap().refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    let enables_0 = seen.cdp("Page.enable").len();
    events.send(json!({ "method": "debugger.detached", "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true } })).unwrap();
    eventually("loop 1 to start and attempt Page.enable", || {
        seen.cdp("Page.enable").len() > enables_0
            && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.attach.reattaching_token().is_some() && e.reattach_lock.try_lock().is_ok())
    })
    .await;
    let t1 = relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.reattaching_token().unwrap();

    // Recover the tab on demand while loop 1 is sleeping, then simulate a second detach owned by token t2
    // with a fatal Page.enable error waiting if loop 1 ever dared to retry.
    answers.lock().unwrap().refuse = None;
    relay.try_reattach_now(tab).await.unwrap();
    let t2 = {
        let mut st = relay.st();
        let t2 = st.next_epoch();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.apply_attach(crate::relay::AttachEvent::Detached(crate::relay::DetachCause::Transient));
        ext.apply_attach(crate::relay::AttachEvent::ReattachStarted(t2));
        t2
    };
    assert_ne!(t1, t2);
    answers.lock().unwrap().refuse = Some("fatal attach failure".into());
    let enables_before_wake = seen.cdp("Page.enable").len();

    tokio::time::sleep(Duration::from_millis(2400)).await;
    assert_eq!(seen.cdp("Page.enable").len(), enables_before_wake, "stale loop must not retry under t2");
    assert_eq!(
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).and_then(|e| e.attach.reattaching_token()),
        Some(t2),
        "stale loop must neither remove the tab nor clear t2"
    );
}

#[tokio::test]
async fn stale_liveness_probe_timeout_does_not_block_recovered_attachment() {
    let answers = TargetUrls::default();
    let (h, _seen, _events) = connected_with_urls("profile-stale-liveness", 995, answers).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let tab_cdp = {
        let mut st = relay.st();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.passive_frames.insert("PM1".into(), Some("manager".into()));
        ext.cdp(&relay, tab)
    };

    // 1. Reattachment (or target replacement / reconnect) bumps attachment_epoch and observes a new passive frame: stale fence is ignored.
    let fence_1 = tab_cdp.probe_fence_for_test().expect("fence while passive frame tracked");
    {
        let mut st = relay.st();
        let next = st.next_epoch();
        let entry = st.tabs.get_mut(&tab).unwrap();
        entry.attachment_epoch = next;
        let ext = entry.extension_mut().unwrap();
        ext.attach = crate::relay::AttachState::default();
        ext.passive_frames.clear();
        ext.passive_frames.insert("PM2".into(), Some("other".into()));
    }
    assert!(!tab_cdp.mark_silent_protected_ui("Runtime.evaluate", &fence_1));
    assert!(relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.is_attached());

    // 2. Disconnected or replaced link: stale fence is ignored; matching link and epoch still mark blocked.
    let fence_2 = tab_cdp.probe_fence_for_test().expect("fence on current attachment");
    let (h2, _seen2, _events2) = connected_with_urls("profile-stale-liveness-other", 996, TargetUrls::default()).await;
    let other_link = h2.handle.relay.st().links[0].clone();
    let saved_links = {
        let mut st = relay.st();
        std::mem::replace(&mut st.links, vec![other_link])
    };
    assert!(!tab_cdp.mark_silent_protected_ui("Runtime.evaluate", &fence_2));
    assert!(relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.is_attached());

    relay.st().links = saved_links;
    assert!(tab_cdp.mark_silent_protected_ui("Runtime.evaluate", &fence_2));
    let st = relay.st();
    let attach = &st.tabs.get(&tab).unwrap().extension().unwrap().attach;
    assert!(attach.is_protected_ui());
    assert_eq!(attach.blocking_ext_id(), Some("other"));
}

#[tokio::test]
async fn stale_liveness_probe_results_do_not_mutate_recovered_tab() {
    use browse_core::WireError;
    use crate::link::{ErrorOrigin, RpcError};
    use crate::relay::{AttachEvent, AttachState, BlockCause, ExtAttribution};

    let (h, _seen, _events) = connected_with_urls("profile-stale-probe-results", 997, TargetUrls::default()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let tab_cdp = {
        let mut st = relay.st();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.passive_frames.insert("PM1".into(), Some("manager".into()));
        ext.cdp(&relay, tab)
    };
    let bump_attachment = || {
        let mut st = relay.st();
        let next = st.next_epoch();
        let entry = st.tabs.get_mut(&tab).unwrap();
        entry.attachment_epoch = next;
        entry.extension_mut().unwrap().attach = AttachState::default();
    };

    let stale = tab_cdp.probe_fence_for_test().expect("initial fence");
    bump_attachment();

    let protected_err = || RpcError::Wire {
        message: "blocked".into(),
        kind: WireError::ProtectedUi { interrupted: false, ext_id: Some("staleext".into()) },
        origin: ErrorOrigin::Extension,
    };
    let unattachable_err = || RpcError::Wire {
        message: "unattachable".into(),
        kind: WireError::Unattachable { interrupted: false },
        origin: ErrorOrigin::Extension,
    };
    let missing_err = || RpcError::Wire {
        message: "No tab with given id".into(),
        kind: WireError::MissingTab,
        origin: ErrorOrigin::Extension,
    };

    // Stale ProtectedUi, Unattachable, and MissingTab must neither mutate state nor abort the in-flight call.
    assert!(tab_cdp.apply_probe_result("Runtime.evaluate", &stale, Ok(Err(protected_err()))).is_none());
    assert!(tab_cdp.apply_probe_result("Runtime.evaluate", &stale, Ok(Err(unattachable_err()))).is_none());
    assert!(tab_cdp.apply_probe_result("Runtime.evaluate", &stale, Ok(Err(missing_err()))).is_none());
    assert!(relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.is_attached());

    // A stale Ok probe must never unblock a tab that is now Blocked(ProtectedUi).
    {
        let mut st = relay.st();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Explicit("current".into()) }));
    }
    assert!(tab_cdp.apply_probe_result("Runtime.evaluate", &stale, Ok(Ok(json!({ "targetInfo": {} })))).is_none());
    assert!(relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.is_protected_ui());

    // A current-fence ProtectedUi blocks the tab and aborts the call; a current-fence MissingTab removes it.
    bump_attachment();
    let current = tab_cdp.probe_fence_for_test().expect("current fence");
    let res = tab_cdp.apply_probe_result("Runtime.evaluate", &current, Ok(Err(protected_err())));
    assert!(matches!(res, Some(RpcError::Wire { kind: WireError::ProtectedUi { interrupted: true, .. }, .. })), "{res:?}");
    assert!(relay.st().tabs.get(&tab).unwrap().extension().unwrap().attach.is_protected_ui());

    bump_attachment();
    let current_2 = tab_cdp.probe_fence_for_test().expect("current fence for missing tab");
    let res = tab_cdp.apply_probe_result("Runtime.evaluate", &current_2, Ok(Err(missing_err())));
    assert!(matches!(res, Some(RpcError::Wire { kind: WireError::MissingTab, .. })), "{res:?}");
    assert!(!relay.st().tabs.contains_key(&tab));
}

#[tokio::test]
async fn stale_seen_epoch_after_target_swap_does_not_evict_replacement_tab() {
    use browse_core::wire_error::NextStep;
    use crate::relay::{ExtensionTab, TabTransport};

    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-stale-seen-epoch", 998, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let stale_epoch = relay.st().tabs[&tab].attachment_epoch;

    // Replace with a brand-new first-attachment incarnation (as after a target swap or reconnect).
    let new_epoch = {
        let mut st = relay.st();
        let next = st.next_epoch();
        let entry = st.tabs.get_mut(&tab).unwrap();
        entry.target_id = "T-replacement".into();
        entry.attachment_epoch = next;
        entry.transport = TabTransport::Extension(Box::new(ExtensionTab::new(tokio::sync::broadcast::channel(16).0, None)));
        next
    };
    assert_ne!(new_epoch, stale_epoch);

    let budget = browse_core::EvictionBudget::new(tab);
    relay.evict_and_reattach(tab, stale_epoch, &budget, NextStep::Retry).await.unwrap();
    assert_eq!(mock.lock().unwrap().evictions, 0, "stale seen_epoch must not evict a healthy replacement tab");

    // A protected replacement must also reject the stale eviction without consuming budget or evicting.
    {
        let mut st = relay.st();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.apply_attach(crate::relay::AttachEvent::Blocked(crate::relay::BlockCause::ProtectedUi {
            ext_id: crate::relay::ExtAttribution::Explicit("other".into()),
        }));
    }
    let err = relay.evict_and_reattach(tab, stale_epoch, &budget, NextStep::Retry).await.unwrap_err();
    assert!(matches!(err.downcast_ref::<crate::link::RpcError>(), Some(crate::link::RpcError::Wire { kind: browse_core::WireError::ProtectedUi { .. }, .. })), "{err:?}");
    assert_eq!(mock.lock().unwrap().evictions, 0, "stale seen_epoch must not evict a protected replacement tab");

    // A transiently detached replacement must also reject the stale eviction without consuming budget or evicting.
    {
        let mut st = relay.st();
        let ext = st.tabs.get_mut(&tab).unwrap().extension_mut().unwrap();
        ext.attach = crate::relay::AttachState::default();
        ext.apply_attach(crate::relay::AttachEvent::Detached(crate::relay::DetachCause::Transient));
    }
    let err = relay.evict_and_reattach(tab, stale_epoch, &budget, NextStep::Retry).await.unwrap_err();
    assert!(matches!(err.downcast_ref::<crate::link::RpcError>(), Some(crate::link::RpcError::Wire { kind: browse_core::WireError::NotAttached, .. })), "{err:?}");
    assert_eq!(mock.lock().unwrap().evictions, 0, "stale seen_epoch must not evict a detached replacement tab");

    for _ in 0..browse_core::PROTECTED_UI_EVICTION_LIMIT {
        assert!(budget.take(tab), "skipped stale eviction must not consume budget");
    }
}

#[tokio::test]
async fn stale_debugger_on_reply_does_not_mutate_or_remove_newer_attachment() {
    use browse_core::WireError;
    use crate::link::{ErrorOrigin, RpcError};
    use crate::relay::{AttachEvent, AttachState, BlockCause, ExtAttribution};

    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-stale-debugger-on", 999, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let tab = h.handle.browser().open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let (link, local) = relay.st().browser_tab(tab).unwrap();

    let run_stale = |refuse: Option<String>, block_new: bool| {
        let (relay, link, mock) = (relay.clone(), link.clone(), mock.clone());
        async move {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            {
                let mut m = mock.lock().unwrap();
                m.command_refuse = refuse;
                m.eval_gate = Some((entered_tx, release_rx));
            }
            let r = relay.clone();
            let l = link.clone();
            let call = tokio::spawn(async move {
                r.debugger_on(&l, tab, local, None, "Runtime.evaluate", json!({ "expression": "1" }), None).await
            });
            entered_rx.await.unwrap();
            {
                let mut st = relay.st();
                let next = st.next_epoch();
                let entry = st.tabs.get_mut(&tab).unwrap();
                entry.attachment_epoch = next;
                let ext = entry.extension_mut().unwrap();
                ext.attach = AttachState::default();
                if block_new {
                    ext.apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: ExtAttribution::Explicit("current".into()) }));
                }
            }
            let _ = release_tx.send(());
            call.await.unwrap()
        }
    };

    let res = run_stale(Some("Cannot access a chrome-extension:// URL of different extension".into()), false).await;
    assert!(matches!(res, Err(RpcError::Wire { kind: WireError::ProtectedUi { .. }, origin: ErrorOrigin::Relay, .. })), "{res:?}");
    assert!(relay.st().tabs[&tab].extension().unwrap().attach.is_attached());

    let res = run_stale(Some("Cannot attach to this target.".into()), false).await;
    assert!(matches!(res, Err(RpcError::Wire { kind: WireError::Unattachable { .. }, origin: ErrorOrigin::Relay, .. })), "{res:?}");
    assert!(relay.st().tabs[&tab].extension().unwrap().attach.is_attached());

    let res = run_stale(None, true).await;
    assert!(res.is_ok(), "{res:?}");
    {
        let st = relay.st();
        let attach = &st.tabs[&tab].extension().unwrap().attach;
        assert!(attach.is_protected_ui(), "stale Ok must not clear a newer attachment's block");
        assert_eq!(attach.blocking_ext_id(), Some("current"));
    }

    let res = run_stale(Some(format!("No tab with given id {local}.")), false).await;
    assert!(matches!(res, Err(RpcError::Wire { kind: WireError::MissingTab, .. })), "{res:?}");
    assert!(relay.st().tabs.contains_key(&tab), "stale MissingTab must not remove a newer attachment");

    // An unpublished tab (initial setup) preserves the extension-origin Unattachable reply.
    mock.lock().unwrap().command_refuse = Some("Cannot attach to this target.".into());
    let unpublished = tab + 10_000;
    let res = relay.debugger_on(&link, unpublished, local, None, "Runtime.evaluate", json!({ "expression": "1" }), None).await;
    assert!(matches!(res, Err(RpcError::Wire { kind: WireError::Unattachable { .. }, origin: ErrorOrigin::Extension, .. })), "{res:?}");
}
