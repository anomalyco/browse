//! Regression tests for lent-tab post-attach rollback and ready-reconciliation races.

use super::*;

/// Fake extension that handles held `Target.getTargetInfo` commands concurrently, like a real extension.
fn fake_extension_holding_target_info(
    socket: Socket,
    holds: Arc<Mutex<HashMap<i64, Arc<Notify>>>>,
) -> (Arc<Seen>, mpsc::UnboundedSender<Value>) {
    let seen = Arc::new(Seen::default());
    let (events, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let (mut sink, mut stream) = socket.split();
    let (replies, mut replies_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                Some(m) = outgoing.recv() => m,
                Some(m) = replies_rx.recv() => m,
                else => break,
            };
            if sink.send(Message::Text(message.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    let record = seen.clone();
    tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else { continue };
            let command: Value = serde_json::from_str(&text).unwrap();
            record.0.lock().unwrap().push(command.clone());
            let Some(id) = command["id"].as_u64() else { continue };
            let is_target_info = command["method"] == "debugger.sendCommand" && command["params"]["method"] == "Target.getTargetInfo";
            let tab = command["params"]["tabId"].as_i64().unwrap_or_default();
            let replies = replies.clone();
            let holds = holds.clone();
            tokio::spawn(async move {
                if is_target_info {
                    let hold = holds.lock().unwrap().remove(&tab);
                    if let Some(hold) = hold {
                        hold.notified().await;
                    }
                    let _ = replies.send(json!({
                        "id": id,
                        "result": {
                            "targetInfo": {
                                "targetId": format!("T{tab}"),
                                "type": "page",
                                "url": format!("https://example.com/{tab}"),
                                "title": "",
                                "attached": true,
                            }
                        }
                    }));
                } else {
                    let _ = replies.send(json!({ "id": id, "result": {} }));
                }
            });
        }
    });
    (seen, events)
}

/// If `setup_tab` fails after `debugger.attach` succeeds (on `Page.enable` or `Target.getTargetInfo`), the relay
/// rolls back with `debugger.detach`, keeps the tab out of `tabs list`, and allows a subsequent lend to succeed.
#[tokio::test]
async fn failed_user_lend_detaches_debugger_and_clears_state() {
    let h = harness().await;
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-lend-rollback").await;
    let answers = TargetUrls::default();
    let (seen, events) = fake_extension_with_urls(socket, 810, answers.clone());
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = h.handle.relay.clone();
    eventually("the browser", || relay.st().connected()).await;

    // 1. debugger.attach succeeds, Page.enable fails -> must send debugger.detach and leave tab unregistered.
    answers.lock().unwrap().refuse = Some("Page.enable failed".into());
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 810 } })).unwrap();
    eventually("debugger.detach after Page.enable failure", || {
        seen.commands("debugger.detach").iter().any(|c| c["params"]["tabId"] == 810)
    })
    .await;
    assert_eq!(seen.commands("debugger.attach").iter().filter(|c| c["params"]["tabId"] == 810).count(), 1);
    assert!(!relay.st().tabs.contains_key(&810));
    assert!(h.handle.browser().tabs().await.unwrap().iter().all(|t| t.tab != 810));

    // 2. debugger.attach + Page.enable succeed, Target.getTargetInfo fails -> must send debugger.detach too.
    {
        let mut guard = answers.lock().unwrap();
        guard.refuse = None;
        guard.queued.entry(811).or_default().push_back("!error".into());
    }
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 811 } })).unwrap();
    eventually("debugger.detach after Target.getTargetInfo failure", || {
        seen.commands("debugger.detach").iter().any(|c| c["params"]["tabId"] == 811)
    })
    .await;
    assert_eq!(seen.commands("debugger.attach").iter().filter(|c| c["params"]["tabId"] == 811).count(), 1);
    assert!(!relay.st().tabs.contains_key(&811));
    assert!(h.handle.browser().tabs().await.unwrap().iter().all(|t| t.tab != 811));

    // A subsequent click on the same tab succeeds once the transient failure clears.
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 811 } })).unwrap();
    eventually("retry lend succeeds", || relay.st().tabs.contains_key(&811)).await;
    assert!(h.handle.browser().tabs().await.unwrap().iter().any(|t| t.tab == 811 && t.lent));
}

#[tokio::test]
async fn reattach_detaches_new_debugger_when_target_changes() {
    let tab = 812;
    let answers = TargetUrls::default();
    let (h, seen, events) = connected_with_urls("profile-reattach-mismatch", tab, answers.clone()).await;
    let relay = h.handle.relay.clone();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": tab } })).unwrap();
    eventually("lent tab published", || relay.st().tabs.contains_key(&tab)).await;

    // The relay retains the detached tab, but Chrome now reports a different target for it.
    relay.st().tabs.get_mut(&tab).unwrap().extension_mut().unwrap().debugger_detached = true;
    answers.lock().unwrap().target_prefix = Some("replacement".into());
    let err = relay.try_reattach_now(tab).await.unwrap_err();
    assert!(err.to_string().contains("shows another page now"), "{err}");
    assert_eq!(seen.commands("debugger.attach").len(), 2);
    eventually("detach after reattaching to a different target", || {
        seen.commands("debugger.detach").iter().any(|c| c["params"]["tabId"] == tab)
    })
    .await;
    assert!(relay.st().tabs[&tab].extension().unwrap().debugger_detached);
}

/// Queued `toolbar.clicked` events flushed right after `ready` must survive `link_ready` reconciliation whether
/// they are still setting up (not detached as failed inventory) or already published (not dropped as missing).
#[tokio::test]
async fn flushed_toolbar_click_is_not_detached_by_ready_reconciliation() {
    let h = harness().await;
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-ready-flush-race").await;
    let release_inv = Arc::new(Notify::new());
    let release_slow_lend = Arc::new(Notify::new());
    let holds = Arc::new(Mutex::new(HashMap::from([(860, release_inv.clone()), (861, release_slow_lend.clone())])));
    let (seen, events) = fake_extension_holding_target_info(socket, holds);
    let relay = h.handle.relay.clone();

    // Inventory tab 860 keeps link_ready waiting while flushed clicks for 861 (slow) and 862 (fast) arrive after ready.
    events.send(json!({ "method": "debugger.attached", "params": { "tabId": 860 } })).unwrap();
    events.send(json!({ "method": "ready" })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 861 } })).unwrap();
    events.send(json!({ "method": "toolbar.clicked", "params": { "tabId": 862 } })).unwrap();

    eventually("inventory 860 + slow lend 861 paused and fast lend 862 published", || {
        seen.cdp("Target.getTargetInfo").iter().any(|c| c["params"]["tabId"] == 860)
            && seen.cdp("Target.getTargetInfo").iter().any(|c| c["params"]["tabId"] == 861)
            && relay.st().tabs.contains_key(&862)
    })
    .await;

    // Complete inventory 860 so link_ready reconciles while 861 is still setting up and 862 is already published.
    release_inv.notify_one();
    eventually("link_ready finished reconciliation", || relay.st().connected()).await;
    assert!(relay.st().tabs.contains_key(&860));
    assert!(!relay.st().tabs.contains_key(&861));
    assert!(relay.st().tabs.contains_key(&862), "fast flushed lend must not be removed as inventory-missing");
    assert_eq!(seen.commands("debugger.detach").iter().filter(|c| c["params"]["tabId"] == 861).count(), 0);
    assert_eq!(seen.commands("debugger.detach").iter().filter(|c| c["params"]["tabId"] == 862).count(), 0);

    // Finish slow lend 861: it publishes cleanly with zero debugger.detach commands.
    release_slow_lend.notify_one();
    eventually("lent tab 861 published", || relay.st().tabs.contains_key(&861)).await;
    assert_eq!(seen.commands("debugger.detach").iter().filter(|c| c["params"]["tabId"] == 861).count(), 0);
}
