//! Preserve-by-default / explicit-eviction tests for foreign extension UI (Issue #586):
//! passkey prompts, password-manager overlays, `press Escape`, mid-`fill`/`type` autofill, and `handoff`.

use super::*;

#[derive(Default)]
struct ProtectedMock {
    /// Refusal returned by `debugger.attach` when `params.evict != true` (cleared when `evict: true` arrives).
    attach_refuse: Option<String>,
    /// Refusal returned by `Runtime.evaluate` / `Input.dispatchKeyEvent` when still attached (cleared on `evict: true`).
    command_refuse: Option<String>,
    /// If true, the next `Runtime.callFunctionOn` fails once with `Detached while handling command.` and arms
    /// `attach_refuse` until `evict: true` clears it (simulating an autofill popup opening mid-fill).
    detach_on_next_call: bool,
    /// Number of `debugger.attach` calls with `evict: true`.
    evictions: usize,
}

type SharedMock = Arc<Mutex<ProtectedMock>>;

async fn connected_protected(
    profile: &str,
    next_tab: i64,
    mock: SharedMock,
) -> (Harness, Arc<Seen>, mpsc::UnboundedSender<Value>) {
    let h = harness().await;
    let caps = ["tab-release", "tab-windows", "keep-open", "tab-pages"];
    let socket = pair_with_capabilities(h.handle.port(), &h.paths, profile, &caps).await;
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
            let params = &command["params"];
            let result = match command["method"].as_str().unwrap_or("") {
                "tabs.create" => {
                    let created = record.0.lock().unwrap().iter().filter(|c| c["method"] == "tabs.create").count() as i64;
                    let tab = next_tab + created - 1;
                    json!({ "tabId": tab, "windowId": 500 + tab, "rule": "last-focused" })
                }
                "tabs.pages" => {
                    let tabs = params["tabIds"].as_array().into_iter().flatten().filter_map(Value::as_i64);
                    let pages: serde_json::Map<String, Value> = tabs
                        .map(|tab| (tab.to_string(), json!({ "url": format!("https://signin.example/passkey/{tab}"), "title": "Sign in" })))
                        .collect();
                    json!({ "pages": pages })
                }
                "debugger.attach" => {
                    let evict = params.get("evict") == Some(&Value::Bool(true));
                    let mut m = mock.lock().unwrap();
                    if evict {
                        m.evictions += 1;
                        m.attach_refuse = None;
                        m.command_refuse = None;
                        json!({})
                    } else if let Some(err) = m.attach_refuse.clone() {
                        let _ = replies.send(json!({ "id": id, "error": err }));
                        continue;
                    } else {
                        json!({})
                    }
                }
                "debugger.sendCommand" => {
                    let tab = params["tabId"].as_i64().unwrap();
                    let method = params["method"].as_str().unwrap_or("");
                    match method {
                        "Target.getTargetInfo" => json!({
                            "targetInfo": {
                                "targetId": format!("T{tab}"),
                                "type": "page",
                                "url": format!("https://signin.example/passkey/{tab}"),
                                "title": "Sign in",
                                "attached": true
                            }
                        }),
                        "Page.getFrameTree" => json!({
                            "frameTree": {
                                "frame": { "id": format!("T{tab}"), "url": format!("https://signin.example/passkey/{tab}"), "loaderId": "L1" }
                            }
                        }),
                        "Page.createIsolatedWorld" => json!({ "executionContextId": 9 }),
                        "Runtime.callFunctionOn" => {
                            let detach_now = {
                                let mut m = mock.lock().unwrap();
                                if m.detach_on_next_call {
                                    m.detach_on_next_call = false;
                                    m.attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
                                    true
                                } else {
                                    false
                                }
                            };
                            if detach_now {
                                let _ = replies.send(json!({ "id": id, "error": "Detached while handling command." }));
                                continue;
                            }
                            if let Some(err) = mock.lock().unwrap().command_refuse.clone() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({ "result": { "type": "string", "value": "ok" } })
                        }
                        "Runtime.evaluate" | "Input.dispatchKeyEvent" => {
                            if let Some(err) = mock.lock().unwrap().command_refuse.clone() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({ "result": { "type": "string", "value": "MacIntel" } })
                        }
                        _ => json!({}),
                    }
                }
                _ => json!({}),
            };
            let _ = replies.send(json!({ "id": id, "result": result }));
        }
    });
    events.send(json!({ "method": "ready" })).unwrap();
    let relay = h.handle.relay.clone();
    eventually("the browser to connect", || relay.st().connected()).await;
    (h, seen, events)
}

async fn call_page_tool(relay: &Arc<crate::Relay>, name: &str, args: Value) -> browse_core::ToolOutput {
    let ctx = ToolContext { browser: Arc::new(crate::RelayBrowser(relay.clone())), file_roots: Vec::new() };
    let tool = browse_page::tools().into_iter().find(|t| t.spec().name == name).unwrap();
    tool.call(ctx, args).await.unwrap()
}

fn output_text(output: &browse_core::ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|c| match c {
            browse_core::Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Issue #586: a passkey prompt opening on an idle/pre-handoff tab (outside `waiting`) is NEVER evicted;
/// commands fail fast with the updated guidance and refreshed URL; starting `handoff` stops background
/// reattach; and clicking Continue reattaches CDP cleanly.
#[tokio::test]
async fn passkey_prompt_on_idle_tab_is_preserved_fails_fast_and_handoff_reattaches() {
    let mock = SharedMock::default();
    let (h, seen, events) = connected_protected("profile-586-idle", 810, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    // Passkey prompt opens outside handoff: Chrome detaches and refuses non-evicting attach.
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();

    eventually("tab marked detached and protected_ui", || {
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| e.debugger_detached && e.protected_ui)
    })
    .await;

    assert_eq!(mock.lock().unwrap().evictions, 0, "must never evict autonomously on detach");
    assert!(relay.st().tabs.contains_key(&tab), "tab stays registered");

    // Passive commands fail fast (~5 ms, well under 3 s) with guidance + refreshed URL and zero eviction.
    let started = std::time::Instant::now();
    let err = cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap_err();
    let msg = err.to_string();
    assert!(started.elapsed() < Duration::from_secs(1), "should fail fast, took {:?}", started.elapsed());
    assert!(msg.contains("Another extension's popup"), "{msg}");
    assert!(msg.contains("handoff"), "{msg}");
    assert!(msg.contains("press Escape"), "{msg}");
    assert!(msg.contains("signin.example/passkey"), "should include refreshed URL from tabs.pages: {msg}");
    assert_eq!(mock.lock().unwrap().evictions, 0, "passive CDP command must not evict");

    // Agent calls handoff() AFTER the prompt already opened: stops background reattach, and reattaches after Continue.
    let handoff_relay = relay.clone();
    let handoff = tokio::spawn(async move {
        handoff_relay.run_handoff(tab, "Approve the passkey prompt", Duration::from_secs(30)).await
    });
    eventually("handoff waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let handoff_id = relay.st().handoffs[&tab].id.clone();

    let attaches_during_handoff = seen.commands("debugger.attach").len();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        seen.commands("debugger.attach").len(),
        attaches_during_handoff,
        "must not reattach while handoff waits"
    );

    // User approves passkey (prompt closes) and clicks Continue.
    mock.lock().unwrap().attach_refuse = None;
    relay.complete_handoff(tab, &handoff_id);
    let result = tokio::time::timeout(Duration::from_secs(5), handoff).await.unwrap().unwrap().unwrap();
    assert_eq!(result.outcome, "continued");
    assert_eq!(mock.lock().unwrap().evictions, 0, "handoff reattach must stay non-evicting");
    assert!(
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| !e.debugger_detached && !e.protected_ui),
        "reattach_after_handoff restored attached state"
    );
}

/// Issue #586: a passkey prompt opening AFTER a previous handoff finishes is also preserved, and when the user
/// dismisses it on their own, an immediate command reattaches on demand via `try_reattach_now` without waiting 2 s.
#[tokio::test]
async fn post_handoff_passkey_prompt_is_preserved_and_on_demand_reattach_recovers() {
    let mock = SharedMock::default();
    let (h, _seen, events) = connected_protected("profile-586-post", 820, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    // First handoff finishes normally.
    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Enter email", Duration::from_secs(30)).await });
    eventually("handoff active", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();
    relay.complete_handoff(tab, &hid);
    assert_eq!(handoff.await.unwrap().unwrap().outcome, "continued");

    // Later, a second-step passkey prompt opens post-handoff.
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("tab blocked post-handoff", || {
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| e.debugger_detached && e.protected_ui)
    })
    .await;
    assert_eq!(mock.lock().unwrap().evictions, 0, "post-handoff passkey prompt must not be evicted");

    // User completes/dismisses the prompt on their own; next command recovers immediately on demand (< 1 s, not 2 s).
    mock.lock().unwrap().attach_refuse = None;
    let cdp = browser.cdp(tab).await.unwrap();
    let started = std::time::Instant::now();
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "on-demand reattach should not wait 2 s: {:?}", started.elapsed());
    assert_eq!(mock.lock().unwrap().evictions, 0, "on-demand reattach is non-evicting");
    assert!(
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| !e.debugger_detached && !e.protected_ui)
    );
}

/// Issue #586: `press Escape` explicitly authorizes `debugger.attach { evict: true }` and clears an unwanted popup,
/// while non-Escape keys, `readOnly` tabs, and tabs in active `handoff` never evict.
#[tokio::test]
async fn press_escape_explicitly_evicts_while_other_keys_readonly_and_handoff_do_not() {
    let mock = SharedMock::default();
    let (h, seen, events) = connected_protected("profile-586-escape", 830, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let ro_tab = browser.open_tab(None, &TabOptions { read_only: true, ..TabOptions::default() }).await.unwrap().tab;

    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    for t in [tab, ro_tab] {
        events
            .send(json!({
                "method": "debugger.detached",
                "params": { "tabId": t, "reason": "target_closed", "blocked": true, "protectedUi": true }
            }))
            .unwrap();
    }
    eventually("both tabs blocked", || {
        [tab, ro_tab].iter().all(|t| {
            relay.st().tabs.get(t).and_then(|entry| entry.extension()).is_some_and(|e| e.debugger_detached && e.protected_ui)
        })
    })
    .await;

    // 1. Non-Escape press fails fast without evicting.
    let enter = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Enter" })).await;
    assert!(enter.is_error, "Enter must fail while blocked");
    assert!(output_text(&enter).contains("Another extension's popup"), "{}", output_text(&enter));
    assert_eq!(mock.lock().unwrap().evictions, 0);

    // 2. Escape on a readOnly tab is refused before eviction.
    let ro_esc = call_page_tool(&relay, "press", json!({ "tab": ro_tab, "key": "Escape" })).await;
    assert!(ro_esc.is_error, "Escape on readOnly must be refused");
    assert!(output_text(&ro_esc).contains("read-only"), "{}", output_text(&ro_esc));
    assert_eq!(mock.lock().unwrap().evictions, 0);

    // 3. Escape during active handoff is refused before eviction.
    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Complete passkey", Duration::from_secs(30)).await });
    eventually("handoff waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();
    let handoff_esc = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(handoff_esc.is_error, "Escape during handoff must be refused");
    assert!(output_text(&handoff_esc).contains("handoff"), "{}", output_text(&handoff_esc));
    assert_eq!(mock.lock().unwrap().evictions, 0);
    relay.complete_handoff(tab, &hid);
    let _ = handoff.await;

    // 4. Escape on an interactive, non-handoff tab authorizes debugger.attach { evict: true } and dispatches Escape.
    let esc = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(!esc.is_error, "Escape should succeed after explicit eviction: {}", output_text(&esc));
    assert_eq!(mock.lock().unwrap().evictions, 1, "exactly one explicit eviction");
    assert!(
        seen.commands("debugger.attach").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["evict"] == true),
        "expected debugger.attach with evict: true"
    );
    assert!(!seen.cdp("Input.dispatchKeyEvent").is_empty(), "Escape key event dispatched");
    assert!(
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| !e.debugger_detached && !e.protected_ui && e.evict_depth == 0)
    );
}

/// Issue #586: pre-existing passkey prompt blocks `fill` and `type` WITHOUT evicting; an active
/// `allow_protected_ui_eviction` scope (used mid-`fill`/`type` after initial resolve) evicts an autofill detach,
/// keeps `evict_depth` balanced across reattach, and stops evicting once dropped (before `submit: true`).
#[tokio::test]
async fn preexisting_prompt_blocks_fill_and_type_while_scoped_eviction_handles_mid_input_autofill() {
    let mock = SharedMock::default();
    let (h, _seen, events) = connected_protected("profile-586-fill", 840, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    // Pre-existing passkey prompt before fill/type starts: must fail fast with zero eviction.
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("tab blocked before fill", || {
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| e.debugger_detached && e.protected_ui)
    })
    .await;

    let fill_out = call_page_tool(&relay, "fill", json!({ "tab": tab, "selector": "#email", "value": "a@b.c" })).await;
    assert!(fill_out.is_error);
    assert!(output_text(&fill_out).contains("Another extension's popup"), "{}", output_text(&fill_out));
    let type_out = call_page_tool(&relay, "type", json!({ "tab": tab, "selector": "#email", "text": "a@b.c" })).await;
    assert!(type_out.is_error);
    assert!(output_text(&type_out).contains("Another extension's popup"), "{}", output_text(&type_out));
    let bare_type = call_page_tool(&relay, "type", json!({ "tab": tab, "text": "a@b.c" })).await;
    assert!(bare_type.is_error);
    assert!(output_text(&bare_type).contains("Another extension's popup"), "{}", output_text(&bare_type));
    assert_eq!(mock.lock().unwrap().evictions, 0, "pre-existing prompt must never be evicted by fill or type");

    // Prompt clears on its own; tab is clean.
    mock.lock().unwrap().attach_refuse = None;
    let cdp = browser.cdp(tab).await.unwrap();
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();

    // Simulate mid-fill autofill detach while an explicit eviction scope is held:
    // 1. Non-replayable Runtime.callFunctionOn triggers evict_and_reattach and returns INTERRUPTED_COMMAND (so fill retries).
    // 2. evict_depth stays 1 across setup_tab so subsequent fields remain covered until the guard drops.
    // 3. After guard drops (before submit: true presses Enter), a passkey prompt on Enter is NOT evicted.
    {
        let _scope = browser.allow_protected_ui_eviction(tab);
        mock.lock().unwrap().detach_on_next_call = true;
        let err = cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
        assert!(
            err.to_string().contains("was cut off when another extension's UI took the debugger"),
            "mid-fill detach should return INTERRUPTED_COMMAND after evict_and_reattach: {err}"
        );
        assert_eq!(mock.lock().unwrap().evictions, 1, "autofill popup was explicitly evicted");
        assert_eq!(
            relay.st().tabs.get(&tab).and_then(|t| t.extension()).map(|e| e.evict_depth),
            Some(1),
            "evict_depth must be preserved across setup_tab"
        );
        // Retried call succeeds immediately.
        cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap();
    }
    assert_eq!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).map(|e| e.evict_depth), Some(0));

    // Scope dropped (as before `submit: true` presses Enter): a passkey prompt now is NOT evicted!
    mock.lock().unwrap().command_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    let enter_err = cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Enter" }), None).await.unwrap_err();
    assert!(enter_err.to_string().contains("Another extension's popup"), "{enter_err}");
    assert_eq!(mock.lock().unwrap().evictions, 1, "post-scope Enter must not evict passkey prompt");
}