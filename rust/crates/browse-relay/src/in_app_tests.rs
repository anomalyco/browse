//! Integration tests for `GET /in-app`: loopback + local-token auth, Origin rejection, hello handshake,
//! reserved `in-app` registration and replacement, `sessionID` forwarding, per-driver `file://` allowance,
//! OpenCode-only scoping, default target ordering, and `extension_status` staying extension-only.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use browse_core::{BrowserDriver, BrowserEvent, DriverError, DriverInfo, DriverResult, TabDriver, TargetId};
use tokio::sync::broadcast;

use super::*;
use crate::browser::BrowserRef;
use crate::in_app::{IN_APP_DRIVER_VERSION, IN_APP_ID, IN_APP_KEY, IN_APP_NAME, IN_APP_PROTOCOL, IN_APP_ROUTE};
use crate::protocol::{CLOSE_HELLO_OR_LIVENESS, CLOSE_INCOMPATIBLE, CLOSE_REPLACED, EXTENSION_PROTOCOL_VERSION};

#[path = "in_app_tests/isolation.rs"]
mod isolation;

struct DummyDriver {
    info: DriverInfo,
    events: broadcast::Sender<BrowserEvent>,
}

impl DummyDriver {
    fn new(protocol: &str, name: &str) -> Arc<Self> {
        Arc::new(Self {
            info: DriverInfo {
                id: name.to_lowercase(),
                name: name.into(),
                protocol: protocol.into(),
                transport: "ws".into(),
                browser: name.into(),
            },
            events: broadcast::channel(16).0,
        })
    }
}

#[async_trait]
impl BrowserDriver for DummyDriver {
    fn info(&self) -> &DriverInfo {
        &self.info
    }
    fn events(&self) -> broadcast::Receiver<BrowserEvent> {
        self.events.subscribe()
    }
    async fn open(&self, _url: Option<&str>, _opts: &TabOptions) -> DriverResult<TargetId> {
        Err(DriverError::Unsupported("dummy"))
    }
    async fn close(&self, _target: &TargetId) -> DriverResult<()> {
        Ok(())
    }
    async fn attach(&self, _target: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
        Err(DriverError::Unsupported("dummy"))
    }
}

async fn connect_in_app(port: u16, token: Option<&str>, origin: Option<&str>) -> Result<Socket, u16> {
    let mut request = format!("ws://127.0.0.1:{port}{IN_APP_ROUTE}").into_client_request().unwrap();
    if let Some(token) = token {
        request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    }
    if let Some(origin) = origin {
        request.headers_mut().insert("Origin", origin.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(resp.status().as_u16()),
        Err(other) => panic!("unexpected ws connect error: {other}"),
    }
}

fn in_app_hello(version: &str, sessions: &[&str], prefer_in_app: bool) -> Value {
    json!({
        "method": "hello",
        "params": {
            "protocolVersion": EXTENSION_PROTOCOL_VERSION,
            "driverVersion": IN_APP_DRIVER_VERSION,
            "browserVersion": version,
            "capabilities": ["tabs.focus"],
            "sessions": sessions,
            "preferInApp": prefer_in_app,
        }
    })
}

async fn register_in_app(port: u16, token: &str, version: &str, sessions: &[&str]) -> (Socket, Value) {
    register_in_app_with(port, token, version, sessions, false).await
}

async fn register_in_app_with(
    port: u16,
    token: &str,
    version: &str,
    sessions: &[&str],
    prefer_in_app: bool,
) -> (Socket, Value) {
    let mut socket = connect_in_app(port, Some(token), None).await.expect("in-app upgrade accepted");
    send(&mut socket, in_app_hello(version, sessions, prefer_in_app)).await;
    let ready = next(&mut socket).await;
    assert_eq!(ready["type"], "event");
    assert_eq!(ready["event"], "relay.ready");
    (socket, ready)
}

async fn get_extension_status(port: u16, token: &str, client: Option<&str>, session: Option<&str>) -> Value {
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str())];
    if let Some(client) = client {
        headers.push((browse_core::CLIENT_HEADER, client));
    }
    if let Some(session) = session {
        headers.push((browse_core::SESSION_HEADER, session));
    }
    crate::client::request(port, "GET", "/extension/status", &headers, None, Duration::from_secs(5))
        .await
        .unwrap()
        .json()
        .unwrap()
}

async fn recv_close_code(socket: &mut Socket) -> Option<u16> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = socket.next().await {
            match msg {
                Ok(Message::Close(frame)) => return frame.map(|f| u16::from(f.code)),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
        None
    })
    .await
    .expect("expected close frame")
}

async fn call_as(
    port: u16,
    token: &str,
    client: Option<&str>,
    session_id: Option<&str>,
    name: &str,
    arguments: Value,
) -> Value {
    let auth = format!("Bearer {token}");
    let mut headers = vec![("Authorization", auth.as_str())];
    if let Some(client) = client {
        headers.push((browse_core::CLIENT_HEADER, client));
    }
    if let Some(session_id) = session_id {
        headers.push((browse_core::SESSION_HEADER, session_id));
    }
    let body = serde_json::to_vec(&json!({ "name": name, "arguments": arguments })).unwrap();
    let resp = crate::client::request(port, "POST", "/tools/call", &headers, Some(&body), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(resp.status, 200, "body: {}", String::from_utf8_lossy(&resp.body));
    resp.json().unwrap()
}

fn call_text(output: &Value) -> String {
    output["content"][0]["text"].as_str().unwrap_or_default().to_string()
}

fn call_json(output: &Value) -> Value {
    assert_ne!(output["isError"], true, "unexpected tool error: {output}");
    serde_json::from_str(&call_text(output)).expect("tool output is JSON")
}

#[derive(Default)]
struct FakeDesktop {
    opens: Mutex<Vec<Value>>,
    cdp: Mutex<Vec<Value>>,
    closes: Mutex<Vec<Value>>,
    focuses: Mutex<Vec<Value>>,
    urls: Mutex<HashMap<String, String>>,
    next_target: AtomicU64,
}

fn spawn_fake_desktop(mut socket: Socket) -> (Arc<FakeDesktop>, mpsc::UnboundedSender<Value>) {
    let state = Arc::new(FakeDesktop::default());
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Value>();
    let shared = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(event) = ev_rx.recv() => {
                    if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                        break;
                    }
                }
                msg = socket.next() => {
                    let Some(Ok(Message::Text(text))) = msg else { break };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let Some(id) = req.get("id").and_then(Value::as_u64) else { continue };
                    let method = req["method"].as_str().unwrap_or_default();
                    let params = &req["params"];
                    match method {
                        "tabs.open" => {
                            shared.opens.lock().unwrap().push(params.clone());
                            let n = shared.next_target.fetch_add(1, Ordering::SeqCst) + 1;
                            let target_id = format!("cef-target-{n}");
                            shared.urls.lock().unwrap().insert(target_id.clone(), "about:blank".into());
                            let reply = json!({ "id": id, "result": { "targetId": target_id } });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        "tabs.close" => {
                            let target_id = params["targetId"].as_str().unwrap_or_default().to_string();
                            shared.closes.lock().unwrap().push(params.clone());
                            shared.urls.lock().unwrap().remove(&target_id);
                            let reply = json!({ "id": id, "result": {} });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        "tabs.focus" => {
                            shared.focuses.lock().unwrap().push(params.clone());
                            let reply = json!({ "id": id, "result": {} });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        "cdp.send" => {
                            shared.cdp.lock().unwrap().push(params.clone());
                            let target_id = params["targetId"].as_str().unwrap_or_default().to_string();
                            let cdp_method = params["method"].as_str().unwrap_or_default();
                            let cdp_params = &params["params"];
                            let frame_id = format!("frame-{target_id}");
                            let result = match cdp_method {
                                "Page.getFrameTree" => {
                                    let url = shared.urls.lock().unwrap().get(&target_id).cloned().unwrap_or_else(|| "about:blank".into());
                                    json!({
                                        "frameTree": {
                                            "frame": { "id": frame_id, "loaderId": "loader-1", "url": url, "securityOrigin": "", "mimeType": "text/html" }
                                        }
                                    })
                                }
                                "Page.navigate" => {
                                    let requested = cdp_params["url"].as_str().unwrap_or("about:blank");
                                    // Simulate OpenCode Desktop's preview.rs converting file:// to oc-preview://.
                                    let committed = if let Some(rest) = requested.strip_prefix("file:///") {
                                        format!("oc-preview://preview/{rest}")
                                    } else {
                                        requested.to_string()
                                    };
                                    shared.urls.lock().unwrap().insert(target_id.clone(), committed.clone());
                                    let reply = json!({ "id": id, "result": { "frameId": frame_id, "loaderId": "loader-2" } });
                                    let _ = socket.send(Message::Text(reply.to_string().into())).await;
                                    let nav = json!({
                                        "type": "event",
                                        "event": "cdp.event",
                                        "params": {
                                            "targetId": target_id,
                                            "method": "Page.frameNavigated",
                                            "params": { "frame": { "id": frame_id, "loaderId": "loader-2", "url": committed } }
                                        }
                                    });
                                    let loaded = json!({
                                        "type": "event",
                                        "event": "cdp.event",
                                        "params": {
                                            "targetId": target_id,
                                            "method": "Page.loadEventFired",
                                            "params": { "timestamp": 1.0 }
                                        }
                                    });
                                    let _ = socket.send(Message::Text(nav.to_string().into())).await;
                                    let _ = socket.send(Message::Text(loaded.to_string().into())).await;
                                    continue;
                                }
                                "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
                                "Runtime.evaluate" | "Runtime.callFunctionOn" => {
                                    let url = shared.urls.lock().unwrap().get(&target_id).cloned().unwrap_or_else(|| "about:blank".into());
                                    json!({ "result": { "type": "object", "value": [url, "Preview"] } })
                                }
                                _ => json!({}),
                            };
                            let reply = json!({ "id": id, "result": result });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                        _ => {
                            let reply = json!({ "id": id, "error": { "code": "unsupported", "message": format!("unsupported: {method}") } });
                            let _ = socket.send(Message::Text(reply.to_string().into())).await;
                        }
                    }
                }
            }
        }
    });
    (state, ev_tx)
}

#[tokio::test]
async fn rejects_missing_or_invalid_token_origin_and_non_get() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();

    assert_eq!(connect_in_app(port, None, None).await.unwrap_err(), 401);
    assert_eq!(connect_in_app(port, Some("wrong-token"), None).await.unwrap_err(), 401);

    // Query-string token is not accepted on /in-app.
    let query_req = format!("ws://127.0.0.1:{port}{IN_APP_ROUTE}?opencodeBrowserToken={token}")
        .into_client_request()
        .unwrap();
    let Err(tokio_tungstenite::tungstenite::Error::Http(resp)) = tokio_tungstenite::connect_async(query_req).await else {
        panic!("expected 401 for query token");
    };
    assert_eq!(resp.status().as_u16(), 401);

    // Any Origin header is rejected with 403, even with a valid token.
    assert_eq!(connect_in_app(port, Some(&token), Some("https://evil.example")).await.unwrap_err(), 403);
    assert_eq!(connect_in_app(port, None, Some("http://localhost:3000")).await.unwrap_err(), 403);

    // Non-GET and non-upgrade requests are rejected.
    let (post_status, _) = http(port, "POST", IN_APP_ROUTE, Some(&token), Some(json!({}))).await;
    assert_eq!(post_status, 405);
    let (get_status, _) = http(port, "GET", IN_APP_ROUTE, Some(&token), None).await;
    assert_eq!(get_status, 400);

    // Loopback helper rejects non-loopback peers and accepts IPv4/IPv6 loopback.
    assert!(crate::origins::is_local_peer(&"127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
    assert!(crate::origins::is_local_peer(&"[::1]:1234".parse::<SocketAddr>().unwrap()));
    assert!(!crate::origins::is_local_peer(&"192.168.1.10:1234".parse::<SocketAddr>().unwrap()));
    assert!(crate::origins::validate_in_app_origin(None).is_ok());
    assert!(crate::origins::validate_in_app_origin(Some("")).is_err());
}

#[tokio::test]
async fn rejects_bad_hello_and_incompatible_versions() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();

    let mut bad = connect_in_app(port, Some(&token), None).await.unwrap();
    send(&mut bad, json!({ "method": "ping" })).await;
    assert_eq!(recv_close_code(&mut bad).await, Some(CLOSE_HELLO_OR_LIVENESS));

    for params in [
        json!({ "driverVersion": IN_APP_DRIVER_VERSION }),
        json!({ "protocolVersion": 2, "driverVersion": IN_APP_DRIVER_VERSION }),
        json!({ "protocolVersion": 99, "driverVersion": IN_APP_DRIVER_VERSION }),
        json!({ "protocolVersion": EXTENSION_PROTOCOL_VERSION }),
        json!({ "protocolVersion": EXTENSION_PROTOCOL_VERSION, "driverVersion": 2 }),
    ] {
        let mut ws = connect_in_app(port, Some(&token), None).await.unwrap();
        send(&mut ws, json!({ "method": "hello", "params": params })).await;
        assert_eq!(recv_close_code(&mut ws).await, Some(CLOSE_INCOMPATIBLE), "params: {params}");
    }
    assert!(h.handle.relay.st().drivers.is_empty());
}

#[tokio::test]
async fn registers_reserved_id_replaces_cleanly_and_keeps_extension_status_extension_only() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    // Another driver named "In App" cannot steal the reserved "in-app" id.
    let other = relay
        .register_driver(DummyDriver::new("webdriver-bidi", "In App"), "driver:bidi:other".into(), "In App".into(), None, None, true)
        .await
        .unwrap();
    assert_eq!(other.id, "in-app-2");
    relay.disconnect_driver(&other, false).await;

    // POST /drivers/connect cannot claim the reserved key.
    let (status, _) = http(
        port,
        "POST",
        "/drivers/connect",
        Some(&token),
        Some(json!({ "protocol": "webdriver-bidi", "url": "ws://127.0.0.1:9222", "key": IN_APP_KEY })),
    )
    .await;
    assert_eq!(status, 400);

    let (mut first, ready) = register_in_app(port, &token, "134.0.1", &["ses_status"]).await;
    assert_eq!(ready["params"]["browserId"], IN_APP_ID);
    assert_eq!(ready["params"]["browserName"], IN_APP_NAME);
    assert_eq!(ready["params"]["protocolVersion"], EXTENSION_PROTOCOL_VERSION);
    assert_eq!(ready["params"]["driverVersion"], IN_APP_DRIVER_VERSION);

    // Not persisted to browsers.json.
    assert!(!relay.st().known.contains_key(IN_APP_KEY));

    // extension_status stays extension-only (browse install polls `connected` and `pairingState`).
    let (_, ext_cli) = http(port, "GET", "/extension/status", Some(&token), None).await;
    assert_eq!(ext_cli["connected"], false);
    assert_eq!(ext_cli["browserConnected"], false);
    assert_eq!(ext_cli["pairingState"], "not-seen");
    assert_eq!(ext_cli["browsers"], json!([]));

    let auth = format!("Bearer {token}");
    // OpenCode without a session ID also cannot see in-app.
    let ext_oc_no_session = crate::client::request(
        port,
        "GET",
        "/extension/status",
        &[("Authorization", auth.as_str()), (browse_core::CLIENT_HEADER, "opencode")],
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(ext_oc_no_session["browserConnected"], false);
    assert_eq!(ext_oc_no_session["browsers"], json!([]));

    let ext_oc = crate::client::request(
        port,
        "GET",
        "/extension/status",
        &[
            ("Authorization", auth.as_str()),
            (browse_core::CLIENT_HEADER, "opencode"),
            (browse_core::SESSION_HEADER, "ses_status"),
        ],
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap()
    .json()
    .unwrap();
    assert_eq!(ext_oc["connected"], false);
    assert_eq!(ext_oc["pairingState"], "not-seen");
    assert_eq!(ext_oc["browserConnected"], true);
    let browsers = ext_oc["browsers"].as_array().unwrap();
    assert_eq!(browsers.len(), 1);
    assert_eq!(browsers[0]["id"], IN_APP_ID);
    assert_eq!(browsers[0]["name"], IN_APP_NAME);
    assert_eq!(browsers[0]["protocol"], IN_APP_PROTOCOL);
    assert_eq!(browsers[0]["local"], true);
    assert_eq!(browsers[0]["version"], "134.0.1");

    // Reconnect replaces the previous connection cleanly with CLOSE_REPLACED (4001).
    let (_second, ready2) = register_in_app(port, &token, "134.0.2", &["ses_status"]).await;
    assert_eq!(ready2["params"]["browserId"], IN_APP_ID);
    assert_eq!(recv_close_code(&mut first).await, Some(CLOSE_REPLACED));
    let st = relay.st();
    assert_eq!(st.drivers.len(), 1);
    assert_eq!(st.drivers[0].id, IN_APP_ID);
    assert_eq!(st.drivers[0].version.as_deref(), Some("134.0.2"));
    assert!(st.drivers[0].connected());
}

#[tokio::test]
async fn forwards_session_id_allows_file_urls_and_handles_tab_events() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    relay.tools.write().unwrap().extend(browse_page::tools());

    let (socket, _) = register_in_app(port, &token, "134.0.0", &["ses_abc123"]).await;
    let (desktop, events) = spawn_fake_desktop(socket);

    // Open a file:// URL on in-app with a session ID.
    let opened = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_abc123"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "url": "file:///workspace/index.html", "group": "demo" }),
        )
        .await,
    );
    let tab = opened["tab"].as_i64().unwrap();
    assert_eq!(opened["browser"], IN_APP_ID);
    assert_eq!(opened["url"], "oc-preview://preview/workspace/index.html");
    assert!(opened.get("sessionId").is_none(), "sessionId must not leak into TabInfo");

    {
        let opens = desktop.opens.lock().unwrap();
        assert_eq!(opens.len(), 1);
        assert_eq!(opens[0]["sessionId"], "ses_abc123");
        assert_eq!(opens[0]["options"]["group"], "demo");
    }

    // Invalid session IDs (whitespace) are rejected rather than opening without a session.
    let bad_session = call_as(
        port,
        &token,
        Some("opencode"),
        Some("bad session id"),
        "tabs",
        json!({ "action": "new", "browser": "in-app" }),
    )
    .await;
    assert_eq!(bad_session["isError"], true, "{bad_session}");
    assert_eq!(desktop.opens.lock().unwrap().len(), 1);

    let opened2 = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_abc123"),
            "tabs",
            json!({ "action": "new", "browser": "in-app" }),
        )
        .await,
    );
    let tab2 = opened2["tab"].as_i64().unwrap();
    assert_eq!(desktop.opens.lock().unwrap()[1]["sessionId"], "ses_abc123");

    // Navigating an existing in-app tab to file:// works; chrome:// remains blocked.
    let nav_ok = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_abc123"),
        "navigate",
        json!({ "tab": tab, "url": "file:///workspace/second.html" }),
    )
    .await;
    assert_ne!(nav_ok["isError"], true, "{nav_ok}");
    let nav_blocked = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_abc123"),
        "tabs",
        json!({ "action": "new", "browser": "in-app", "url": "chrome://settings" }),
    )
    .await;
    assert_eq!(nav_blocked["isError"], true);
    assert!(call_text(&nav_blocked).contains("chrome:"), "{nav_blocked}");

    // tabs.crashed marks the tab crashed; tabs.closed removes it.
    events
        .send(json!({ "type": "event", "event": "tabs.crashed", "params": { "targetId": "cef-target-1" } }))
        .unwrap();
    eventually("tab marked crashed", || relay.st().tabs.is_crashed(tab)).await;

    events
        .send(json!({ "type": "event", "event": "tabs.closed", "params": { "targetId": "cef-target-2" } }))
        .unwrap();
    eventually("tab2 removed", || !relay.st().tabs.contains_key(&tab2)).await;
}

#[tokio::test]
async fn blocks_file_urls_on_external_browsers_and_does_not_leak_session_id() {
    if std::env::var("OPENCODE_BROWSER_ALLOW_FILE_URLS").is_ok_and(|v| v == "1") {
        return;
    }
    let (h, seen, _events) = connected("profile-ext-file", 210).await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    let ff = relay
        .register_driver(DummyDriver::new("firefox-webext", "Firefox"), "driver:ffext:p1".into(), "Firefox".into(), None, None, true)
        .await
        .unwrap();
    let (_in_app, _) = register_in_app(port, &token, "134.0.0", &["ses_secret"]).await;

    // Chrome extension (default) blocks file:// even for OpenCode.
    let chrome_refused = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_secret"),
        "tabs",
        json!({ "action": "new", "url": "file:///etc/hosts" }),
    )
    .await;
    assert_eq!(chrome_refused["isError"], true);
    assert!(call_text(&chrome_refused).contains("file:"), "{chrome_refused}");

    // Firefox driver blocks file:// even for OpenCode.
    let ff_refused = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_secret"),
        "tabs",
        json!({ "action": "new", "browser": ff.id, "url": "file:///etc/hosts" }),
    )
    .await;
    assert_eq!(ff_refused["isError"], true);
    assert!(call_text(&ff_refused).contains("file:"), "{ff_refused}");

    // Opening a normal tab on Chrome does not leak sessionId to the extension.
    let _ = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_secret"), "tabs", json!({ "action": "new" })).await,
    );
    let recorded = format!("{:?}", seen.0.lock().unwrap());
    assert!(!recorded.contains("ses_secret"), "sessionId leaked to extension: {recorded}");
}

#[tokio::test]
async fn scopes_in_app_and_its_tabs_to_opencode_clients() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();

    let (socket, _) = register_in_app(port, &token, "134.0.0", &["ses_1"]).await;
    let (_desktop, _events) = spawn_fake_desktop(socket);

    let opened = call_json(
        &call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_1"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "id": "preview-1", "group": "shared" }),
        )
        .await,
    );
    let tab = opened["tab"].as_i64().unwrap();

    h.handle.relay.tools.write().unwrap().extend(browse_page::tools());
    for (client, session) in [
        (None, None),
        (Some(""), None),
        (Some("claude-code"), None),
        (Some("claude-code"), Some("ses_1")),
        (Some("cursor"), None),
        (Some("opencode"), None),
        (Some("opencode"), Some("")),
        (Some("opencode"), Some("bad session")),
        (Some("opencode"), Some("ses_tui_other")),
    ] {
        let status = call_json(&call_as(port, &token, client, session, "status", json!({})).await);
        assert_eq!(status["connected"], false, "client={client:?} session={session:?}: {status}");
        assert_eq!(status["extension"]["browsers"], json!([]), "client={client:?} session={session:?}");
        assert_eq!(status["extension"]["activeTargets"], 0, "client={client:?} session={session:?}");
        assert_eq!(status["tabs"], json!([]), "client={client:?} session={session:?}");

        let list = call_json(&call_as(port, &token, client, session, "tabs", json!({ "action": "list" })).await);
        assert_eq!(list["tabs"], json!([]), "client={client:?} session={session:?}");
        let list_named = call_json(&call_as(port, &token, client, session, "tabs", json!({ "action": "list", "browser": "in-app" })).await);
        assert_eq!(list_named["tabs"], json!([]), "client={client:?} session={session:?}");

        let refused = call_as(port, &token, client, session, "tabs", json!({ "action": "new", "browser": "in-app" })).await;
        assert_eq!(refused["isError"], true, "client={client:?} session={session:?}");
        let msg = call_text(&refused);
        assert!(msg.contains("No connected browser is called \"in-app\""), "{msg}");
        assert!(msg.contains("Check the browser id or open that browser."), "{msg}");
        assert!(msg.contains("No browser is connected."), "{msg}");
        assert!(!msg.contains("OpenCode Desktop"), "{msg}");

        let nav = call_as(port, &token, client, session, "navigate", json!({ "tab": tab, "url": "https://example.com" })).await;
        assert_eq!(nav["isError"], true, "client={client:?} session={session:?}");
        let close_id = call_as(port, &token, client, session, "tabs", json!({ "action": "close", "tab": tab })).await;
        assert_eq!(close_id["isError"], true, "client={client:?} session={session:?}");
        let close_chosen = call_as(port, &token, client, session, "tabs", json!({ "action": "close", "tab": "preview-1" })).await;
        assert_eq!(close_chosen["isError"], true, "client={client:?} session={session:?}");
        let close_group = call_json(&call_as(port, &token, client, session, "tabs", json!({ "action": "close", "group": "shared" })).await);
        assert_eq!(close_group["closed"], json!([]), "client={client:?} session={session:?}");
    }

    // OpenCode with a valid session still sees the tab intact.
    let oc_list = call_json(&call_as(port, &token, Some("opencode"), Some("ses_1"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(oc_list["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(oc_list["tabs"][0]["tab"], tab);

    // Skill documents in-app only for OpenCode clients.
    let oc_skill = crate::surface::skill("opencode", None);
    assert!(oc_skill.contains("browser: \"in-app\""));
    assert!(oc_skill.contains("Omit `browser` for everything else to follow the user's default browser (their real browser unless changed in settings)."));
    assert!(crate::surface::skill("opencode", Some("execute")).contains("browser: \"in-app\""));
    assert!(!crate::surface::skill("claude-code", None).contains("in-app"));
    assert!(!crate::surface::skill("cursor", Some("plain")).contains("in-app"));
}

#[tokio::test]
async fn ranks_in_app_after_extensions_and_external_drivers_for_default() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();

    let default_id = |client: Option<&str>, session: Option<&str>| -> Option<String> {
        crate::serve::CLIENT_NAME.sync_scope(client.map(str::to_string), || {
            crate::serve::SESSION_ID.sync_scope(session.map(str::to_string), || {
                relay.st().default_browser().map(|b| match b {
                    BrowserRef::Extension(l) => l.id.clone(),
                    BrowserRef::Direct(d) => d.id.clone(),
                })
            })
        })
    };

    // Connect in-app FIRST.
    let (_in_app, _) = register_in_app(port, &token, "134.0.0", &["ses_1"]).await;
    assert_eq!(default_id(Some("opencode"), Some("ses_1")).as_deref(), Some(IN_APP_ID));
    assert_eq!(default_id(Some("opencode"), None), None);
    assert_eq!(default_id(Some("claude-code"), Some("ses_1")), None);

    // Register Firefox driver SECOND: it must beat in-app even though in-app connected first.
    let ff = relay
        .register_driver(DummyDriver::new("firefox-webext", "Firefox"), "driver:ffext:order".into(), "Firefox".into(), None, None, true)
        .await
        .unwrap();
    assert_eq!(default_id(Some("opencode"), Some("ses_1")).as_deref(), Some(ff.id.as_str()));
    assert_eq!(default_id(Some("claude-code"), None).as_deref(), Some(ff.id.as_str()));

    // Connect Chrome extension THIRD: it beats both Firefox and in-app.
    let ext_socket = pair_with_token(port, &h.paths, "profile-order").await;
    let (_seen, events) = fake_extension(ext_socket, 300);
    events.send(json!({ "method": "ready" })).unwrap();
    eventually("chrome connected", || relay.st().connected()).await;
    let chrome_id = relay.st().links[0].id.clone();
    assert_eq!(default_id(Some("opencode"), Some("ses_1")).as_deref(), Some(chrome_id.as_str()));

    // Explicit preferredBrowser = "in-app" selects in-app only for OpenCode with a session.
    relay.set_preferred_browser(Some(IN_APP_ID.into())).unwrap();
    assert_eq!(default_id(Some("opencode"), Some("ses_1")).as_deref(), Some(IN_APP_ID));
    assert_eq!(default_id(Some("opencode"), None).as_deref(), Some(chrome_id.as_str()));
    assert_eq!(default_id(Some("claude-code"), None).as_deref(), Some(chrome_id.as_str()));
}

#[tokio::test]
async fn forwards_caller_session_id_and_allows_relay_internal_close() {
    let h = harness().await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    relay.tools.write().unwrap().extend(browse_page::tools());

    let (socket, _) = isolation::register_with_roots(port, &token, &["ses_owner", "ses_subagent"], json!({ "ses_subagent": "ses_owner" })).await;
    let (desktop, _events) = spawn_fake_desktop(socket);

    let tab1 = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_owner"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();
    let tab2 = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_owner"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();
    let tab3 = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_owner"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    )["tab"]
        .as_i64()
        .unwrap();

    // Tool call on an existing tab forwards callerSessionId on cdp.send without setting CDP sessionId.
    let nav = call_as(
        port,
        &token,
        Some("opencode"),
        Some("ses_subagent"),
        "navigate",
        json!({ "tab": tab1, "url": "https://example.com" }),
    )
    .await;
    assert_ne!(nav["isError"], true, "{nav}");
    {
        let cdp = desktop.cdp.lock().unwrap();
        let page_nav = cdp
            .iter()
            .rev()
            .find(|p| p["targetId"] == "cef-target-1" && p["method"] == "Page.navigate")
            .expect("Page.navigate sent");
        assert_eq!(page_nav["callerSessionId"], "ses_subagent");
        assert!(page_nav.get("sessionId").is_none());
    }

    // Flattened CDP child/OOPIF sessionId does not collide with callerSessionId.
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
    crate::serve::CALL
        .scope(
            999,
            crate::serve::CLIENT_NAME.scope(
                Some("opencode".into()),
                crate::serve::SESSION_ID.scope(Some("ses_subagent".into()), async {
                    crate::in_app::send_cdp_for_test(&relay, &entry, "cef-target-1", "Page.enable", json!({}), Some("oopif-42"))
                        .await
                        .unwrap();
                    crate::in_app::focus_tab(&relay, &entry, "cef-target-1").await.unwrap();
                }),
            ),
        )
        .await;
    {
        let cdp = desktop.cdp.lock().unwrap();
        let child = cdp.iter().rev().find(|p| p["sessionId"] == "oopif-42").expect("child cdp.send");
        assert_eq!(child["callerSessionId"], "ses_subagent");
        let focuses = desktop.focuses.lock().unwrap();
        assert_eq!(focuses.len(), 1);
        assert_eq!(focuses[0]["targetId"], "cef-target-1");
        assert_eq!(focuses[0]["callerSessionId"], "ses_subagent");
    }

    // Inside a tool call without a session ID, the wire boundary itself refuses cdp.send.
    let refused = crate::serve::CALL
        .scope(
            1000,
            crate::serve::CLIENT_NAME.scope(
                Some("opencode".into()),
                crate::serve::SESSION_ID.scope(None, async {
                    crate::in_app::send_cdp_for_test(&relay, &entry, "cef-target-1", "Page.enable", json!({}), None).await
                }),
            ),
        )
        .await;
    assert!(refused.is_err());

    // Tool-call tabs.close forwards callerSessionId.
    let closed = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_subagent"), "tabs", json!({ "action": "close", "tab": tab1 })).await,
    );
    assert_eq!(closed["closed"], json!([tab1]));
    {
        let closes = desktop.closes.lock().unwrap();
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0]["targetId"], "cef-target-1");
        assert_eq!(closes[0]["callerSessionId"], "ses_subagent");
    }

    // POST /drivers/disconnect without an OpenCode client header does not disconnect in-app.
    let (disc_status, disc_body) = http(port, "POST", "/drivers/disconnect", Some(&token), Some(json!({ "browser": "in-app" }))).await;
    assert_eq!(disc_status, 200);
    assert_eq!(disc_body["disconnected"], false);
    assert!(entry.connected());

    // Relay-internal close (idle reaper) and shutdown succeed without callerSessionId.
    relay.close_or_release_why(tab2, "idle").await.unwrap();
    relay.shutdown_drivers().await;
    assert!(!relay.st().tabs.contains_key(&tab2));
    assert!(!relay.st().tabs.contains_key(&tab3));
    {
        let closes = desktop.closes.lock().unwrap();
        let c2 = closes.iter().find(|p| p["targetId"] == "cef-target-2").expect("tab2 closed");
        let c3 = closes.iter().find(|p| p["targetId"] == "cef-target-3").expect("tab3 closed");
        assert!(c2.get("callerSessionId").is_none(), "{c2}");
        assert!(c3.get("callerSessionId").is_none(), "{c3}");
    }
}

#[tokio::test]
async fn sessions_sync_fails_closed_isolates_sessions_and_toggles_prefer_in_app() {
    let (h, _seen, _ext_events) = connected("profile-sync", 400).await;
    let port = h.handle.port();
    let token = h.handle.token().to_string();
    let relay = h.handle.relay.clone();
    let chrome_id = relay.st().links[0].id.clone();

    let default_id = |session: &str| -> Option<String> {
        crate::serve::CLIENT_NAME.sync_scope(Some("opencode".into()), || {
            crate::serve::SESSION_ID.sync_scope(Some(session.into()), || {
                relay.st().default_browser().map(|b| match b {
                    BrowserRef::Extension(l) => l.id.clone(),
                    BrowserRef::Direct(d) => d.id.clone(),
                })
            })
        })
    };
    let visible = |session: &str| -> bool {
        crate::serve::CLIENT_NAME.sync_scope(Some("opencode".into()), || {
            crate::serve::SESSION_ID.sync_scope(Some(session.into()), || relay.st().in_app_visible_to_caller())
        })
    };
    let browser_default = |status: &Value, id: &str| -> Option<bool> {
        status["browsers"]
            .as_array()?
            .iter()
            .find(|b| b["id"] == id)
            .and_then(|b| b["default"].as_bool())
    };

    // Connect with no sessions: fails closed for every session.
    let mut raw = connect_in_app(port, Some(&token), None).await.unwrap();
    send(
        &mut raw,
        json!({
            "method": "hello",
            "params": { "protocolVersion": EXTENSION_PROTOCOL_VERSION, "driverVersion": IN_APP_DRIVER_VERSION }
        }),
    )
    .await;
    assert_eq!(next(&mut raw).await["event"], "relay.ready");
    assert!(!visible("ses_a"));
    assert_eq!(default_id("ses_a").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(browser_default(&get_extension_status(port, &token, Some("opencode"), Some("ses_a")).await, IN_APP_ID), None);

    let (_desktop, events) = spawn_fake_desktop(raw);

    // Sync ses_a (plus invalid entries that must be ignored), preferInApp = false.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": false, "sessions": ["ses_a", "bad session!", "", 42] }
        }))
        .unwrap();
    eventually("ses_a sees in-app", || visible("ses_a")).await;
    {
        let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
        let state = entry.in_app_sessions.as_ref().unwrap().read().unwrap();
        assert_eq!(state.sessions.len(), 1);
        assert!(!state.prefer_in_app);
    }

    // Session A opens an in-app tab; Chrome stays default while preferInApp is false.
    let opened = call_json(
        &call_as(port, &token, Some("opencode"), Some("ses_a"), "tabs", json!({ "action": "new", "browser": "in-app" })).await,
    );
    assert_eq!(opened["browser"], IN_APP_ID);
    let st_a = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(browser_default(&st_a["extension"], IN_APP_ID), Some(false));
    assert_eq!(browser_default(&st_a["extension"], &chrome_id), Some(true));
    assert_eq!(st_a["tabs"].as_array().unwrap().len(), 1);

    // Session B (same opencode client, not in sessions) never sees in-app or its tab.
    let st_b = call_json(&call_as(port, &token, Some("opencode"), Some("ses_b"), "status", json!({})).await);
    assert_eq!(browser_default(&st_b["extension"], IN_APP_ID), None);
    assert_eq!(browser_default(&st_b["extension"], &chrome_id), Some(true));
    assert_eq!(st_b["tabs"], json!([]));
    let ext_b = get_extension_status(port, &token, Some("opencode"), Some("ses_b")).await;
    assert_eq!(browser_default(&ext_b, IN_APP_ID), None);
    assert_eq!(ext_b["targets"], json!([]));
    let list_b = call_json(&call_as(port, &token, Some("opencode"), Some("ses_b"), "tabs", json!({ "action": "list" })).await);
    assert_eq!(list_b["tabs"], json!([]));
    let refused_b = call_as(port, &token, Some("opencode"), Some("ses_b"), "tabs", json!({ "action": "new", "browser": "in-app" })).await;
    assert_eq!(refused_b["isError"], true);
    let msg_b = call_text(&refused_b);
    assert!(msg_b.contains("Check the browser id or open that browser."), "{msg_b}");
    assert!(!msg_b.contains("OpenCode Desktop"), "{msg_b}");
    if !std::env::var("OPENCODE_BROWSER_ALLOW_FILE_URLS").is_ok_and(|v| v == "1") {
        let file_b = call_as(
            port,
            &token,
            Some("opencode"),
            Some("ses_b"),
            "tabs",
            json!({ "action": "new", "browser": "in-app", "url": "file:///etc/hosts" }),
        )
        .await;
        assert_eq!(file_b["isError"], true);
        assert!(call_text(&file_b).contains("file:"), "{file_b}");
    }

    // Flip preferInApp = true: Session A defaults to in-app; Session B still defaults to Chrome and doesn't see in-app.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_a"] }
        }))
        .unwrap();
    eventually("ses_a defaults to in-app", || default_id("ses_a").as_deref() == Some(IN_APP_ID)).await;
    let st_a = call_json(&call_as(port, &token, Some("opencode"), Some("ses_a"), "status", json!({})).await);
    assert_eq!(browser_default(&st_a["extension"], IN_APP_ID), Some(true));
    assert_eq!(browser_default(&st_a["extension"], &chrome_id), Some(false));
    assert!(st_a["extension"].get("preferredBrowser").is_none());
    let ext_a = get_extension_status(port, &token, Some("opencode"), Some("ses_a")).await;
    assert_eq!(browser_default(&ext_a, IN_APP_ID), Some(true));
    let st_b = call_json(&call_as(port, &token, Some("opencode"), Some("ses_b"), "status", json!({})).await);
    assert_eq!(browser_default(&st_b["extension"], IN_APP_ID), None);
    assert_eq!(browser_default(&st_b["extension"], &chrome_id), Some(true));
    assert_eq!(default_id("ses_b").as_deref(), Some(chrome_id.as_str()));

    // Never persisted to config.json / preferredBrowser.
    assert_eq!(relay.preferred_browser(), None);
    assert!(!h.paths.relay_config().exists());

    // Dynamically remove ses_a and add ses_b.
    events
        .send(json!({
            "type": "event",
            "event": "sessions.sync",
            "params": { "preferInApp": true, "sessions": ["ses_b"] }
        }))
        .unwrap();
    eventually("ses_b replaces ses_a", || !visible("ses_a") && visible("ses_b")).await;
    assert_eq!(default_id("ses_a").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(default_id("ses_b").as_deref(), Some(IN_APP_ID));

    // Disconnecting /in-app clears sessions and preferInApp without touching config.json / preferredBrowser.
    let entry = relay.st().driver_by_name(IN_APP_ID).unwrap();
    relay.disconnect_driver(&entry, false).await;
    assert!(relay.st().drivers.is_empty());
    assert!(entry.in_app_sessions.as_ref().unwrap().read().unwrap().sessions.is_empty());
    assert!(!entry.prefer_in_app());
    assert_eq!(default_id("ses_b").as_deref(), Some(chrome_id.as_str()));
    assert_eq!(relay.preferred_browser(), None);
    assert!(!h.paths.relay_config().exists());

    // Reconnecting without sessions starts fresh (fail closed, preferInApp = false).
    let (_fresh, _) = register_in_app(port, &token, "134.0.1", &[]).await;
    assert!(!visible("ses_b"));
    assert!(!relay.st().driver_by_name(IN_APP_ID).unwrap().prefer_in_app());
    assert_eq!(default_id("ses_b").as_deref(), Some(chrome_id.as_str()));
}
