//! Cross-session `in-app` tab isolation (`roots`), `POST /tabs/show` visibility, `sessions.sync`,
//! and main-frame replacement (`ReopenNav`) URL/title tracking tests.

use super::*;

pub(super) async fn register_with_roots(
    port: u16,
    token: &str,
    sessions: &[&str],
    roots: Value,
) -> (Socket, Value) {
    let mut socket = connect_in_app(port, Some(token), None).await.expect("in-app upgrade accepted");
    send(
        &mut socket,
        json!({
            "method": "hello",
            "params": {
                "protocolVersion": EXTENSION_PROTOCOL_VERSION,
                "driverVersion": IN_APP_DRIVER_VERSION,
                "browserVersion": "134.0.0",
                "capabilities": ["tabs.focus"],
                "sessions": sessions,
                "roots": roots,
            }
        }),
    )
    .await;
    let ready = next(&mut socket).await;
    assert_eq!(ready["event"], "relay.ready");
    (socket, ready)
}

async fn post_tabs_show(
    port: u16,
    token: &str,
    client: Option<&str>,
    session: Option<&str>,
    body: Value,
) -> (u16, Value) {
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str())];
    if let Some(client) = client {
        headers.push((browse_core::CLIENT_HEADER, client));
    }
    if let Some(session) = session {
        headers.push((browse_core::SESSION_HEADER, session));
    }
    let bytes = serde_json::to_vec(&body).unwrap();
    let resp = crate::client::request(port, "POST", "/tabs/show", &headers, Some(&bytes), Duration::from_secs(5))
        .await
        .unwrap();
    (resp.status, resp.json().unwrap_or(Value::Null))
}

#[tokio::test]
async fn roots_isolate_tabs_across_open_desktop_sessions_and_share_with_subagents() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    relay.tools.write().unwrap().extend(browse_page::tools());

    let (socket, _) = register_with_roots(
        port,
        &token,
        &["ses_a", "ses_a_sub", "ses_c"],
        json!({
            "ses_a": "ses_a",
            "ses_a_sub": "ses_a",
            "ses_c": "ses_c",
            "bad key": "ses_a",
            "ses_x": "bad val",
            "ses_num": 42,
        }),
    )
    .await;
    let (_desktop, events) = spawn_fake_desktop(socket);

    // Invalid roots entries are ignored; owner_root: None fails closed.
    {
        let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
        assert_eq!(entry.in_app_sessions.as_ref().unwrap().read().unwrap().roots.len(), 3);
        let none_visible = crate::serve::CLIENT_NAME.sync_scope(Some("opencode".into()), || {
            crate::serve::SESSION_ID.sync_scope(Some("ses_a".into()), || entry.tab_visible_to_caller(None))
        });
        assert!(!none_visible);
    }

    // Session A opens a tab (keepOpen: false, chosen id, shared group).
    let opened = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_a"),
            "tabs",
            json!({
                "action": "new",
                "browser": "in-app",
                "id": "col-test",
                "group": "shared",
                "keepOpen": false,
                "url": "file:///workspace/secret.html",
            }),
        )
        .await,
    );
    let tab = opened["tab"].as_i64().unwrap();

    // A popup opened from Session A's tab inherits Session A's owner_root.
    events
        .send(json!({
            "type": "event",
            "event": "tabs.opened",
            "params": { "targetId": "cef-popup-1", "openerTargetId": "cef-target-1", "url": "about:blank" }
        }))
        .unwrap();
    eventually("popup adopted", || relay.st().tabs.active_count() == 2).await;

    // Subagent sharing root ses_a sees both tabs and can navigate Session A's tab.
    let sub_status = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a_sub"), "status", json!({})).await);
    assert_eq!(sub_status["extension"]["activeTargets"], 2);
    assert_eq!(sub_status["extension"]["browsers"][0]["tabs"], 2);
    assert_eq!(sub_status["tabs"].as_array().unwrap().len(), 2);
    let sub_list = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a_sub"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(sub_list["tabs"].as_array().unwrap().len(), 2);

    // Open Desktop Session C (different root) sees the in-app driver, but zero of Session A's tabs.
    let c_status = call_json(&call_as(port, &token, Some("opencode"), Some("ses_c"), "status", json!({})).await);
    assert_eq!(c_status["connected"], true);
    assert_eq!(c_status["extension"]["browsers"][0]["id"], IN_APP_ID);
    assert_eq!(c_status["extension"]["browsers"][0]["tabs"], 0);
    assert_eq!(c_status["extension"]["activeTargets"], 0);
    assert_eq!(c_status["tabs"], json!([]));

    let c_list = call_json(&call_as(port, &token, Some("opencode"), Some("ses_c"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(c_list["tabs"], json!([]));

    // Chosen-id collision does not leak metadata or mutate Session A's keepOpen.
    let collision = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_c"),
        "tabs",
        json!({ "action": "new", "browser": "in-app", "id": "col-test", "keepOpen": true }),
    )
    .await;
    assert_eq!(collision["isError"], true, "{collision}");
    let col_msg = call_text(&collision);
    assert_eq!(col_msg, "Tab id `col-test` is already in use; choose a different id.");
    assert!(!col_msg.contains("secret.html"));
    assert!(!relay.st().tabs.get(&tab).unwrap().options.keep_open, "keepOpen must not be mutated");

    // Stale-ref click on Session A's tab is refused as not a browse tab (no snapshot/read-only leak).
    let click = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_c"),
        "click",
        json!({ "tab": tab, "ref": "e999" }),
    )
    .await;
    assert_eq!(click["isError"], true, "{click}");
    assert!(call_text(&click).contains(&format!("Tab {tab} isn't a browse tab")), "{click}");

    // Group close by Session C does not touch Session A's tabs.
    let close_group = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_c"), "tabs", json!({ "action": "close", "group": "shared" })).await,
    );
    assert_eq!(close_group["closed"], json!([]));
    assert_eq!(relay.st().tabs.active_count(), 2);
}

#[tokio::test]
async fn tabs_show_returns_404_without_leaking_for_unauthorized_callers() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    let (socket, _) = register_with_roots(
        port,
        &token,
        &["ses_a", "ses_a_sub", "ses_c"],
        json!({ "ses_a": "ses_a", "ses_a_sub": "ses_a", "ses_c": "ses_c" }),
    )
    .await;
    let (desktop, _events) = spawn_fake_desktop(socket);

    let tab = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();

    let _started = relay.start_handoff(tab, "Sign in", Duration::from_secs(30), None).await.unwrap();

    for (client, session) in [
        (None, None),
        (None, Some("ses_c")),
        (None, Some("ses_a")),
        (Some("opencode"), None),
        (Some("opencode"), Some("ses_b")),
        (Some("opencode"), Some("ses_c")),
        (Some("claude-code"), Some("ses_a")),
    ] {
        for body in [json!({ "tab": tab }), json!({})] {
            let (status, resp) = post_tabs_show(port, &token, client, session, body.clone()).await;
            assert_eq!(status, 404, "client={client:?} session={session:?} body={body}: {resp}");
            let text = resp.to_string();
            assert!(!text.contains("in-app") && !text.contains("OpenCode Desktop"), "{text}");
        }
    }
    assert!(desktop.focuses.lock().unwrap().is_empty(), "tabs.focus must not be sent");

    // Owning root's subagent succeeds and forwards callerSessionId.
    let (status, resp) = post_tabs_show(port, &token, Some("opencode"), Some("ses_a_sub"), json!({ "tab": tab })).await;
    assert_eq!(status, 200, "{resp}");
    let focuses = desktop.focuses.lock().unwrap();
    assert_eq!(focuses.len(), 1);
    assert_eq!(focuses[0]["targetId"], "cef-target-1");
    assert_eq!(focuses[0]["callerSessionId"], "ses_a_sub");
}

#[tokio::test]
async fn reopen_nav_main_frame_id_change_updates_url_and_title() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    relay.tools.write().unwrap().extend(browse_page::tools());

    let (mut socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;

    // Fake Desktop that replaces the main frame ID on every Page.navigate (like CEF ReopenNav)
    // and refuses Page.createIsolatedWorld for stale frame IDs.
    tokio::spawn(async move {
        let mut next_target = 0u64;
        let mut next_frame = 0u64;
        let mut frames: HashMap<String, (String, String, String)> = HashMap::new(); // target -> (frame_id, url, title)
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = req.get("id").and_then(Value::as_u64) else { continue };
            let method = req["method"].as_str().unwrap_or_default();
            let params = &req["params"];
            match method {
                "tabs.open" => {
                    next_target += 1;
                    next_frame += 1;
                    let tid = format!("t-{next_target}");
                    frames.insert(tid.clone(), (format!("frame-{next_frame}"), "about:blank".into(), String::new()));
                    let _ = socket.send(Message::Text(json!({ "id": id, "result": { "targetId": tid } }).to_string().into())).await;
                }
                "cdp.send" => {
                    let tid = params["targetId"].as_str().unwrap_or_default().to_string();
                    let cdp_method = params["method"].as_str().unwrap_or_default();
                    let cdp_params = &params["params"];
                    match cdp_method {
                        "Page.getFrameTree" => {
                            let (fid, url, _) = frames.get(&tid).cloned().unwrap();
                            let reply = json!({
                                "id": id,
                                "result": { "frameTree": { "frame": { "id": fid, "loaderId": format!("l-{fid}"), "url": url, "securityOrigin": "", "mimeType": "text/html" } } }
                            });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        "Page.navigate" => {
                            next_frame += 1;
                            let new_fid = format!("frame-{next_frame}");
                            let requested = cdp_params["url"].as_str().unwrap_or("about:blank");
                            let (committed, title, empty_parent) = if let Some(rest) = requested.strip_prefix("file:///") {
                                (format!("oc-preview://preview/{rest}"), "Clicker".to_string(), true)
                            } else {
                                (requested.to_string(), "Home".to_string(), false)
                            };
                            frames.insert(tid.clone(), (new_fid.clone(), committed.clone(), title));
                            let loader = format!("l-{new_fid}");
                            let _ = socket.send(Message::Text(json!({ "id": id, "result": { "frameId": new_fid, "loaderId": loader } }).to_string().into())).await;
                            let mut frame_obj = json!({ "id": new_fid, "loaderId": loader, "url": committed });
                            if empty_parent {
                                frame_obj["parentId"] = "".into();
                            }
                            let nav = json!({
                                "type": "event",
                                "event": "cdp.event",
                                "params": { "targetId": tid, "method": "Page.frameNavigated", "params": { "frame": frame_obj } }
                            });
                            let loaded = json!({
                                "type": "event",
                                "event": "cdp.event",
                                "params": { "targetId": tid, "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } }
                            });
                            let _ = socket.send(Message::Text(nav.to_string().into())).await;
                            let _ = socket.send(Message::Text(loaded.to_string().into())).await;
                        }
                        "Page.createIsolatedWorld" => {
                            let asked = cdp_params["frameId"].as_str().unwrap_or_default();
                            let current = frames.get(&tid).map(|(f, _, _)| f.as_str()).unwrap_or_default();
                            let reply = if asked == current {
                                json!({ "id": id, "result": { "executionContextId": next_frame + 100 } })
                            } else {
                                json!({ "id": id, "error": { "code": "protocol", "message": "No frame for given id found" } })
                            };
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                            let (_, url, title) = frames.get(&tid).cloned().unwrap();
                            let reply = json!({ "id": id, "result": { "result": { "type": "object", "value": [url, title] } } });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        _ => {
                            let _ = socket.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into())).await;
                        }
                    }
                }
                _ => {
                    let _ = socket.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into())).await;
                }
            }
        }
    });

    // 1. Initial open with file:// that swaps frame-1 -> frame-2 (with empty parentId).
    let opened = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_a"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "url": "file:///workspace/clicker.html" }),
        )
        .await,
    );
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!(opened["url"], "oc-preview://preview/workspace/clicker.html");
    assert_eq!(opened["title"], "Clicker");

    // 2. Subsequent navigate on the same tab swaps frame-2 -> frame-3 (file -> http ReopenNav).
    let nav = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_a"),
        "navigate",
        json!({ "tab": tab, "url": "http://127.0.0.1:14199/" }),
    )
    .await;
    assert_ne!(nav["isError"], true, "{nav}");

    eventually("status url updated", || {
        relay.st().tabs.get(&tab).is_some_and(|t| t.url == "http://127.0.0.1:14199/")
    })
    .await;
    let status = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(status["tabs"][0]["url"], "http://127.0.0.1:14199/");

    let list = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(list["tabs"][0]["url"], "http://127.0.0.1:14199/");
    assert_eq!(list["tabs"][0]["title"], "Home");

    // 3. Even if entry.main_frame was somehow stale, tabs.list refreshes it from frames().
    relay.st().tabs.get_mut(&tab).unwrap().main_frame = Some("frame-1".into());
    relay.st().tabs.get_mut(&tab).unwrap().url = "about:blank".into();
    relay.st().tabs.get_mut(&tab).unwrap().title.clear();
    let list2 = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(list2["tabs"][0]["url"], "http://127.0.0.1:14199/");
    assert_eq!(list2["tabs"][0]["title"], "Home");
}

#[tokio::test]
async fn mac_meta_a_sends_select_all_even_if_initial_platform_probe_fails() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    h.handle.relay.tools.write().unwrap().extend(browse_page::tools());

    let (mut socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;
    let keys: Arc<Mutex<Vec<Value>>> = Arc::default();
    let recorded = keys.clone();
    tokio::spawn(async move {
        let mut platform_calls = 0u32;
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = req.get("id").and_then(Value::as_u64) else { continue };
            let params = &req["params"];
            let reply = match req["method"].as_str().unwrap_or_default() {
                "tabs.open" => json!({ "id": id, "result": { "targetId": "t-1" } }),
                "cdp.send" => match params["method"].as_str().unwrap_or_default() {
                    "Page.getFrameTree" => json!({
                        "id": id,
                        "result": { "frameTree": { "frame": { "id": "f-1", "loaderId": "l-1", "url": "https://example.com/", "securityOrigin": "", "mimeType": "text/html" } } }
                    }),
                    "Page.createIsolatedWorld" => json!({ "id": id, "result": { "executionContextId": 9 } }),
                    "Runtime.evaluate" if params["params"]["expression"] == "navigator.platform" => {
                        platform_calls += 1;
                        if platform_calls == 1 {
                            json!({ "id": id, "error": { "code": "protocol", "message": "not ready" } })
                        } else {
                            json!({ "id": id, "result": { "result": { "type": "string", "value": "MacIntel" } } })
                        }
                    }
                    "Input.dispatchKeyEvent" => {
                        recorded.lock().unwrap().push(params["params"].clone());
                        json!({ "id": id, "result": {} })
                    }
                    _ => json!({ "id": id, "result": {} }),
                },
                _ => json!({ "id": id, "result": {} }),
            };
            let _ = socket.send(Message::Text(reply.to_string().into())).await;
        }
    });

    let tab = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();

    // First page tool call triggers the failing initial navigator.platform probe.
    let _ = call_as(port, &token, Some("opencode"), Some("ses_a"), "press", json!({ "tab": tab, "key": "Escape" })).await;
    // Second call retries navigator.platform -> "MacIntel", so Meta+a sends commands: ["selectAll"].
    let pressed = call_as(port, &token, Some("opencode"), Some("ses_a"), "press", json!({ "tab": tab, "key": "Meta+a" })).await;
    assert_ne!(pressed["isError"], true, "{pressed}");

    let sent = keys.lock().unwrap();
    let key_a = sent.iter().find(|k| k["type"] == "rawKeyDown" && k["code"] == "KeyA").expect("KeyA rawKeyDown");
    assert_eq!(key_a["commands"], json!(["selectAll"]), "{key_a}");
}

#[tokio::test]
async fn auto_accept_dialog_answers_from_background_task_on_in_app_tab() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    h.handle.relay.tools.write().unwrap().extend(browse_page::tools());

    let (socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;
    let (desktop, events) = spawn_fake_desktop(socket);

    let tab = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();

    let armed = call_as(port, &token, Some("opencode"), Some("ses_a"), "dialog", json!({ "tab": tab, "auto": "accept" })).await;
    assert_ne!(armed["isError"], true, "{armed}");

    events
        .send(json!({
            "type": "event",
            "event": "cdp.event",
            "params": {
                "targetId": "cef-target-1",
                "method": "Page.javascriptDialogOpening",
                "params": { "url": "https://example.com/", "message": "Proceed?", "type": "confirm", "hasBrowserHandler": true }
            }
        }))
        .unwrap();

    eventually("Page.handleJavaScriptDialog sent", || {
        desktop.cdp.lock().unwrap().iter().any(|p| {
            p["targetId"] == "cef-target-1"
                && p["method"] == "Page.handleJavaScriptDialog"
                && p["params"]["accept"] == true
        })
    })
    .await;
}

#[tokio::test]
async fn tabs_list_preserves_scrubbed_display_url_over_oc_preview_location_href() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    let (mut socket, _) = register_in_app(port, &token, "134.0.0", &["ses_a"]).await;
    tokio::spawn(async move {
        let mut display_url = "about:blank".to_string();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = req.get("id").and_then(Value::as_u64) else { continue };
            let params = &req["params"];
            match req["method"].as_str().unwrap_or_default() {
                "tabs.open" => {
                    let _ = socket.send(Message::Text(json!({ "id": id, "result": { "targetId": "t-1" } }).to_string().into())).await;
                }
                "cdp.send" => match params["method"].as_str().unwrap_or_default() {
                    "Page.getFrameTree" => {
                        // Desktop's Post::Tree returns the scrubbed file:/// display URL.
                        let reply = json!({
                            "id": id,
                            "result": { "frameTree": { "frame": { "id": "f-1", "loaderId": "l-1", "url": display_url, "securityOrigin": "", "mimeType": "text/html" } } }
                        });
                        let _ = socket.send(Message::Text(reply.to_string().into())).await;
                    }
                    "Page.navigate" => {
                        display_url = params["params"]["url"].as_str().unwrap_or("about:blank").to_string();
                        let _ = socket.send(Message::Text(json!({ "id": id, "result": { "frameId": "f-1", "loaderId": "l-2" } }).to_string().into())).await;
                        let nav = json!({
                            "type": "event",
                            "event": "cdp.event",
                            "params": { "targetId": "t-1", "method": "Page.frameNavigated", "params": { "frame": { "id": "f-1", "loaderId": "l-2", "url": display_url } } }
                        });
                        let loaded = json!({
                            "type": "event",
                            "event": "cdp.event",
                            "params": { "targetId": "t-1", "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } }
                        });
                        let _ = socket.send(Message::Text(nav.to_string().into())).await;
                        let _ = socket.send(Message::Text(loaded.to_string().into())).await;
                    }
                    "Page.createIsolatedWorld" => {
                        let _ = socket.send(Message::Text(json!({ "id": id, "result": { "executionContextId": 5 } }).to_string().into())).await;
                    }
                    "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                        // Inside the page, location.href is the raw oc-preview:// URL.
                        let reply = json!({ "id": id, "result": { "result": { "type": "object", "value": ["oc-preview://uuid-123/index.html", "WS Index"] } } });
                        let _ = socket.send(Message::Text(reply.to_string().into())).await;
                    }
                    _ => {
                        let _ = socket.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into())).await;
                    }
                },
                _ => {
                    let _ = socket.send(Message::Text(json!({ "id": id, "result": {} }).to_string().into())).await;
                }
            }
        }
    });

    let opened = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_a"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "url": "file:///workspace/index.html" }),
        )
        .await,
    );
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!(opened["url"], "file:///workspace/index.html");
    assert_eq!(opened["title"], "WS Index");

    // tabs.list keeps the scrubbed URL and updates title.
    relay.st().tabs.get_mut(&tab).unwrap().title.clear();
    let list = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(list["tabs"][0]["url"], "file:///workspace/index.html");
    assert_eq!(list["tabs"][0]["title"], "WS Index");

    // If cached entry.url was blank, refresh_title falls back to the scrubbed top.url from frames().
    relay.st().tabs.get_mut(&tab).unwrap().url = "about:blank".into();
    let list2 = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(list2["tabs"][0]["url"], "file:///workspace/index.html");
    assert_eq!(list2["tabs"][0]["title"], "WS Index");
}
