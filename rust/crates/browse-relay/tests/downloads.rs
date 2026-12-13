//! End-to-end integration tests for Labs download capture over the real relay WebSocket & HTTP API.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_core::{Browser, DownloadStatus, TabOptions, Tool, ToolContext, ToolOutput, ToolSpec};
use browse_relay::pairing;
use browse_relay::paths::Paths;
use browse_relay::protocol::{CAPABILITY_DOWNLOADS, stable_unpacked_origin};
use browse_relay::{RelayHandle, ServeOptions, start};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct DummyDownloadsTool;

#[async_trait]
impl Tool for DummyDownloadsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "downloads".into(),
            description: "dummy downloads tool for relay Labs visibility tests".into(),
            input_schema: json!({ "type": "object" }),
            output_schema: None,
        }
    }

    async fn call(&self, _ctx: ToolContext, _args: Value) -> anyhow::Result<ToolOutput> {
        Ok(ToolOutput::text("{}"))
    }
}

struct Harness {
    handle: RelayHandle,
    paths: Paths,
    personal_dir: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.handle.stop();
        let _ = std::fs::remove_dir_all(&self.paths.data);
        let _ = std::fs::remove_dir_all(&self.personal_dir);
    }
}

async fn start_harness() -> Harness {
    let suffix = browse_core::rand::random_hex(6);
    let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-dl-int-{suffix}")));
    let personal_dir = std::env::temp_dir().join(format!("personal-downloads-secret-{suffix}"));
    std::fs::create_dir_all(&personal_dir).unwrap();
    let mut tool_list = browse_relay::tools();
    tool_list.push(Arc::new(DummyDownloadsTool));
    let options = ServeOptions {
        port: Some(0),
        paths: paths.clone(),
        version: "0.0.0-test".into(),
        ..ServeOptions::default()
    };
    let handle = start(options, tool_list).await.unwrap();
    Harness { handle, paths, personal_dir }
}

async fn pair_extension(port: u16, paths: &Paths, profile: &str) -> Socket {
    pair_extension_with_caps(port, paths, profile, &["tab-release", "tab-windows", "keep-open", CAPABILITY_DOWNLOADS]).await
}

async fn pair_extension_with_caps(port: u16, paths: &Paths, profile: &str, caps: &[&str]) -> Socket {
    let token = pairing::issue_browser_token(paths, profile, None, None).unwrap();
    let mut req = format!("ws://127.0.0.1:{port}/extension").into_client_request().unwrap();
    req.headers_mut().insert("Origin", stable_unpacked_origin().parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    socket
        .send(Message::Text(json!({ "method": "protocol", "params": { "protocolVersion": 3 } }).to_string().into()))
        .await
        .unwrap();
    let nonce = browse_core::rand::b64url(&browse_core::rand::random_bytes::<32>());
    socket
        .send(Message::Text(
            json!({
                "method": "hello",
                "params": {
                    "version": "9.9.9",
                    "build": "test",
                    "protocolVersion": 3,
                    "capabilities": caps,
                    "profileId": profile,
                    "profileName": "browse",
                    "browser": "Chrome",
                    "name": "Test Chrome",
                    "pairing": { "nonce": nonce, "mode": "token" }
                }
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let challenge: Value = loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Text(t) => break serde_json::from_str(&t).unwrap(),
            _ => continue,
        }
    };
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap().to_string();
    let proof = pairing::pairing_proof(&token, "extension", port, &nonce, &relay_nonce);
    socket
        .send(Message::Text(json!({ "method": "auth.response", "params": { "proof": proof } }).to_string().into()))
        .await
        .unwrap();
    socket
}

fn spawn_fake_extension(socket: Socket, first_tab: i64) -> mpsc::UnboundedSender<Value> {
    let (events, mut outgoing) = mpsc::unbounded_channel::<Value>();
    let (mut sink, mut stream) = socket.split();
    let (replies, mut replies_rx) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                Some(m) = outgoing.recv() => m,
                Some(m) = replies_rx.recv() => m,
                else => break,
            };
            if sink.send(Message::Text(msg.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut next_tab = first_tab;
        while let Some(Ok(frame)) = stream.next().await {
            let Message::Text(text) = frame else { continue };
            let Ok(msg) = serde_json::from_str::<Value>(&text) else { continue };
            let Some(id) = msg.get("id").and_then(Value::as_i64) else { continue };
            let method = msg["method"].as_str().unwrap_or("");
            let result = match method {
                "tabs.create" => {
                    let tab_id = next_tab;
                    next_tab += 1;
                    json!({ "tabId": tab_id, "windowId": 500 + tab_id, "rule": "last-focused" })
                }
                "debugger.attach" | "tabs.group" | "tabs.ungroup" | "pageStatus.set" | "pageStatus.clear"
                | "action.setAttached" | "action.setBadge" => json!({}),
                "debugger.sendCommand" => {
                    let cdp_method = msg["params"]["method"].as_str().unwrap_or("");
                    if cdp_method == "Target.getTargetInfo" {
                        let tab_id = msg["params"]["tabId"].as_i64().unwrap_or(0);
                        json!({ "targetInfo": { "targetId": format!("T{tab_id}"), "type": "page", "url": "about:blank", "title": "", "attached": true } })
                    } else {
                        json!({})
                    }
                }
                _ => json!({}),
            };
            let _ = replies.send(json!({ "id": id, "result": result }));
        }
    });
    events
}

async fn get_tool_names(port: u16, token: &str) -> Vec<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!(
        "GET /tools HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOpenCode-Browser-Client: opencode\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let body = text.split("\r\n\r\n").nth(1).unwrap();
    let parsed: Value = serde_json::from_str(body).unwrap();
    parsed
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lab_off_hides_tool_and_drops_events_while_lab_on_copies_concurrent_identical_filenames() {
    let harness = start_harness().await;
    let socket = pair_extension(harness.handle.port(), &harness.paths, "dl-profile").await;
    let events = spawn_fake_extension(socket, 400);
    events.send(json!({ "method": "ready" })).unwrap();

    // Wait for relay to recognize the browser connection.
    let browser = harness.handle.browser();
    let mut last_err = String::new();
    let mut tab_a = None;
    for _ in 0..50 {
        match browser.open_tab(None, &TabOptions::default()).await {
            Ok(info) => {
                tab_a = Some(info.tab);
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    let tab_a = tab_a.unwrap_or_else(|| panic!("opened tab A: {last_err}"));
    let tab_b = browser.open_tab(None, &TabOptions::default()).await.unwrap().tab;
    assert_ne!(tab_a, tab_b);

    // 1. Lab OFF by default: `downloads` is hidden from GET /tools, and download events are dropped.
    let tools_off = get_tool_names(harness.handle.port(), &harness.handle.relay.token).await;
    assert!(!tools_off.contains(&"downloads".to_string()), "downloads must be hidden when Lab is off: {tools_off:?}");
    assert!(!browser.lab_enabled(tab_a, "downloads").await);

    let src_ignored = harness.personal_dir.join("ignored.csv");
    std::fs::write(&src_ignored, b"should-be-dropped").unwrap();
    events
        .send(json!({
            "method": "downloads.completed",
            "params": {
                "tabId": tab_a,
                "id": "drop-me",
                "status": "completed",
                "suggestedFilename": "ignored.csv",
                "sourcePath": src_ignored.to_string_lossy(),
                "bytes": 17,
                "fileSize": 17
            }
        }))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (seq, finished, _) = browser.downloads_since(tab_a, 0).await;
    assert_eq!(seq, 0);
    assert!(finished.is_empty());

    // 2. Enable Labs downloads via extension `settings` event.
    events
        .send(json!({
            "method": "settings",
            "params": {
                "humanInput": "on",
                "labs": { "pdf": "off", "downloads": "on" },
                "idleMinutes": 10
            }
        }))
        .unwrap();
    for _ in 0..50 {
        if browser.lab_enabled(tab_a, "downloads").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(browser.lab_enabled(tab_a, "downloads").await);
    let tools_on = get_tool_names(harness.handle.port(), &harness.handle.relay.token).await;
    assert!(tools_on.contains(&"downloads".to_string()), "downloads must appear when Lab is on: {tools_on:?}");

    // 3. Acceptance test (#506): concurrent downloads with IDENTICAL suggested filenames ("report.csv")
    // from Tab A and Tab B produce distinct verified copies inside browse's agent-files directory matching exact bytes!
    let payload_a = b"tab,value\nA,100\nA,200\n";
    let payload_b = b"tab,value\nB,999999999\nB,888888888\nB,777\n";
    let src_a = harness.personal_dir.join("report.csv");
    let src_b = harness.personal_dir.join("report (1).csv");
    std::fs::write(&src_a, payload_a).unwrap();
    std::fs::write(&src_b, payload_b).unwrap();

    events
        .send(json!({
            "method": "downloads.started",
            "params": { "tabId": tab_a, "id": "guid-a", "suggestedFilename": "report.csv", "url": "https://example.com/a" }
        }))
        .unwrap();
    events
        .send(json!({
            "method": "downloads.started",
            "params": { "tabId": tab_b, "id": "guid-b", "suggestedFilename": "report.csv", "url": "https://example.com/b" }
        }))
        .unwrap();
    events
        .send(json!({
            "method": "downloads.completed",
            "params": {
                "tabId": tab_a,
                "id": "guid-a",
                "status": "completed",
                "suggestedFilename": "report.csv",
                "sourcePath": src_a.to_string_lossy(),
                "bytes": payload_a.len(),
                "fileSize": payload_a.len(),
                "mime": "text/csv",
                "url": "https://example.com/a"
            }
        }))
        .unwrap();
    events
        .send(json!({
            "method": "downloads.completed",
            "params": {
                "tabId": tab_b,
                "id": "guid-b",
                "status": "completed",
                "suggestedFilename": "report.csv",
                "sourcePath": src_b.to_string_lossy(),
                "bytes": payload_b.len(),
                "fileSize": payload_b.len(),
                "mime": "text/csv",
                "url": "https://example.com/b"
            }
        }))
        .unwrap();

    let (res_a, res_b) = tokio::join!(
        browser.wait_for_download(tab_a, 0, Duration::from_secs(3)),
        browser.wait_for_download(tab_b, 0, Duration::from_secs(3)),
    );
    let res_a = res_a.unwrap().expect("tab A download result");
    let res_b = res_b.unwrap().expect("tab B download result");

    assert_eq!(res_a.status, DownloadStatus::Completed);
    assert_eq!(res_b.status, DownloadStatus::Completed);
    assert_eq!(res_a.suggested_filename, "report.csv");
    assert_eq!(res_b.suggested_filename, "report.csv");
    assert_eq!(res_a.bytes, payload_a.len() as u64);
    assert_eq!(res_b.bytes, payload_b.len() as u64);

    let path_a = PathBuf::from(res_a.path.as_ref().unwrap());
    let path_b = PathBuf::from(res_b.path.as_ref().unwrap());
    assert_ne!(path_a, path_b, "identical suggested filenames must get distinct agent-files paths");
    assert!(!path_a.to_string_lossy().contains("personal-downloads-secret"), "leaked personal path: {}", path_a.display());
    assert!(!path_b.to_string_lossy().contains("personal-downloads-secret"), "leaked personal path: {}", path_b.display());
    assert_eq!(std::fs::read(&path_a).unwrap(), payload_a);
    assert_eq!(std::fs::read(&path_b).unwrap(), payload_b);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&path_a).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&path_b).unwrap().mode() & 0o777, 0o600);
    }

    // 4. Cancelled and failed statuses preserve error & omit path; symlink source fails safely without leaking path.
    events
        .send(json!({
            "method": "downloads.completed",
            "params": {
                "tabId": tab_a,
                "id": "guid-cancel",
                "status": "cancelled",
                "suggestedFilename": "big.iso",
                "bytes": 500,
                "error": "USER_CANCELED"
            }
        }))
        .unwrap();
    let cancelled = browser.wait_for_download(tab_a, res_a.seq, Duration::from_secs(2)).await.unwrap().unwrap();
    assert_eq!(cancelled.status, DownloadStatus::Cancelled);
    assert!(cancelled.path.is_none());
    assert_eq!(cancelled.error.as_deref(), Some("USER_CANCELED"));

    #[cfg(unix)]
    {
        let link = harness.personal_dir.join("evil-link.csv");
        std::os::unix::fs::symlink(&src_a, &link).unwrap();
        events
            .send(json!({
                "method": "downloads.completed",
                "params": {
                    "tabId": tab_a,
                    "id": "guid-symlink",
                    "status": "completed",
                    "suggestedFilename": "evil-link.csv",
                    "sourcePath": link.to_string_lossy(),
                    "bytes": payload_a.len(),
                    "fileSize": payload_a.len()
                }
            }))
            .unwrap();
        let failed = browser.wait_for_download(tab_a, cancelled.seq, Duration::from_secs(2)).await.unwrap().unwrap();
        assert_eq!(failed.status, DownloadStatus::Failed);
        assert!(failed.path.is_none());
        let err = failed.error.as_deref().unwrap();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(!err.contains("personal-downloads-secret"), "leaked personal path: {err}");
    }

    // 5. Revoking/disabling Labs downloads mid-flight clears outstanding inflight state and unblocks waiters cleanly.
    events
        .send(json!({
            "method": "downloads.started",
            "params": { "tabId": tab_a, "id": "guid-revoked-mid", "suggestedFilename": "slow.bin", "url": "https://example.com/slow.bin" }
        }))
        .unwrap();
    for _ in 0..50 {
        if !browser.downloads_since(tab_a, u64::MAX).await.2.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!browser.downloads_since(tab_a, u64::MAX).await.2.is_empty());

    let wait_handle = {
        let b = browser.clone();
        let after = browser.downloads_since(tab_a, u64::MAX).await.0;
        tokio::spawn(async move { b.wait_for_download(tab_a, after, Duration::from_secs(5)).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;

    events
        .send(json!({
            "method": "settings",
            "params": { "humanInput": "on", "labs": { "pdf": "off", "downloads": "off" }, "idleMinutes": 10 }
        }))
        .unwrap();
    for _ in 0..50 {
        if !browser.lab_enabled(tab_a, "downloads").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!browser.lab_enabled(tab_a, "downloads").await);
    assert!(browser.downloads_since(tab_a, u64::MAX).await.2.is_empty(), "inflight downloads must clear on disable");
    let waited = tokio::time::timeout(Duration::from_millis(500), wait_handle).await.unwrap().unwrap().unwrap();
    assert!(waited.is_none(), "waiter must unblock cleanly when downloads lab is disabled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_v3_extension_without_downloads_capability_cannot_enable_lab_or_send_events() {
    let harness = start_harness().await;
    let socket = pair_extension_with_caps(
        harness.handle.port(),
        &harness.paths,
        "dl-no-cap-profile",
        &["tab-release", "tab-windows", "keep-open"],
    )
    .await;
    let events = spawn_fake_extension(socket, 600);
    events.send(json!({ "method": "ready" })).unwrap();

    let browser = harness.handle.browser();
    let mut tab = None;
    for _ in 0..50 {
        if let Ok(info) = browser.open_tab(None, &TabOptions::default()).await {
            tab = Some(info.tab);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let tab = tab.expect("opened tab on extension without downloads capability");

    // Extension tries to advertise labs.downloads = "on" without announcing CAPABILITY_DOWNLOADS.
    events
        .send(json!({
            "method": "settings",
            "params": { "humanInput": "on", "labs": { "pdf": "on", "downloads": "on" }, "idleMinutes": 10 }
        }))
        .unwrap();
    // Wait until the sibling pdf lab setting is applied so we know the settings message was processed.
    for _ in 0..50 {
        if browser.lab_enabled(tab, "pdf").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(browser.lab_enabled(tab, "pdf").await);
    assert!(!browser.lab_enabled(tab, "downloads").await, "downloads lab must require CAPABILITY_DOWNLOADS");

    let tools = get_tool_names(harness.handle.port(), &harness.handle.relay.token).await;
    assert!(!tools.contains(&"downloads".to_string()), "downloads tool must stay hidden without capability: {tools:?}");

    // Download events from this extension must also be ignored.
    let src = harness.personal_dir.join("ignored-no-cap.csv");
    std::fs::write(&src, b"nope").unwrap();
    events
        .send(json!({
            "method": "downloads.started",
            "params": { "tabId": tab, "id": "no-cap-1", "suggestedFilename": "ignored.csv", "url": "https://example.com/x" }
        }))
        .unwrap();
    events
        .send(json!({
            "method": "downloads.completed",
            "params": {
                "tabId": tab,
                "id": "no-cap-1",
                "status": "completed",
                "suggestedFilename": "ignored.csv",
                "sourcePath": src.to_string_lossy(),
                "bytes": 4,
                "fileSize": 4
            }
        }))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let (seq, finished, inflight) = browser.downloads_since(tab, 0).await;
    assert_eq!(seq, 0);
    assert!(finished.is_empty());
    assert!(inflight.is_empty());
}