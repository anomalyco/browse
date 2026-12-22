//! Preserve-by-default / explicit-eviction tests for foreign extension UI (Issue #586):
//! passkey prompts, password-manager overlays, `press Escape`, mid-`fill`/`type` autofill, and `handoff`.

use super::*;
mod protected_ui_escape_tests;

#[derive(Default)]
struct ProtectedMock {
    /// Refusal returned by `debugger.attach` when `params.evict != true` (cleared when `evict: true` arrives).
    attach_refuse: Option<String>,
    /// Refusal returned by `Runtime.evaluate` / `Input.dispatchKeyEvent` when still attached (cleared on `evict: true`).
    command_refuse: Option<String>,
    /// How many of the next `Runtime.callFunctionOn` calls fail with `Detached while handling command.`, each arming
    /// `attach_refuse` until `evict: true` clears it (simulating an autofill popup opening mid-fill).
    detach_on_next_call: usize,
    /// If set, the next `Input.dispatchKeyEvent` fails once with this error and arms `attach_refuse`.
    detach_on_next_key: Option<String>,
    /// If set, `Page.navigate` fails once with this error (e.g. `NAVIGATE_DETACHED` + protected UI detail).
    navigate_error: Option<String>,
    /// Optional URL returned by `Target.getTargetInfo` and `tabs.pages` instead of the default `signin.example/passkey/{tab}`.
    target_url: Option<String>,
    /// If true, `Page.bringToFront` fails with protected UI (to test `show_handoff_tab` fallback).
    bring_to_front_refuse: Option<String>,
    /// Optional one-shot gate that pauses `debugger.attach` until released (to test cancellation/concurrency).
    attach_gate: Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    /// Optional one-shot gate that pauses `Runtime.evaluate` until released (to test mid-flight guard drop).
    eval_gate: Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    /// One-shot result returned by the next `debugger.attach` with `evict: true`.
    evict_reply: Option<Value>,
    /// Number of `debugger.attach` calls with `evict: true`.
    evictions: usize,
    /// Number of `Input.dispatchKeyEvent` commands that reached Chrome.
    key_dispatches: usize,
    /// When true, `Page.enable` fails with `Debugger is not attached to the tab` until `debugger.attach` runs.
    detached_until_attach: bool,
    /// One-shot error returned by the next `Page.enable` even while attached.
    page_enable_once: Option<String>,
}

type SharedMock = Arc<Mutex<ProtectedMock>>;

async fn connected_protected(profile: &str, next_tab: i64, mock: SharedMock) -> (Harness, Arc<Seen>, mpsc::UnboundedSender<Value>) {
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
                    let custom = mock.lock().unwrap().target_url.clone();
                    let tabs = params["tabIds"].as_array().into_iter().flatten().filter_map(Value::as_i64);
                    let pages: serde_json::Map<String, Value> = tabs
                        .map(|tab| {
                            let url = custom.clone().unwrap_or_else(|| format!("https://signin.example/passkey/{tab}"));
                            (tab.to_string(), json!({ "url": url, "title": "Sign in" }))
                        })
                        .collect();
                    json!({ "pages": pages })
                }
                "debugger.attach" => {
                    let gate = mock.lock().unwrap().attach_gate.take();
                    if let Some((entered, release)) = gate {
                        let replies = replies.clone();
                        let mock = mock.clone();
                        let evict = params.get("evict") == Some(&Value::Bool(true));
                        tokio::spawn(async move {
                            let _ = entered.send(());
                            let _ = release.await;
                            let mut m = mock.lock().unwrap();
                            if evict {
                                m.evictions += 1;
                                m.attach_refuse = None;
                                m.command_refuse = None;
                                let _ = replies.send(json!({ "id": id, "result": {} }));
                            } else if let Some(err) = m.attach_refuse.clone() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                            } else {
                                let _ = replies.send(json!({ "id": id, "result": {} }));
                            }
                        });
                        continue;
                    }
                    let evict = params.get("evict") == Some(&Value::Bool(true));
                    let mut m = mock.lock().unwrap();
                    if evict {
                        m.evictions += 1;
                        let removed = m.attach_refuse.take().is_some() | m.command_refuse.take().is_some();
                        m.detached_until_attach = false;
                        m.evict_reply.take().unwrap_or_else(|| json!({ "evicted": u64::from(removed) }))
                    } else if let Some(err) = m.attach_refuse.clone() {
                        let _ = replies.send(json!({ "id": id, "error": err }));
                        continue;
                    } else {
                        m.detached_until_attach = false;
                        json!({})
                    }
                }
                "debugger.sendCommand" => {
                    let tab = params["tabId"].as_i64().unwrap();
                    let method = params["method"].as_str().unwrap_or("");
                    match method {
                        "Target.getTargetInfo" => {
                            let url = mock
                                .lock()
                                .unwrap()
                                .target_url
                                .clone()
                                .unwrap_or_else(|| format!("https://signin.example/passkey/{tab}"));
                            json!({
                                "targetInfo": {
                                    "targetId": format!("T{tab}"),
                                    "type": "page",
                                    "url": url,
                                    "title": "Sign in",
                                    "attached": true
                                }
                            })
                        }
                        "Page.getFrameTree" => {
                            let url = mock
                                .lock()
                                .unwrap()
                                .target_url
                                .clone()
                                .unwrap_or_else(|| format!("https://signin.example/passkey/{tab}"));
                            json!({
                                "frameTree": {
                                    "frame": { "id": format!("T{tab}"), "url": url, "loaderId": "L1" }
                                }
                            })
                        }
                        "Page.enable" => {
                            let err = {
                                let mut m = mock.lock().unwrap();
                                if let Some(err) = m.page_enable_once.take() {
                                    Some(err)
                                } else if m.detached_until_attach {
                                    Some(format!("Debugger is not attached to the tab with id: {tab}."))
                                } else {
                                    None
                                }
                            };
                            if let Some(err) = err {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({})
                        }
                        "Page.bringToFront" => {
                            if let Some(err) = mock.lock().unwrap().bring_to_front_refuse.clone() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({})
                        }
                        "Page.navigate" => {
                            if let Some(err) = mock.lock().unwrap().navigate_error.take() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({ "frameId": format!("T{tab}") })
                        }
                        "Page.createIsolatedWorld" => json!({ "executionContextId": 9 }),
                        "Runtime.callFunctionOn" => {
                            let detach_now = {
                                let mut m = mock.lock().unwrap();
                                if m.detach_on_next_call > 0 {
                                    m.detach_on_next_call -= 1;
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
                        "Runtime.evaluate" => {
                            let gate = mock.lock().unwrap().eval_gate.take();
                            if let Some((entered, release)) = gate {
                                let replies = replies.clone();
                                let mock = mock.clone();
                                tokio::spawn(async move {
                                    let _ = entered.send(());
                                    let _ = release.await;
                                    if let Some(err) = mock.lock().unwrap().command_refuse.clone() {
                                        let _ = replies.send(json!({ "id": id, "error": err }));
                                    } else {
                                        let _ = replies.send(json!({ "id": id, "result": { "result": { "type": "string", "value": "MacIntel" } } }));
                                    }
                                });
                                continue;
                            }
                            if let Some(err) = mock.lock().unwrap().command_refuse.clone() {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
                            json!({ "result": { "type": "string", "value": "MacIntel" } })
                        }
                        "Input.dispatchKeyEvent" => {
                            let detach_err = {
                                let mut m = mock.lock().unwrap();
                                m.key_dispatches += 1;
                                if let Some(err) = m.detach_on_next_key.take() {
                                    m.attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
                                    Some(err)
                                } else {
                                    None
                                }
                            };
                            if let Some(err) = detach_err {
                                let _ = replies.send(json!({ "id": id, "error": err }));
                                continue;
                            }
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

    // 4. Escape on an interactive, non-handoff tab evicts the popup and is spent on it, never reaching the page (#649).
    let esc = call_page_tool(&relay, "press", json!({ "tab": tab, "key": "Escape" })).await;
    assert!(!esc.is_error, "Escape should succeed after explicit eviction: {}", output_text(&esc));
    assert_eq!(mock.lock().unwrap().evictions, 1, "exactly one explicit eviction");
    assert!(
        seen.commands("debugger.attach").iter().any(|c| c["params"]["tabId"] == tab && c["params"]["evict"] == true),
        "expected debugger.attach with evict: true"
    );
    assert!(seen.cdp("Input.dispatchKeyEvent").is_empty() && output_text(&esc).contains("dismissed"), "{}", output_text(&esc));
    assert!(
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| !e.debugger_detached && !e.protected_ui)
    );
    assert!(!browse_core::protected_ui_eviction_allowed(tab));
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

    // Simulate mid-fill autofill detach while an explicit task-local eviction scope is held:
    // 1. Non-replayable Runtime.callFunctionOn triggers evict_and_reattach and returns INTERRUPTED_COMMAND (so fill retries).
    // 2. Task-local eviction stays active across setup_tab until the future exits.
    // 3. After the scope exits (before submit: true presses Enter), a passkey prompt on Enter is NOT evicted.
    browse_core::with_protected_ui_eviction(tab, async {
        mock.lock().unwrap().detach_on_next_call = 1;
        let err = cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap_err();
        assert!(
            err.to_string().contains("was cut off when another extension's UI took the debugger"),
            "mid-fill detach should return INTERRUPTED_COMMAND after evict_and_reattach: {err}"
        );
        assert_eq!(mock.lock().unwrap().evictions, 1, "autofill popup was explicitly evicted");
        assert!(browse_core::protected_ui_eviction_allowed(tab));
        // Retried call succeeds immediately.
        cdp.send("Runtime.callFunctionOn", json!({}), None).await.unwrap();
    })
    .await;
    assert!(!browse_core::protected_ui_eviction_allowed(tab));

    // Scope exited (as before `submit: true` presses Enter): a passkey prompt now is NOT evicted!
    mock.lock().unwrap().command_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    let enter_err = cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Enter" }), None).await.unwrap_err();
    assert!(enter_err.to_string().contains("Another extension's popup"), "{enter_err}");
    assert_eq!(mock.lock().unwrap().evictions, 1, "post-scope Enter must not evict passkey prompt");
}

/// Eviction authorization is lexically scoped via `tokio::task_local!`, isolating concurrent futures on the same
/// tab even without `serve::CALL` (e.g. `Promise.all` inside `execute`).
#[tokio::test]
async fn task_local_eviction_isolates_concurrent_execute_futures_on_same_tab() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-586-scope", 850, mock.clone()).await;
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let other_tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    let other_cdp = browser.cdp(other_tab).await.unwrap();

    // Pause a command inside an eviction scope while a concurrent sibling future (no serve::CALL, like `execute`'s
    // Promise.all) runs on the SAME tab and another runs on a DIFFERENT tab: neither inherits eviction authorization.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    mock.lock().unwrap().eval_gate = Some((entered_tx, release_rx));
    let cdp_evict = cdp.clone();
    let cdp_sibling = cdp.clone();
    let mock_sibling = mock.clone();
    let (evict_res, sibling_res) = tokio::join!(
        browse_core::with_protected_ui_eviction(tab, async move {
            cdp_evict.send("Runtime.evaluate", json!({ "expression": "1" }), None).await
        }),
        async move {
            entered_rx.await.unwrap();
            mock_sibling.lock().unwrap().command_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
            let sibling_err = cdp_sibling.send("Runtime.evaluate", json!({ "expression": "2" }), None).await.unwrap_err();
            let other_err = browse_core::with_protected_ui_eviction(tab, async {
                other_cdp.send("Runtime.evaluate", json!({ "expression": "3" }), None).await
            })
            .await
            .unwrap_err();
            assert_eq!(mock_sibling.lock().unwrap().evictions, 0, "neither sibling nor other tab may evict");
            let _ = release_tx.send(());
            (sibling_err, other_err)
        },
    );
    assert!(sibling_res.0.to_string().contains("Another extension's popup"), "{}", sibling_res.0);
    assert!(sibling_res.1.to_string().contains("Another extension's popup"), "{}", sibling_res.1);
    assert!(evict_res.is_ok(), "scoped future recovered after eviction: {evict_res:?}");
    assert_eq!(mock.lock().unwrap().evictions, 1, "only the authorized future evicted");
}

/// Blocker 2: a mid-flight detach converted with the attach refusal must NOT replay non-idempotent keystrokes.
#[tokio::test]
async fn mid_input_detach_with_attach_refusal_does_not_duplicate_keystroke() {
    let mock = SharedMock::default();
    let (h, _seen, _events) = connected_protected("profile-586-keydup", 860, mock.clone()).await;
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    mock.lock().unwrap().detach_on_next_key =
        Some("Detached while handling command. (Cannot access a chrome-extension:// URL of different extension)".into());
    let err = browse_core::with_protected_ui_eviction(tab, async {
        cdp.send("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a" }), None).await
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("was cut off when another extension's UI took the debugger"), "{err}");
    assert_eq!(mock.lock().unwrap().evictions, 1, "autofill popup was evicted");
    assert_eq!(mock.lock().unwrap().key_dispatches, 1, "interrupted keystroke must never be replayed");
}

/// Blocker 4: reading a detached tab during an active handoff returns ProtectedUi without re-entrant lock panic.
#[tokio::test]
async fn detached_tab_read_during_handoff_returns_protected_ui_without_panicking() {
    let mock = SharedMock::default();
    let (h, _seen, events) = connected_protected("profile-586-handoff-read", 870, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("tab detached", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)).await;

    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Approve passkey", Duration::from_secs(30)).await });
    eventually("handoff waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();

    let err = cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap_err();
    assert!(err.to_string().contains("Another extension's popup"), "{err}");

    mock.lock().unwrap().attach_refuse = None;
    relay.complete_handoff(tab, &hid);
    let _ = handoff.await.unwrap().unwrap();
}

/// Blocker 5: deferred recovery (after Continue encounters a still-open prompt) still enforces the domain allowlist.
#[tokio::test]
async fn deferred_recovery_enforces_domain_allowlist() {
    let mock = SharedMock::default();
    mock.lock().unwrap().target_url = Some("https://allowed.example/login".into());
    let (h, seen, events) = connected_protected("profile-586-allowlist", 880, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let options = TabOptions { allowed_origins: Some(vec!["https://allowed.example".into()]), ..TabOptions::default() };
    let tab = browser.open_tab(None, &options).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    // Prompt opens, handoff runs, user clicks Continue while prompt is STILL open -> recovery is deferred.
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("detached", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)).await;

    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Sign in", Duration::from_secs(30)).await });
    eventually("handoff active", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();
    relay.complete_handoff(tab, &hid);
    assert_eq!(handoff.await.unwrap().unwrap().outcome, "continued");

    // While still blocked, the page redirects to a disallowed origin, then the prompt closes.
    mock.lock().unwrap().target_url = Some("https://evil.example/steal".into());
    mock.lock().unwrap().attach_refuse = None;

    // On-demand recovery must enforce the allowlist, refuse the command on the disallowed origin, and blank the tab.
    let err = cdp.send("Runtime.evaluate", json!({ "expression": "document.cookie" }), None).await.unwrap_err();
    assert!(err.to_string().contains("Domain allowlist"), "{err}");
    eventually("tab blanked to about:blank", || {
        seen.cdp("Page.navigate").iter().any(|c| c["params"]["params"]["url"] == "about:blank")
    })
    .await;
}

/// Blocker 6: cancelling `reattach_after_handoff` while awaiting `setup_tab` preserves `debugger_detached`.
#[tokio::test]
async fn cancelled_reattach_after_handoff_does_not_strand_detached_tab() {
    let mock = SharedMock::default();
    let (h, _seen, events) = connected_protected("profile-586-cancel", 890, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("detached", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)).await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    mock.lock().unwrap().attach_refuse = None;
    mock.lock().unwrap().attach_gate = Some((entered_tx, release_rx));

    let rr = relay.clone();
    let task = tokio::spawn(async move { rr.reattach_after_handoff(tab).await });
    entered_rx.await.unwrap();
    task.abort();
    let _ = task.await;
    let _ = release_tx.send(());

    assert!(
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached),
        "debugger_detached must remain true if reattach_after_handoff is cancelled mid-setup"
    );
    // Next command recovers cleanly on demand.
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached));
}

/// Blocker 7: `navigate` without `tab` preserves the newly opened tab (never closes it) when a passkey prompt
/// detaches Chrome during `Page.navigate`, returning its tab ID and protected-UI guidance.
#[tokio::test]
async fn navigate_new_tab_preserves_tab_when_prompt_detaches_during_page_navigate() {
    let mock = SharedMock::default();
    mock.lock().unwrap().navigate_error = Some(format!(
        "{}https://login.example/passkey\nCannot access a chrome-extension:// URL of different extension",
        crate::relay::NAVIGATE_DETACHED
    ));
    let (h, seen, _events) = connected_protected("profile-586-navnew", 900, mock.clone()).await;
    let relay = h.handle.relay.clone();

    let out = call_page_tool(&relay, "navigate", json!({ "url": "https://login.example/passkey" })).await;
    assert!(!out.is_error, "expected live tab + warning, got error: {}", output_text(&out));
    let parsed: Value = serde_json::from_str(&output_text(&out)).unwrap();
    let tab = parsed["tab"].as_i64().expect("tab id returned");
    assert_eq!(parsed["browser"], "test-chrome");
    assert_eq!(parsed["url"], "https://login.example/passkey");
    assert!(parsed["warning"].as_str().is_some_and(|w| w.contains("Another extension's popup")), "{parsed}");
    assert!(relay.st().tabs.contains_key(&tab), "tab must remain open and registered");
    assert!(seen.commands("tabs.remove").is_empty(), "must never close tab when prompt detached Page.navigate");
    assert_eq!(mock.lock().unwrap().evictions, 0, "must never evict prompt");
}

/// Fix 3: `allowedOrigins` is enforced on `NAVIGATE_DETACHED` (both returning an allowlist error and closing a
/// newly opened tab instead of returning a fake success) and on detached `try_reattach_now` via `tabs.pages`.
#[tokio::test]
async fn allowed_origins_enforced_on_navigate_detached_and_detached_reattach() {
    let mock = SharedMock::default();
    mock.lock().unwrap().navigate_error = Some(format!(
        "{}https://evil.example/phish\nCannot access a chrome-extension:// URL of different extension",
        crate::relay::NAVIGATE_DETACHED
    ));
    let (h, seen, events) = connected_protected("profile-586-allow-nav", 910, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();

    // 1. navigate (without tab) with allowedOrigins 302-redirects to disallowed origin + passkey detach:
    //    must fail with Domain allowlist and close the newly opened tab.
    let out = call_page_tool(
        &relay,
        "navigate",
        json!({ "url": "https://allowed.example/start", "allowedOrigins": ["https://allowed.example"] }),
    )
    .await;
    assert!(out.is_error, "disallowed NAVIGATE_DETACHED must error: {}", output_text(&out));
    assert!(output_text(&out).contains("Domain allowlist"), "{}", output_text(&out));
    assert!(!seen.commands("tabs.remove").is_empty(), "newly opened tab must be closed on allowlist violation");

    // 2. Detached tab whose URL drifted off-allowlist while blocked: try_reattach_now checks tabs.pages URL and
    //    returns Domain allowlist (not ProtectedUi) + blanks the tab.
    mock.lock().unwrap().target_url = Some("https://allowed.example/home".into());
    let options = TabOptions { allowed_origins: Some(vec!["https://allowed.example".into()]), ..TabOptions::default() };
    let tab = browser.open_tab(None, &options).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();
    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("detached", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)).await;
    mock.lock().unwrap().target_url = Some("https://evil.example/redirected".into());
    let err = cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap_err();
    assert!(err.to_string().contains("Domain allowlist"), "expected allowlist error, got: {err}");
    eventually("blanked to about:blank", || {
        seen.cdp("Page.navigate").iter().any(|c| c["params"]["params"]["url"] == "about:blank")
    })
    .await;
}

/// Fix 2 (Bug #3): `debugger.detached { reattached: true }` racing with `handoff` marks `debugger_detached = true`
/// and defers setup until `Continue`, so `reattach_after_handoff` re-enables `Page.enable` and `Target.setAutoAttach`.
#[tokio::test]
async fn renewed_debugger_during_handoff_reenables_cdp_domains_after_continue() {
    let mock = SharedMock::default();
    let (h, seen, events) = connected_protected("profile-586-renew-handoff", 920, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Approve passkey", Duration::from_secs(30)).await });
    eventually("handoff active", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();

    let page_enables_before = seen.cdp("Page.enable").len();
    let auto_attaches_before = seen.cdp("Target.setAutoAttach").len();
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "reattached": true }
        }))
        .unwrap();
    eventually("marked detached during handoff", || {
        relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)
    })
    .await;
    assert_eq!(seen.cdp("Page.enable").len(), page_enables_before, "must not run setup while handoff waits");

    relay.complete_handoff(tab, &hid);
    assert_eq!(handoff.await.unwrap().unwrap().outcome, "continued");
    assert!(seen.cdp("Page.enable").len() > page_enables_before, "Page.enable must run after Continue");
    assert!(seen.cdp("Target.setAutoAttach").len() > auto_attaches_before, "Target.setAutoAttach must run after Continue");
    assert!(relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached));
}

/// Fix 2 (Bug #2): background `reattach` serializes on `reattach_lock` with `evict_and_reattach` so a failing
/// non-evicting attempt can never stamp `debugger_detached`/`protected_ui` onto a freshly evicted healthy tab.
#[tokio::test]
async fn background_reattach_serializes_with_evict_and_reattach() {
    let mock = SharedMock::default();
    let (h, _seen, events) = connected_protected("profile-586-race", 930, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    // Pause background `reattach`'s non-evicting attach on `attach_gate`, then fire concurrent `evict_and_reattach`.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    {
        let mut m = mock.lock().unwrap();
        m.attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
        m.attach_gate = Some((entered_tx, release_rx));
    }
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    entered_rx.await.unwrap();

    // Start evicting command while background reattach holds reattach_lock: must wait, then evict cleanly.
    let cdp_evict = cdp.clone();
    let evict_task = tokio::spawn(browse_core::with_protected_ui_eviction(tab, async move {
        cdp_evict.send("Runtime.evaluate", json!({ "expression": "1" }), None).await
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mock.lock().unwrap().evictions, 0, "evict must wait behind reattach_lock");

    // Release background reattach (it fails + marks blocked under lock, then sleeps 2 s); evict then runs and wins.
    let _ = release_tx.send(());
    evict_task.await.unwrap().unwrap();
    assert_eq!(mock.lock().unwrap().evictions, 1);
    assert!(
        relay
            .st()
            .tabs
            .get(&tab)
            .and_then(|t| t.extension())
            .is_some_and(|e| !e.debugger_detached && !e.protected_ui),
        "healthy attachment after eviction must not be clobbered"
    );
}

/// Fix 6: `show_handoff_tab` (`browse show`) succeeds on a detached passkey handoff by falling back to `tabs.focus`.
#[tokio::test]
async fn show_handoff_tab_focuses_detached_passkey_handoff() {
    let mock = SharedMock::default();
    let (h, seen, events) = connected_protected("profile-586-show", 940, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;

    mock.lock().unwrap().attach_refuse = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("detached", || relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.debugger_detached)).await;

    let hr = relay.clone();
    let handoff = tokio::spawn(async move { hr.run_handoff(tab, "Approve passkey", Duration::from_secs(30)).await });
    eventually("handoff waiting", || relay.st().handoffs.contains_key(&tab)).await;
    let hid = relay.st().handoffs[&tab].id.clone();

    let shown = relay.show_handoff_tab(Some(tab)).await.expect("show_handoff_tab must succeed while detached");
    assert_eq!(shown["tab"], tab);
    assert!(seen.commands("tabs.focus").iter().any(|c| c["params"]["tabId"] == tab), "expected tabs.focus command");
    assert!(seen.cdp("Page.bringToFront").is_empty(), "detached tab should skip CDP Page.bringToFront");

    mock.lock().unwrap().attach_refuse = None;
    relay.complete_handoff(tab, &hid);
    let _ = handoff.await.unwrap().unwrap();
}

/// Regression: stale `already_attached = true` never drops a tab on back-to-back detach after `reattached: true`
/// and never livelocks background `reattach` when Chrome detaches after attach during the 2 s retry sleep.
#[tokio::test]
async fn stale_already_attached_retries_debugger_attach_cleanly() {
    let mock = SharedMock::default();
    let (h, seen, events) = connected_protected("profile-586-stale-attach", 950, mock.clone()).await;
    let relay = h.handle.relay.clone();
    let browser = h.handle.browser();
    let tab = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    let cdp = browser.cdp(tab).await.unwrap();

    // 1. Back-to-back detach after `reattached: true`: Page.enable sees "not attached" before protected_ui is set;
    //    setup_reattach must fall back to debugger.attach instead of removing the tab.
    let attaches_before = seen.commands("debugger.attach").len();
    mock.lock().unwrap().detached_until_attach = true;
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "reattached": true }
        }))
        .unwrap();
    eventually("reattached after back-to-back detach", || {
        !mock.lock().unwrap().detached_until_attach
            && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| !e.debugger_detached)
    })
    .await;
    assert_eq!(seen.commands("debugger.attach").len(), attaches_before + 1);
    assert!(seen.commands("tabs.remove").is_empty(), "tab must not be dropped on back-to-back detach");

    // 2. Post-attach detach during the 2 s retry sleep: attach succeeds, Page.enable hits ProtectedUi, then Chrome
    //    detaches while sleeping (and a duplicate debugger.detached is ignored while reattaching). Next retry must
    //    reset already_attached = false and call debugger.attach cleanly instead of livelocking.
    let attaches_before = seen.commands("debugger.attach").len();
    mock.lock().unwrap().page_enable_once = Some("Cannot access a chrome-extension:// URL of different extension".into());
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually("first retry attached then blocked on Page.enable", || {
        seen.commands("debugger.attach").len() == attaches_before + 1
            && mock.lock().unwrap().page_enable_once.is_none()
            && relay.st().tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.protected_ui && e.reattaching)
    })
    .await;
    mock.lock().unwrap().detached_until_attach = true;
    events
        .send(json!({
            "method": "debugger.detached",
            "params": { "tabId": tab, "reason": "target_closed", "blocked": true, "protectedUi": true }
        }))
        .unwrap();
    eventually_within("2 s retry calls debugger.attach cleanly", Duration::from_secs(5), || {
        !mock.lock().unwrap().detached_until_attach
            && relay
                .st()
                .tabs
                .get(&tab)
                .and_then(|t| t.extension())
                .is_some_and(|e| !e.debugger_detached && !e.protected_ui)
    })
    .await;
    assert_eq!(seen.commands("debugger.attach").len(), attaches_before + 2);
    cdp.send("Runtime.evaluate", json!({ "expression": "1" }), None).await.unwrap();
}
#[path = "protected_ui_reopen_tests.rs"]
mod reopen;
