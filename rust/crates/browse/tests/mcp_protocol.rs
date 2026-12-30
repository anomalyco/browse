//! The real `browse mcp` over stdio against a real relay and a fake extension: an older client that initializes, a
//! 2026-07-28 client that probes with `server/discover` and sends its identity on every request, and two MCP
//! connections that see the same agent and lent tabs.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use browse_core::testing::free_port;
use browse_relay::paths::Paths;
use browse_relay::protocol::stable_unpacked_origin;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const MODERN: &str = "2026-07-28";

fn wait_for(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

/// Kills its child on drop, so a failed assertion doesn't leave a relay behind.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A `browse mcp` client over its stdin and stdout.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(home: &Path, port: u16) -> Self {
        Self::start_with(home, port, None, None, false)
    }

    fn start_with(home: &Path, port: u16, tools: Option<&str>, labs: Option<&str>, autostart: bool) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_browse"));
        cmd.arg("mcp")
            .env("OPENCODE_BROWSER_HOME", home)
            .env("OPENCODE_BROWSER_PORT", port.to_string())
            .envs([("OPENCODE_BROWSER_UPDATE_CHECK", "0"), ("OPENCODE_BROWSER_AUTO_UPDATE", "off")])
            .env_remove("OPENCODE_BROWSER_TOOLS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(surface) = tools { cmd.args(["--tools", surface]); }
        if let Some(value) = labs { cmd.env("OPENCODE_BROWSER_LABS", value); } else { cmd.env_remove("OPENCODE_BROWSER_LABS"); }
        if autostart { cmd.env_remove("OPENCODE_BROWSER_AUTOSTART"); } else { cmd.env("OPENCODE_BROWSER_AUTOSTART", "0"); }
        let mut child = cmd.spawn().expect("browse mcp starts");
        let (stdin, pipe) = (Some(child.stdin.take().unwrap()), child.stdout.take().unwrap());
        let (tx, stdout) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if tx.send(line).is_err() { break; }
            }
        });
        Self { child, stdin, stdout, next_id: 1 }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin_and_wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        self.stdin.take();
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(started.elapsed() < timeout, "browse mcp hung on stdin EOF");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn read_message_timeout(&mut self, timeout: Duration) -> Option<Value> {
        match self.stdout.recv_timeout(timeout) {
            Ok(line) => Some(serde_json::from_str(line.trim()).unwrap_or_else(|_| panic!("not JSON: {line:?}"))),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => panic!("browse mcp closed stdout unexpectedly"),
        }
    }

    fn read_message(&mut self) -> Value {
        self.read_message_timeout(Duration::from_secs(20)).expect("timed out reading browse mcp stdout")
    }

    fn request_with_notifications(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.send_request(method, params);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut notifications = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self.read_message_timeout(remaining).unwrap_or_else(|| panic!("no answer to {method}"));
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                assert!(message.get("error").is_none(), "{method} failed: {message}");
                return (message["result"].clone(), notifications);
            }
            if message.get("id").is_none() { notifications.push(message); }
        }
    }

    fn wait_for_list_changed(&mut self, timeout: Duration) {
        let msg = self.read_message_timeout(timeout).expect("timed out waiting for notifications/tools/list_changed");
        assert!(msg.get("id").is_none() && msg["method"] == "notifications/tools/list_changed", "unexpected message: {msg}");
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn request_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < deadline, "no answer to {method}");
            let message = self.read_message();
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    }

    /// One request; answers for other ids (a notification, an earlier call) are skipped.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let message = self.request_raw(method, params);
        assert!(message.get("error").is_none(), "{method} failed: {message}");
        message["result"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The per-request `_meta` envelope OpenCode's 2026-07-28 client sends.
fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "opencode", "version": "test" },
    })
}

/// Answers the relay's extension commands like the browser extension does, so tabs can be opened and used. `lends`
/// names tabs the user lends with the toolbar button; every command the relay sends is kept in `seen`.
async fn fake_extension(port: u16, paths: Paths, profile: &str, seen: Arc<Mutex<Vec<Value>>>, mut outgoing: mpsc::UnboundedReceiver<Value>) {
    let token = browse_relay::pairing::issue_browser_token(&paths, profile, None, None).unwrap();
    let mut request = format!("ws://127.0.0.1:{port}/extension").into_client_request().unwrap();
    request.headers_mut().insert("Origin", stable_unpacked_origin().parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.expect("the extension connects");
    let nonce = "abcdefghijklmnopqrstuvwxyz012345";
    socket
        .send(Message::Text(json!({ "method": "protocol", "params": { "protocolVersion": 3 } }).to_string().into()))
        .await
        .unwrap();
    socket
        .send(Message::Text(
            json!({ "method": "hello", "params": {
                "version": "9.9.9", "build": "test", "protocolVersion": 3, "capabilities": ["tab-release"],
                "profileId": profile, "profileName": "browse", "browser": "Chrome", "name": "Test Chrome",
                "pairing": { "nonce": nonce, "mode": "token" },
            } })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let mut created = 500;
    loop {
        tokio::select! {
            incoming = socket.next() => {
                let Some(Ok(message)) = incoming else { break };
                let Message::Text(text) = message else { continue };
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap_or_default();
                if method == "auth.challenge" {
                    let relay_nonce = command["params"]["nonce"].as_str().unwrap();
                    let proof = browse_relay::pairing::pairing_proof(&token, "extension", port, nonce, relay_nonce);
                    let response = json!({ "method": "auth.response", "params": { "proof": proof } });
                    socket.send(Message::Text(response.to_string().into())).await.unwrap();
                    socket
                        .send(Message::Text(json!({ "method": "ready" }).to_string().into()))
                        .await
                        .unwrap();
                    continue;
                }
                let Some(id) = command["id"].as_u64() else { continue };
                let params = &command["params"];
                seen.lock().unwrap().push(json!({ "method": method, "params": params }));
                let result = match method {
                    "tabs.create" => {
                        created += 1;
                        json!({ "tabId": created })
                    }
                    "debugger.sendCommand" if params["method"] == "Target.getTargetInfo" => {
                        let tab = params["tabId"].as_i64().unwrap();
                        json!({ "targetInfo": { "targetId": format!("T{tab}"), "type": "page", "url": "about:blank", "title": "", "attached": true } })
                    }
                    _ => json!({}),
                };
                let response = json!({ "id": id, "result": result });
                socket.send(Message::Text(response.to_string().into())).await.unwrap();
            }
            event = outgoing.recv() => {
                let Some(event) = event else { break };
                socket
                    .send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
        }
    }
}

#[test]
fn cancelling_a_tool_call_stops_the_handoff_without_a_stdio_reply() {
    let home = std::env::temp_dir().join(format!("browse-mcp-cancel-{}", browse_core::rand::random_hex(6)));
    let paths = Paths::rooted(home.clone());
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let options = browse_relay::ServeOptions { paths: paths.clone(), port: Some(0), firefox: None, ..Default::default() };
    let handle = runtime.block_on(browse_relay::start(options, browse_relay::tools())).unwrap();
    let (_tx, rx) = mpsc::unbounded_channel();
    runtime.spawn(fake_extension(handle.port(), paths, "cancel-test", Arc::default(), rx));
    wait_for("the extension", Duration::from_secs(15), || handle.relay.st().connected());

    let mut mcp = Mcp::start(&home, handle.port());
    let opened = text(&mcp.request("tools/call", json!({ "name": "tabs", "arguments": { "action": "new" }, "_meta": modern_meta() })));
    let tab = opened["tab"].as_i64().unwrap();
    let id = mcp.send_request(
        "tools/call",
        json!({ "name": "handoff", "arguments": { "tab": tab, "message": "Sign in", "timeoutSeconds": 30 }, "_meta": modern_meta() }),
    );
    wait_for("the blocking handoff", Duration::from_secs(10), || handle.relay.st().tabs.has_handoff(tab));
    mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } }));
    wait_for("the relay to stop the call", Duration::from_secs(10), || handle.idle(Duration::ZERO));

    // Read every remaining byte through EOF: request() would silently skip a late reply for the cancelled id.
    let ping = mcp.send_request("ping", json!({ "_meta": modern_meta() }));
    assert!(mcp.close_stdin_and_wait(Duration::from_secs(5)).success());
    assert_eq!(mcp.read_message()["id"], ping);
    assert_eq!(mcp.stdout.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected));
    handle.stop();
    runtime.block_on(handle.wait());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn mcp_speaks_both_eras_and_shares_tabs_across_connections() {
    let home: PathBuf = std::env::temp_dir().join(format!("browse-mcp-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let paths = Paths::rooted(home.clone());
    let port = free_port();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    let relay = Guard(
        Command::new(env!("CARGO_BIN_EXE_browse"))
            .arg("serve")
            .env("OPENCODE_BROWSER_HOME", &home)
            .env("OPENCODE_BROWSER_PORT", port.to_string())
            .env("OPENCODE_BROWSER_UPDATE_CHECK", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("browse serve starts"),
    );
    let running = || runtime.block_on(async { browse_relay::client::request(port, "GET", "/version", &[], None, Duration::from_secs(1)).await.is_ok() });
    wait_for("the relay", Duration::from_secs(15), running);
    let relay_token = format!("Bearer {}", std::fs::read_to_string(paths.relay_token()).unwrap().trim());
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (lend, lends) = mpsc::unbounded_channel();
    runtime.spawn(fake_extension(port, paths, "pool-test", seen.clone(), lends));
    let connected = || {
        let body = serde_json::to_vec(&json!({ "name": "status", "arguments": {} })).unwrap();
        runtime.block_on(async {
            let output = browse_relay::client::request(
                port,
                "POST",
                "/tools/call",
                &[("Authorization", relay_token.as_str())],
                Some(&body),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            output.json().is_some_and(|v| v["content"][0]["text"].as_str().is_some_and(|t| t.contains("\"connected\":true")))
        })
    };
    wait_for("the extension to connect", Duration::from_secs(15), connected);

    // (a) A 2025-11-25 client's initialize handshake still works, with the initialize-era result.
    let mut legacy = Mcp::start(&home, port);
    let init = legacy.request(
        "initialize",
        json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "opencode", "version": "test" } }),
    );
    assert_eq!(init["protocolVersion"], "2025-11-25");
    let instructions = init["instructions"].as_str().unwrap_or_default();
    assert!(instructions.contains("skill://browse/SKILL.md") && instructions.contains("navigate"), "{init}");
    legacy.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    let listed = legacy.request("tools/list", json!({}));
    assert!(listed["tools"].as_array().is_some_and(|tools| !tools.is_empty()), "{listed}");
    assert!(listed.get("resultType").is_none(), "an initialize connection keeps the older result shape: {listed}");
    let status = legacy.request("tools/call", json!({ "name": "status", "arguments": {} }));
    assert_ne!(status["isError"], true, "{status}");

    // (b) A 2026-07-28 client probes with server/discover and never initializes.
    let mut modern = Mcp::start(&home, port);
    let discover = modern.request("server/discover", json!({ "_meta": modern_meta() }));
    assert_eq!(discover["resultType"], "complete", "{discover}");
    assert!(
        discover["supportedVersions"].as_array().is_some_and(|versions| versions.iter().any(|v| v == MODERN)),
        "{discover}"
    );
    let listed = modern.request("tools/list", json!({ "_meta": modern_meta() }));
    assert_eq!(listed["resultType"], "complete", "{listed}");
    assert_eq!(listed["ttlMs"], 0);
    assert!(listed["tools"].as_array().is_some_and(|tools| !tools.is_empty()), "{listed}");
    let status = modern.request("tools/call", json!({ "name": "status", "arguments": {}, "_meta": modern_meta() }));
    assert_eq!(status["resultType"], "complete", "{status}");
    assert_ne!(status["isError"], true, "{status}");

    // (c) Two MCP connections see the same tabs: one opens a tab, the other lists and closes it by id.
    let mut alpha = modern;
    let mut beta = Mcp::start(&home, port);
    let opened = text(&alpha.request(
        "tools/call",
        json!({ "name": "tabs", "arguments": { "action": "new", "group": "alpha" }, "_meta": modern_meta() }),
    ));
    let tab = opened["tab"].as_i64().unwrap_or_else(|| panic!("no tab id in {opened}"));
    for (who, mcp) in [("alpha", &mut alpha), ("beta", &mut beta)] {
        let listed = list_tabs(mcp);
        let found = listed["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["tab"] == tab)
            .unwrap_or_else(|| panic!("{who} must see the agent tab: {listed}"));
        assert_eq!(found["group"], "alpha", "{who}: {listed}");
        assert_ne!(found["lent"], json!(true), "{who}: an agent tab isn't lent: {listed}");
    }
    let closed = text(&beta.request(
        "tools/call",
        json!({ "name": "tabs", "arguments": { "action": "close", "tab": tab }, "_meta": modern_meta() }),
    ));
    assert_eq!(closed["closed"], json!([tab]), "either connection closes an agent tab by its id: {closed}");

    // A lent tab is listed for both connections, and closing it gives it back instead of closing the user's tab.
    let lent_tab = 700;
    lend.send(json!({ "method": "toolbar.clicked", "params": { "tabId": lent_tab } })).unwrap();
    wait_for("the lent tab", Duration::from_secs(15), || {
        list_tabs(&mut beta)["tabs"].as_array().unwrap().iter().any(|t| t["tab"] == lent_tab && t["lent"] == true)
    });
    let alpha_tabs = list_tabs(&mut alpha);
    let lent = alpha_tabs["tabs"].as_array().unwrap().iter().find(|t| t["tab"] == lent_tab).unwrap_or_else(|| panic!("{alpha_tabs}"));
    assert_eq!(lent["lent"], true, "{alpha_tabs}");
    let released = text(&alpha.request(
        "tools/call",
        json!({ "name": "tabs", "arguments": { "action": "close", "tab": lent_tab }, "_meta": modern_meta() }),
    ));
    assert_eq!(released["released"], json!([lent_tab]), "{released}");
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().any(|c| c["method"] == "debugger.detach" && c["params"]["tabId"] == lent_tab),
        "a lent tab is detached: {seen:?}"
    );
    assert!(
        seen.iter().all(|c| !(c["method"] == "tabs.remove" && c["params"]["tabId"] == lent_tab)),
        "a lent tab is never closed: {seen:?}"
    );

    drop(beta);
    drop(alpha);
    drop(legacy);
    drop(relay);
    let _ = std::fs::remove_dir_all(&home);
}

fn text(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().expect("a text tool result")).unwrap()
}

fn list_tabs(mcp: &mut Mcp) -> Value {
    text(&mcp.request("tools/call", json!({ "name": "tabs", "arguments": {}, "_meta": modern_meta() })))
}

/// The Skills extension: a client that declares it gets `skill://browse/SKILL.md` via skills methods and no
/// `instructions`. Any other client gets short pointer `instructions` and can still read `skill://browse/SKILL.md`
/// as a standard MCP resource, without the skills extension methods.
#[test]
fn mcp_serves_its_instructions_as_a_skill_or_as_instructions() {
    let home: PathBuf = std::env::temp_dir().join(format!("browse-mcp-skills-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let skills = json!({ "extensions": { "io.modelcontextprotocol/skills": {} } });

    // Without the extension: short pointer instructions, standard resource access, and no skills methods.
    let mut plain = Mcp::start(&home, port);
    let init = plain.request("initialize", json!({ "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "opencode", "version": "test" } }));
    let stub = init["instructions"].as_str().unwrap_or_default().to_string();
    assert!(stub.contains("skill://browse/SKILL.md") && stub.contains("navigate"), "{init}");
    assert!(stub.len() < 400, "pointer instructions stay short: {}", stub.len());
    assert_eq!(init["capabilities"], json!({ "tools": { "listChanged": true }, "resources": {} }), "{init}");
    let plain_resources = plain.request("resources/list", json!({}))["resources"].clone();
    assert_eq!(plain_resources[0]["uri"], "skill://browse/SKILL.md", "{plain_resources}");
    let plain_read = plain.request("resources/read", json!({ "uri": "skill://browse/SKILL.md" }));
    let plain_text = plain_read["contents"][0]["text"].as_str().unwrap_or_default().to_string();
    assert!(plain_text.contains("## Page verification screens"), "{plain_read}");
    assert_eq!(plain.request_raw("skills/list", json!({}))["error"]["code"], -32601);

    // A 2026-07-28 client that declares it: the skill, and no instructions.
    let mut modern = Mcp::start(&home, port);
    let mut meta = modern_meta();
    meta["io.modelcontextprotocol/clientCapabilities"] = skills.clone();
    let discover = modern.request("server/discover", json!({ "_meta": meta }));
    assert!(discover.get("instructions").is_none(), "{discover}");
    assert!(discover["capabilities"]["extensions"].get("io.modelcontextprotocol/skills").is_some(), "{discover}");
    assert!(discover["capabilities"].get("resources").is_some(), "{discover}");
    let listed = modern.request("skills/list", json!({ "_meta": meta }));
    assert_eq!(listed["resultType"], "complete", "{listed}");
    let entry = &listed["skills"][0];
    assert_eq!(entry["uri"], "skill://browse/SKILL.md", "{listed}");
    assert_eq!(entry["frontmatter"]["name"], "browse", "{listed}");
    let got = modern.request("skills/get", json!({ "_meta": meta, "uri": "skill://browse/SKILL.md" }));
    assert_eq!(&got["skill"], entry, "{got}");
    let content = modern.request("resources/read", json!({ "_meta": meta, "uri": "skill://browse/SKILL.md" }));
    let text = content["contents"][0]["text"].as_str().unwrap_or_default();
    let yaml = text.strip_prefix("---\n").and_then(|text| text.split("\n---\n").next()).unwrap();
    let frontmatter: serde_yaml::Value = serde_yaml::from_str(yaml).expect("valid skill frontmatter");
    assert_eq!(frontmatter["name"].as_str(), Some("browse"));
    assert!(frontmatter["description"].as_str().is_some_and(|description| description.contains("browse's tools")));
    assert_eq!(text, plain_text, "skills and non-skills clients read the exact same SKILL.md");
    assert!(text.contains("## Page verification screens"), "the skill carries the skill body: {text}");
    assert!(text.contains("Use real input"), "the skill carries real-input guidance: {text}");
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(entry["resources"][0]["digest"], format!("sha256:{digest}"), "the digest covers the served bytes");
    assert_eq!(entry["resources"][0]["size"], text.len(), "{entry}");

    // An older client that declares it in initialize gets the skill, not instructions.
    let mut legacy = Mcp::start(&home, port);
    let init = legacy.request("initialize", json!({ "protocolVersion": "2025-11-25", "capabilities": skills, "clientInfo": { "name": "opencode", "version": "test" } }));
    assert!(init.get("instructions").is_none(), "{init}");
    assert_eq!(legacy.request("skills/list", json!({}))["skills"][0]["uri"], "skill://browse/SKILL.md");
    let _ = std::fs::remove_dir_all(&home);
}

/// End-to-end SEP-3415 MCP Events (`2026-07-28`): capability negotiation, `events/list`, `events/stream`,
/// non-blocking `handoff(wait: false)`, live push + completion, post-finish replay, cancellation, error codes,
/// and prompt exit when stdin closes.
#[test]
fn mcp_events_streams_non_blocking_handoff_end_to_end() {
    let home: PathBuf = std::env::temp_dir().join(format!("browse-mcp-events-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let paths = Paths::rooted(home.clone());
    let port = free_port();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    let relay = Guard(
        Command::new(env!("CARGO_BIN_EXE_browse"))
            .arg("serve")
            .env("OPENCODE_BROWSER_HOME", &home)
            .env("OPENCODE_BROWSER_PORT", port.to_string())
            .env("OPENCODE_BROWSER_UPDATE_CHECK", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("browse serve starts"),
    );
    wait_for("the relay", Duration::from_secs(15), || {
        runtime.block_on(async { browse_relay::client::request(port, "GET", "/version", &[], None, Duration::from_secs(1)).await.is_ok() })
    });
    let relay_token = format!("Bearer {}", std::fs::read_to_string(paths.relay_token()).unwrap().trim());
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (ext_tx, ext_rx) = mpsc::unbounded_channel();
    runtime.spawn(fake_extension(port, paths, "events-test", seen, ext_rx));
    wait_for("the extension to connect", Duration::from_secs(15), || {
        let body = serde_json::to_vec(&json!({ "name": "status", "arguments": {} })).unwrap();
        runtime.block_on(async {
            let output = browse_relay::client::request(
                port,
                "POST",
                "/tools/call",
                &[("Authorization", relay_token.as_str())],
                Some(&body),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            output.json().is_some_and(|v| v["content"][0]["text"].as_str().is_some_and(|t| t.contains("\"connected\":true")))
        })
    });

    // Legacy initialize connections never advertise or expose MCP Events or handoff's wait option.
    let mut legacy = Mcp::start(&home, port);
    let init = legacy.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "extensions": { "io.modelcontextprotocol/events": {} } },
            "clientInfo": { "name": "opencode", "version": "test" },
        }),
    );
    assert!(init["capabilities"].get("extensions").is_none(), "{init}");
    let legacy_tools = legacy.request("tools/list", json!({}));
    let legacy_handoff = legacy_tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "handoff")
        .expect("handoff tool listed for legacy client");
    assert!(legacy_handoff["inputSchema"]["properties"].get("wait").is_none(), "{legacy_handoff}");
    assert!(legacy_handoff["outputSchema"]["properties"].get("tab").is_some(), "{legacy_handoff}");
    assert!(legacy_handoff["inputSchema"]["properties"].get("action").is_some(), "{legacy_handoff}");
    assert!(legacy_handoff["outputSchema"]["properties"].get("handoffId").is_some(), "{legacy_handoff}");
    assert!(legacy_handoff["outputSchema"]["properties"].get("cursor").is_none(), "{legacy_handoff}");
    assert_eq!(
        legacy_handoff["outputSchema"]["properties"]["outcome"]["description"],
        "continued, timeout, closed, cancelled, or none (when cancel finds nothing waiting)",
        "{legacy_handoff}"
    );
    let legacy_wait_false = legacy.request(
        "tools/call",
        json!({ "name": "handoff", "arguments": { "tab": 1, "message": "Sign in", "wait": false } }),
    );
    assert_eq!(legacy_wait_false["isError"], true, "{legacy_wait_false}");
    let legacy_list = legacy.request_raw("events/list", json!({}));
    assert_eq!(legacy_list["error"]["code"], -32601, "{legacy_list}");
    drop(legacy);

    // Modern client WITHOUT io.modelcontextprotocol/events also keeps handoff without wait and rejects events/list.
    let mut modern_no_events = Mcp::start(&home, port);
    let plain_meta = modern_meta();
    let plain_tools = modern_no_events.request("tools/list", json!({ "_meta": plain_meta }));
    let plain_handoff = plain_tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "handoff")
        .expect("handoff tool listed");
    assert!(plain_handoff["inputSchema"]["properties"].get("wait").is_none(), "{plain_handoff}");
    assert!(plain_handoff["outputSchema"]["properties"].get("tab").is_some(), "{plain_handoff}");
    assert!(plain_handoff["inputSchema"]["properties"].get("action").is_some(), "{plain_handoff}");
    assert!(plain_handoff["outputSchema"]["properties"].get("handoffId").is_some(), "{plain_handoff}");
    assert!(plain_handoff["outputSchema"]["properties"].get("cursor").is_none(), "{plain_handoff}");
    let plain_events = modern_no_events.request_raw("events/list", json!({ "_meta": plain_meta }));
    assert_eq!(plain_events["error"]["code"], -32601, "{plain_events}");
    drop(modern_no_events);

    // Modern 2026-07-28 client declaring io.modelcontextprotocol/events.
    let mut mcp = Mcp::start(&home, port);
    let mut meta = modern_meta();
    meta["io.modelcontextprotocol/clientCapabilities"] = json!({
        "extensions": { "io.modelcontextprotocol/events": {} }
    });
    let discover = mcp.request("server/discover", json!({ "_meta": meta }));
    assert_eq!(
        discover["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
        json!({ "listChanged": false }),
        "{discover}"
    );

    // Modern client WITH io.modelcontextprotocol/events gets handoff's wait option.
    let events_tools = mcp.request("tools/list", json!({ "_meta": meta }));
    let events_handoff = events_tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "handoff")
        .expect("handoff tool listed");
    assert!(events_handoff["inputSchema"]["properties"].get("wait").is_some(), "{events_handoff}");
    assert!(events_handoff["outputSchema"]["properties"].get("tab").is_some(), "{events_handoff}");
    assert!(events_handoff["outputSchema"]["properties"].get("handoffId").is_some(), "{events_handoff}");
    assert!(events_handoff["outputSchema"]["properties"].get("cursor").is_some(), "{events_handoff}");

    // events/list advertises handoff.finished with push delivery and strict schemas.
    let listed = mcp.request("events/list", json!({ "_meta": meta }));
    assert_eq!(listed["resultType"], "complete", "{listed}");
    let events = listed["events"].as_array().expect("events array");
    assert_eq!(events.len(), 1, "{listed}");
    assert_eq!(events[0]["name"], "handoff.finished");
    assert_eq!(events[0]["delivery"], json!(["push"]));
    assert_eq!(events[0]["inputSchema"]["properties"]["handoffId"]["minLength"], 1, "{listed}");
    assert_eq!(events[0]["inputSchema"]["additionalProperties"], false);
    assert_eq!(events[0]["payloadSchema"]["additionalProperties"], false);

    // Unknown event name -> -32023; invalid arguments/cursor -> -32602.
    let unknown = mcp.request_raw("events/stream", json!({ "name": "nope.event", "_meta": meta }));
    assert_eq!(unknown["error"]["code"], -32023, "{unknown}");
    let bad_arg = mcp.request_raw("events/stream", json!({ "name": "handoff.finished", "arguments": { "bogus": 1 }, "_meta": meta }));
    assert_eq!(bad_arg["error"]["code"], -32602, "{bad_arg}");
    let bad_tab = mcp.request_raw("events/stream", json!({ "name": "handoff.finished", "arguments": { "tab": "nope" }, "_meta": meta }));
    assert_eq!(bad_tab["error"]["code"], -32602, "{bad_tab}");
    let bad_cursor = mcp.request_raw("events/stream", json!({ "name": "handoff.finished", "cursor": "not-a-seq", "_meta": meta }));
    assert_eq!(bad_cursor["error"]["code"], -32602, "{bad_cursor}");

    // Open a tab and start a non-blocking handoff (wait: false).
    let opened = text(&mcp.request(
        "tools/call",
        json!({ "name": "tabs", "arguments": { "action": "new" }, "_meta": meta }),
    ));
    let tab = opened["tab"].as_i64().unwrap();
    let started = text(&mcp.request(
        "tools/call",
        json!({
            "name": "handoff",
            "arguments": { "tab": tab, "message": "Sign in", "wait": false, "timeoutSeconds": 30 },
            "_meta": meta,
        }),
    ));
    assert_eq!(started["outcome"], "waiting", "{started}");
    let handoff_id = started["handoffId"].as_str().unwrap().to_string();
    let cursor = started["cursor"].as_str().unwrap().to_string();

    // Subscribe to handoff.finished scoped to this handoffId.
    let stream_id = mcp.send_request(
        "events/stream",
        json!({
            "name": "handoff.finished",
            "arguments": { "handoffId": handoff_id },
            "cursor": cursor,
            "_meta": meta,
        }),
    );
    let active = mcp.read_message();
    assert_eq!(active["method"], "notifications/events/active", "{active}");
    assert_eq!(active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], stream_id, "{active}");
    assert_eq!(active["params"]["truncated"], false, "{active}");
    assert_eq!(active["params"]["heartbeatMs"], 20_000, "{active}");

    // Complete the handoff from the extension -> receives notifications/events/event + complete response.
    ext_tx
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": handoff_id } }))
        .unwrap();
    let event = mcp.read_message();
    assert_eq!(event["method"], "notifications/events/event", "{event}");
    assert_eq!(event["params"]["name"], "handoff.finished", "{event}");
    assert_eq!(event["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], stream_id, "{event}");
    assert_eq!(event["params"]["data"], json!({ "handoffId": handoff_id, "tab": tab, "outcome": "continued" }), "{event}");
    assert!(event["params"]["eventId"].as_str().is_some_and(|s| s.starts_with("handoff-")), "{event}");
    assert!(event["params"]["timestamp"].as_str().is_some_and(|ts| ts.ends_with('Z') && ts.contains('T')), "{event}");
    let done = mcp.read_message();
    assert_eq!(done["id"], stream_id, "{done}");
    assert_eq!(done["result"]["resultType"], "complete", "{done}");

    // Replay: subscribing to the already-completed handoffId without a cursor advertises a pre-event active.cursor
    // so disconnecting after active never skips the event, then delivers and completes.
    let replay_id = mcp.send_request(
        "events/stream",
        json!({
            "name": "handoff.finished",
            "arguments": { "handoffId": handoff_id },
            "_meta": meta,
        }),
    );
    let replay_active = mcp.read_message();
    assert_eq!(replay_active["method"], "notifications/events/active", "{replay_active}");
    assert_eq!(replay_active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], replay_id);
    let replay_event = mcp.read_message();
    assert_eq!(replay_event["method"], "notifications/events/event", "{replay_event}");
    assert_eq!(replay_event["params"]["data"]["handoffId"], handoff_id);
    let replay_active_cursor = replay_active["params"]["cursor"].as_str().unwrap().to_string();
    let replay_event_cursor = replay_event["params"]["cursor"].as_str().unwrap().to_string();
    assert_ne!(replay_active_cursor, replay_event_cursor, "active.cursor must precede first replayed event");
    let replay_done = mcp.read_message();
    assert_eq!(replay_done["id"], replay_id);
    assert_eq!(replay_done["result"]["resultType"], "complete");

    // Reconnecting with the pre-event active.cursor still replays the event (disconnect-after-active safety).
    let resume_id = mcp.send_request(
        "events/stream",
        json!({
            "name": "handoff.finished",
            "arguments": { "handoffId": handoff_id },
            "cursor": replay_active_cursor,
            "_meta": meta,
        }),
    );
    let resume_active = mcp.read_message();
    assert_eq!(resume_active["method"], "notifications/events/active", "{resume_active}");
    let resume_event = mcp.read_message();
    assert_eq!(resume_event["method"], "notifications/events/event", "{resume_event}");
    assert_eq!(resume_event["params"]["cursor"], replay_event_cursor);
    let resume_done = mcp.read_message();
    assert_eq!(resume_done["id"], resume_id);
    assert_eq!(resume_done["result"]["resultType"], "complete");

    // maxAgeMs: 0 suppresses stale replay (no event delivered before ping answers) and marks truncated on cursor resume.
    let aged_id = mcp.send_request(
        "events/stream",
        json!({
            "name": "handoff.finished",
            "arguments": { "handoffId": handoff_id },
            "cursor": replay_active_cursor,
            "maxAgeMs": 0,
            "_meta": meta,
        }),
    );
    let aged_active = mcp.read_message();
    assert_eq!(aged_active["method"], "notifications/events/active", "{aged_active}");
    assert_eq!(aged_active["params"]["truncated"], true, "{aged_active}");
    mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": aged_id } }));

    // notifications/cancelled stops an open stream silently.
    let cancel_stream = mcp.send_request(
        "events/stream",
        json!({ "name": "handoff.finished", "arguments": { "tab": tab }, "_meta": meta }),
    );
    let cancel_active = mcp.read_message();
    assert_eq!(cancel_active["method"], "notifications/events/active", "{cancel_active}");
    assert_eq!(cancel_active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], cancel_stream);
    mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": cancel_stream } }));
    // Trigger another handoff on the same tab; the cancelled stream must emit nothing before ping answers.
    let second = text(&mcp.request(
        "tools/call",
        json!({ "name": "handoff", "arguments": { "tab": tab, "message": "Again", "wait": false }, "_meta": meta }),
    ));
    let second_id = second["handoffId"].as_str().unwrap().to_string();
    ext_tx
        .send(json!({ "method": "handoff.completed", "params": { "tabId": tab, "handoffId": second_id } }))
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let ping_id = mcp.send_request("ping", json!({ "_meta": meta }));
    let ping = mcp.read_message();
    assert_eq!(ping["id"], ping_id, "cancelled stream must stay silent before ping: {ping}");

    // Closing stdin while an event stream is open exits browse mcp promptly (well under 3 s, not 20 s).
    let open_stream = mcp.send_request(
        "events/stream",
        json!({ "name": "handoff.finished", "_meta": meta }),
    );
    let open_active = mcp.read_message();
    assert_eq!(open_active["method"], "notifications/events/active", "{open_active}");
    assert_eq!(open_active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], open_stream);
    let status = mcp.close_stdin_and_wait(Duration::from_secs(3));
    assert!(status.success(), "browse mcp exited cleanly on stdin EOF: {status}");

    // Transient relay loss fails an event stream with JSON-RPC -32603 (recoverable) rather than
    // notifications/events/terminated (permanent), both mid-stream and on initial subscribe.
    let mut err_mcp = Mcp::start(&home, port);
    let mid_stream = err_mcp.send_request(
        "events/stream",
        json!({ "name": "handoff.finished", "_meta": meta }),
    );
    let mid_active = err_mcp.read_message();
    assert_eq!(mid_active["method"], "notifications/events/active", "{mid_active}");
    assert_eq!(mid_active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"], mid_stream);
    drop(relay);
    let mid_err = err_mcp.read_message();
    assert_eq!(mid_err["id"], mid_stream, "mid-stream relay failure must reply to stream id: {mid_err}");
    assert_eq!(mid_err["error"]["code"], -32603, "mid-stream relay failure must use -32603: {mid_err}");
    assert!(mid_err.get("method").is_none(), "must not emit notifications/events/terminated: {mid_err}");

    let init_err = err_mcp.request_raw("events/stream", json!({ "name": "handoff.finished", "_meta": meta }));
    assert_eq!(init_err["error"]["code"], -32603, "initial relay failure must use -32603: {init_err}");
    assert!(init_err.get("method").is_none(), "must not emit notifications/events/terminated: {init_err}");

    drop(err_mcp);
    let _ = std::fs::remove_dir_all(&home);
}

/// Stops an autostarted relay on drop and removes its temp home so a failed assertion never leaks `browse serve`.
struct RelayStop(PathBuf, u16);

impl Drop for RelayStop {
    fn drop(&mut self) {
        let paths = Paths::rooted(self.0.clone());
        let token = std::fs::read_to_string(paths.relay_token()).unwrap_or_default();
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", self.1)) {
            let req = format!(
                "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}",
                self.1, token.trim(),
            );
            let _ = stream.write_all(req.as_bytes()).and_then(|_| stream.flush());
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.read(&mut [0u8; 256]);
        }
        // The relay writes its final tab registry and shutdown log after closing the listener, then removes relay.json.
        // Skip waiting on a stale relay.json left by a relay that Guard already killed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && (TcpStream::connect(("127.0.0.1", self.1)).is_ok()
                || browse_relay::port::read_relay_state(&paths, self.1).is_some_and(|s| browse_core::sys::process_alive(s.pid)))
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn init_legacy(mcp: &mut Mcp) -> Value {
    mcp.request("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "demo", "version": "1" } }))
}

fn has_tool(tools: &Value, name: &str) -> bool {
    tools.as_array().unwrap().iter().any(|tool| tool["name"] == name)
}

fn has_click_prop(tools: &Value, prop: &str) -> bool {
    tools.as_array().unwrap().iter().find(|t| t["name"] == "click").unwrap()["inputSchema"]["properties"].get(prop).is_some()
}

fn has_tabs_action(tools: &Value, action: &str) -> bool {
    let tabs = tools.as_array().unwrap().iter().find(|t| t["name"] == "tabs").unwrap();
    tabs["inputSchema"]["properties"]["action"]["enum"].as_array().unwrap().iter().any(|v| v == action)
}

fn list_changed_count(notifications: &[Value]) -> usize {
    notifications.iter().filter(|n| n["method"] == "notifications/tools/list_changed").count()
}

#[test]
fn mcp_labs_env_applies_without_starting_relay_and_on_browserless_relay() {
    let home = std::env::temp_dir().join(format!("browse-mcp-labs-env-{}", browse_core::rand::random_hex(6)));
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let _stop = RelayStop(home.clone(), port);

    // Autostart is enabled on every client below: initialize, tools/list, and the watcher must not start a relay.
    let mut plain = Mcp::start_with(&home, port, Some("plain"), Some("pdf,hold,restrictTabs"), true);
    assert_eq!(init_legacy(&mut plain)["capabilities"]["tools"]["listChanged"], true);
    let listed = plain.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&listed, "pdf") && has_click_prop(&listed, "hold") && has_tabs_action(&listed, "restrict"));
    assert!(!has_click_prop(&listed, "frame") && !has_tool(&listed, "execute"));

    let mut exec = Mcp::start_with(&home, port, Some("execute"), Some("pdf,hold,restrictTabs"), true);
    init_legacy(&mut exec);
    let exec_tools = exec.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&exec_tools, "execute") && !has_tool(&exec_tools, "pdf") && has_tabs_action(&exec_tools, "restrict"));

    let mut all = Mcp::start_with(&home, port, Some("all"), Some("pdf,hold"), true);
    init_legacy(&mut all);
    let all_tools = all.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&all_tools, "execute") && has_tool(&all_tools, "pdf") && has_click_prop(&all_tools, "hold"));

    let mut modern = Mcp::start_with(&home, port, Some("plain"), Some("pdf,hold"), true);
    let modern_tools = modern.request("tools/list", json!({ "_meta": modern_meta() }))["tools"].clone();
    assert!(has_tool(&modern_tools, "pdf") && has_click_prop(&modern_tools, "hold"));

    let mut disabled = Mcp::start_with(&home, port, Some("plain"), None, true);
    init_legacy(&mut disabled);
    let off = disabled.request("tools/list", json!({}))["tools"].clone();
    assert!(!has_tool(&off, "pdf") && !has_click_prop(&off, "hold") && !has_tabs_action(&off, "restrict"));

    std::thread::sleep(Duration::from_millis(300));
    let paths = Paths::rooted(home.clone());
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "tools/list and watcher must not autostart a relay (port {port}, token={}, state={:?})", paths.relay_token().exists(), browse_relay::port::read_relay_state(&paths, port));
    drop((disabled, modern, all, exec, plain));

    // A running relay exposes its own OPENCODE_BROWSER_LABS before any browser connects.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let _relay = Guard(
        Command::new(env!("CARGO_BIN_EXE_browse"))
            .arg("serve")
            .env("OPENCODE_BROWSER_HOME", &home)
            .envs([("OPENCODE_BROWSER_PORT", port.to_string()), ("OPENCODE_BROWSER_LABS", "pdf,hold".into()), ("OPENCODE_BROWSER_UPDATE_CHECK", "0".into())])
            .env_remove("OPENCODE_BROWSER_TOOLS")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("browse serve starts"),
    );
    wait_for("the relay", Duration::from_secs(15), || {
        runtime.block_on(async { browse_relay::client::request(port, "GET", "/version", &[], None, Duration::from_secs(1)).await.is_ok() })
    });
    let mut mcp = Mcp::start_with(&home, port, Some("plain"), None, false);
    init_legacy(&mut mcp);
    let relay_tools = mcp.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&relay_tools, "pdf") && has_click_prop(&relay_tools, "hold"));
    let (_, notes) = mcp.request_with_notifications("tools/call", json!({ "name": "status", "arguments": {} }));
    assert_eq!(list_changed_count(&notes), 0, "{notes:?}");
}

#[test]
fn mcp_labs_cold_start_delayed_settings_removal_and_surfaces() {
    let home = std::env::temp_dir().join(format!("browse-mcp-labs-cold-{}", browse_core::rand::random_hex(6)));
    std::fs::create_dir_all(&home).unwrap();
    let paths = Paths::rooted(home.clone());
    let port = free_port();
    let _stop = RelayStop(home.clone(), port);
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    let mut plain = Mcp::start_with(&home, port, Some("plain"), None, true);
    let mut exec = Mcp::start_with(&home, port, Some("execute"), None, false);
    let mut all = Mcp::start_with(&home, port, Some("all"), None, false);
    let mut unlisted = Mcp::start_with(&home, port, Some("plain"), None, false);
    for mcp in [&mut plain, &mut exec, &mut all, &mut unlisted] {
        assert_eq!(init_legacy(mcp)["capabilities"]["tools"]["listChanged"], true);
    }
    let before = plain.request("tools/list", json!({}))["tools"].clone();
    assert!(!has_tool(&before, "pdf") && !has_click_prop(&before, "hold") && !has_tabs_action(&before, "restrict"));
    assert!(!has_tabs_action(&exec.request("tools/list", json!({}))["tools"], "restrict"));
    let all_before = all.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&all_before, "execute") && !has_tool(&all_before, "pdf"));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "no relay before the first tool call (port {port}, token={}, state={:?})", paths.relay_token().exists(), browse_relay::port::read_relay_state(&paths, port));

    // Cold startup: the first tool call autostarts the relay and finishes before any extension connects.
    let status_call = || json!({ "name": "status", "arguments": {} });
    let (status, notes) = plain.request_with_notifications("tools/call", status_call());
    assert_ne!(status["isError"], true, "{status}");
    assert_eq!(list_changed_count(&notes), 0, "{notes:?}");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok(), "status must autostart the relay");

    // Extension connects and sends `ready`, before asynchronously sending `settings`.
    let auth = format!("Bearer {}", std::fs::read_to_string(paths.relay_token()).unwrap().trim());
    let (ext_tx, ext_rx) = mpsc::unbounded_channel();
    runtime.spawn(fake_extension(port, paths, "labs-test", Arc::default(), ext_rx));
    wait_for("the extension to connect", Duration::from_secs(15), || {
        let body = serde_json::to_vec(&status_call()).unwrap();
        runtime.block_on(async {
            browse_relay::client::request(port, "POST", "/tools/call", &[("Authorization", auth.as_str())], Some(&body), Duration::from_secs(5))
                .await
                .ok()
                .and_then(|res| res.json())
                .is_some_and(|v| v["content"][0]["text"].as_str().is_some_and(|t| t.contains("\"connected\":true")))
        })
    });
    let (_, ready_notes) = plain.request_with_notifications("tools/call", status_call());
    assert_eq!(list_changed_count(&ready_notes), 0, "no change before settings arrive: {ready_notes:?}");

    // Delayed settings arrive with NO further tools/call on plain or all; execute ignores pdf/hold; unlisted stays silent.
    let send_labs = |labs: Value| {
        ext_tx.send(json!({ "method": "settings", "params": { "humanInput": "on", "labs": labs, "idleMinutes": 10 } })).unwrap();
    };
    send_labs(json!({ "pdf": "on", "hold": "on" }));
    plain.wait_for_list_changed(Duration::from_secs(10));
    all.wait_for_list_changed(Duration::from_secs(10));
    assert_eq!(list_changed_count(&exec.request_with_notifications("tools/call", status_call()).1), 0);
    assert_eq!(list_changed_count(&unlisted.request_with_notifications("tools/call", status_call()).1), 0);
    let plain_on = plain.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&plain_on, "pdf") && has_click_prop(&plain_on, "hold"));
    let all_on = all.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&all_on, "execute") && has_tool(&all_on, "pdf") && has_click_prop(&all_on, "hold"));
    assert_eq!(list_changed_count(&plain.request_with_notifications("tools/call", status_call()).1), 0);

    // Schema-only removal (hold off) plus execute-visible action (restrictTabs on) notifies all three surfaces.
    send_labs(json!({ "pdf": "on", "hold": "off", "restrictTabs": "on" }));
    for mcp in [&mut plain, &mut exec, &mut all] {
        mcp.wait_for_list_changed(Duration::from_secs(10));
    }
    let plain_mid = plain.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&plain_mid, "pdf") && !has_click_prop(&plain_mid, "hold") && has_tabs_action(&plain_mid, "restrict"));
    let exec_mid = exec.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&exec_mid, "execute") && !has_tool(&exec_mid, "pdf") && has_tabs_action(&exec_mid, "restrict"));
    let all_mid = all.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&all_mid, "execute") && has_tool(&all_mid, "pdf") && !has_click_prop(&all_mid, "hold") && has_tabs_action(&all_mid, "restrict"));

    // Turning Labs off removes the tool and action and notifies every surface without another tool call.
    send_labs(json!({ "pdf": "off", "hold": "off", "restrictTabs": "off" }));
    for mcp in [&mut plain, &mut exec, &mut all] {
        mcp.wait_for_list_changed(Duration::from_secs(10));
    }
    let plain_off = plain.request("tools/list", json!({}))["tools"].clone();
    assert!(!has_tool(&plain_off, "pdf") && !has_click_prop(&plain_off, "hold") && !has_tabs_action(&plain_off, "restrict"));
    assert!(!has_tabs_action(&exec.request("tools/list", json!({}))["tools"], "restrict"));
    let all_off = all.request("tools/list", json!({}))["tools"].clone();
    assert!(has_tool(&all_off, "execute") && !has_tool(&all_off, "pdf") && !has_tabs_action(&all_off, "restrict"));

    // Active background watcher must not block exit when stdin closes.
    assert!(plain.close_stdin_and_wait(Duration::from_secs(3)).success());
}
