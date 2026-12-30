//! The real `browse mcp` in front of a relay with an in-app host: which sessions reach their pane, and handoff events
//! for streams that name no session.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use browse_relay::paths::Paths;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const SESSION: &str = "ai.opencode/sessionID";
const UNUSED: i64 = 3_000_000_001;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: Receiver<Value>,
    client: &'static str,
    next: u64,
    skipped: Vec<Value>,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Mcp {
    fn start(world: &World, client: &'static str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_browse"))
            .args(["mcp", "--tools", "plain"])
            .env("OPENCODE_BROWSER_HOME", &world.home)
            .env("OPENCODE_BROWSER_PORT", world.relay.port().to_string())
            .envs([("OPENCODE_BROWSER_UPDATE_CHECK", "0"), ("OPENCODE_BROWSER_AUTO_UPDATE", "off"), ("OPENCODE_BROWSER_AUTOSTART", "0")])
            .env_remove("OPENCODE_BROWSER_TOOLS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, pipe) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        let (tx, stdout) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self { child, stdin, stdout, client, next: 0, skipped: Vec::new() }
    }

    fn send(&mut self, method: &str, mut params: Value, session: Option<&str>) -> u64 {
        self.next += 1;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": { "extensions": { "io.modelcontextprotocol/events": {} } },
            "io.modelcontextprotocol/clientInfo": { "name": self.client, "version": "test" },
        });
        if let Some(session) = session {
            params["_meta"][SESSION] = session.into();
        }
        writeln!(self.stdin, "{}", json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params })).unwrap();
        self.next
    }

    fn read(&mut self) -> Value {
        self.stdout.recv_timeout(Duration::from_secs(20)).expect("browse mcp answers")
    }

    /// Whether the call succeeded, and its text.
    fn call(&mut self, session: Option<&str>, name: &str, arguments: Value) -> (bool, String) {
        let id = self.send("tools/call", json!({ "name": name, "arguments": arguments }), session);
        loop {
            let answer = self.read();
            if answer["id"] == id {
                let result = &answer["result"];
                return (result["isError"] != true, result["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{answer}")).to_string());
            }
            self.skipped.push(answer);
        }
    }

    fn ok(&mut self, session: &str, name: &str, arguments: Value) -> Value {
        let (ok, text) = self.call(Some(session), name, arguments);
        assert!(ok, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    fn open(&mut self) -> i64 {
        self.ok("ses_a", "tabs", json!({ "action": "new", "browser": "in-app" }))["tab"].as_i64().unwrap()
    }

    fn handoff(&mut self, tab: i64) -> (String, String) {
        let started = self.ok("ses_a", "handoff", json!({ "tab": tab, "message": "Sign in", "wait": false }));
        (started["handoffId"].as_str().unwrap().into(), started["cursor"].as_str().unwrap().into())
    }

    /// Starts a stream and returns its id and the cursor it says it is at.
    fn stream(&mut self, arguments: Value, cursor: Option<&str>, session: Option<&str>) -> (u64, String) {
        let id = self.send("events/stream", json!({ "name": "handoff.finished", "arguments": arguments, "cursor": cursor }), session);
        let active = self.about(id);
        assert_eq!((&active["method"], &active["params"]["truncated"]), (&json!("notifications/events/active"), &json!(false)), "{active}");
        (id, active["params"]["cursor"].as_str().unwrap().into())
    }

    fn about(&mut self, id: u64) -> Value {
        loop {
            let message = self.read();
            if message["id"] == id || message["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == id {
                assert!(message.get("error").is_none(), "{message}");
                return message;
            }
            self.skipped.push(message);
        }
    }

    fn event(&mut self, id: u64, handoff: &str, outcome: &str) -> String {
        let event = self.about(id);
        assert_eq!(event["method"], "notifications/events/event", "{event}");
        let data = &event["params"]["data"];
        assert_eq!((&data["handoffId"], &data["outcome"]), (&json!(handoff), &json!(outcome)), "{event}");
        event["params"]["cursor"].as_str().unwrap().into()
    }

    fn finished(&mut self, id: u64, handoff: &str, outcome: &str) -> String {
        let cursor = self.event(id, handoff, outcome);
        assert_eq!(self.about(id)["result"]["resultType"], "complete");
        cursor
    }

    fn cancel(&mut self, id: u64) {
        writeln!(self.stdin, "{}", json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } })).unwrap();
    }
}

fn event(name: &str, params: Value) -> Value {
    json!({ "type": "event", "event": name, "params": params })
}

/// A host with blank pages that shows handoff cards and leaves them unanswered.
async fn host(port: u16, token: String, ready: UnboundedSender<()>, mut out: UnboundedReceiver<Value>) {
    let mut request = format!("ws://127.0.0.1:{port}/in-app").into_client_request().unwrap();
    request.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let hello = json!({ "method": "hello", "params": { "driverVersion": 1, "preferInApp": true, "sessions": { "ses_a": "ses_a", "ses_b": "ses_b" } } });
    ws.send(Message::text(hello.to_string())).await.unwrap();
    let mut opened = 0;
    loop {
        let answer = tokio::select! {
            Some(value) = out.recv() => value,
            message = ws.next() => {
                let Some(Ok(message)) = message else { return };
                let Message::Text(text) = message else { continue };
                let call: Value = serde_json::from_str(&text).unwrap();
                if call["event"] == "relay.ready" {
                    ready.send(()).unwrap();
                    continue;
                }
                assert!(!text.contains("callerSessionId"), "{text}");
                let params = &call["params"]["params"];
                let result = match (call["method"].as_str().unwrap(), call["params"]["method"].as_str().unwrap_or("")) {
                    ("tabs.open", _) => {
                        opened += 1;
                        json!({ "targetId": format!("t{opened}") })
                    }
                    (_, "Page.getFrameTree") => json!({ "frameTree": { "frame": { "id": "F", "loaderId": "L", "url": "about:blank" } } }),
                    (_, "Page.createIsolatedWorld") => json!({ "executionContextId": 1 }),
                    (_, "Page.printToPDF") => json!({ "data": "JVBERi0xLjQK" }),
                    (_, "Runtime.evaluate") => match browse_page::packaged::parse_call(params["expression"].as_str().unwrap()).map(|(s, _)| s.name) {
                        Some("handoff-wait") => continue,
                        Some("handoff-install") => json!({ "result": { "value": true } }),
                        _ => json!({ "result": { "value": "MacIntel" } }),
                    },
                    _ => json!({}),
                };
                json!({ "id": call["id"], "result": result })
            }
        };
        if ws.send(Message::text(answer.to_string())).await.is_err() {
            return;
        }
    }
}

struct World {
    runtime: tokio::runtime::Runtime,
    relay: browse_relay::RelayHandle,
    home: PathBuf,
    host: UnboundedSender<Value>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.relay.stop();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn connect(runtime: &tokio::runtime::Runtime, relay: &browse_relay::RelayHandle) -> UnboundedSender<Value> {
    let ((ready, mut up), (to_host, out)) = (unbounded_channel(), unbounded_channel());
    runtime.spawn(host(relay.port(), relay.token().into(), ready, out));
    runtime.block_on(up.recv()).unwrap();
    to_host
}

impl World {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("browse-in-app-mcp-{}", browse_core::rand::random_hex(6)));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let options = browse_relay::ServeOptions { paths: Paths::rooted(home.clone()), port: Some(0), firefox: None, ..Default::default() };
        let mut tools = browse_relay::tools();
        tools.extend(browse_capture::tools());
        let relay = runtime.block_on(browse_relay::start(options, tools)).unwrap();
        Self { host: connect(&runtime, &relay), runtime, relay, home }
    }

    fn finish(&self, tab: i64) {
        let _inside = self.runtime.enter();
        let recorded = || self.relay.relay.st().ring_of(tab).seq;
        let was = recorded();
        self.relay.relay.finish_handoff(tab, "continued");
        let deadline = Instant::now() + Duration::from_secs(10);
        while recorded() == was {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn only_opencode_sessions_reach_their_pane() {
    let world = World::new();
    let tab = Mcp::start(&world, "opencode").open();
    let listed = Mcp::start(&world, "opencode-desktop").ok("ses_a", "tabs", json!({}));
    assert_eq!((&listed["tabs"][0]["tab"], &listed["tabs"][0]["browser"]), (&json!(tab), &json!("in-app")));
    for (client, session) in [("claude-code", Some("ses_a")), ("opencode", Some("ses_b")), ("opencode", None)] {
        let (ok, text) = Mcp::start(&world, client).call(session, "tabs", json!({ "action": "close", "tab": tab }));
        assert!(!ok && text.contains("isn't a browse tab"), "{client}: {text}");
    }
}

/// A private directory inside the relay's first file root (needed when `TMPDIR` is a shared `/tmp`).
fn private_pdf_dir(world: &World) -> PathBuf {
    let dir = world.relay.relay.file_roots[0].join(format!("browse-test-pdf-{}", browse_core::rand::random_hex(6)));
    browse_core::files::create_private_dir(&dir).unwrap();
    dir
}

/// A foreign tab's pdf call answers like one for an unused tab.
fn pdf_reveals_nothing(world: &World, mcp: &mut Mcp, tab: i64) -> String {
    let dir = private_pdf_dir(world);
    let path = dir.join("out.pdf");
    let mut ask = |tab: i64| {
        let (ok, text) = mcp.call(Some("ses_b"), "pdf", json!({ "tab": tab, "path": path }));
        assert!(!ok, "{text}");
        text.replace(&tab.to_string(), "N")
    };
    let foreign = ask(tab);
    let unused = ask(UNUSED);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(foreign, unused);
    foreign
}

#[test]
fn pdf_with_its_lab_off() {
    if !browse_relay::settings::labs_override().is_empty() {
        return;
    }
    let world = World::new();
    let mut mcp = Mcp::start(&world, "opencode");
    let tab = mcp.open();
    let got = pdf_reveals_nothing(&world, &mut mcp, tab);
    assert!(got.contains("Labs feature"), "{got}");
}

#[test]
fn pdf_with_its_lab_on() {
    // The relay reads its labs once per process.
    if browse_relay::settings::labs_override().is_empty() {
        let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "pdf_with_its_lab_on"]).env("OPENCODE_BROWSER_LABS", "pdf").output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
        return;
    }
    let world = World::new();
    let mut mcp = Mcp::start(&world, "opencode");
    let tab = mcp.open();
    let got = pdf_reveals_nothing(&world, &mut mcp, tab);
    assert!(got.contains("isn't a browse tab"), "{got}");
    let dir = private_pdf_dir(&world);
    let path = dir.join("out.pdf");
    let saved = mcp.ok("ses_a", "pdf", json!({ "tab": tab, "path": path }));
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(saved["bytes"], 9);
}

#[test]
fn streams_without_a_session_follow_one_handoff_by_its_id() {
    let world = World::new();
    let mut mcp = Mcp::start(&world, "opencode");
    let tab = mcp.open();
    let shared = format!("{}:0", world.relay.relay.instance_id);

    // A stream for the tab alone sees nothing of the pane.
    let (blind, at) = mcp.stream(json!({ "tab": tab }), None, None);
    assert_eq!(at, shared);

    // Delivered while waiting, without a cursor and with the one the handoff gave.
    let (first, start) = mcp.handoff(tab);
    assert!(start.ends_with(":0") && start.contains("-p"), "{start}");
    let (id, at) = mcp.stream(json!({ "handoffId": first }), None, None);
    assert_eq!(at, shared, "nothing of the pane before the handoff ends");
    world.finish(tab);
    mcp.finished(id, &first, "continued");
    let (second, _) = mcp.handoff(tab);
    let (id, at) = mcp.stream(json!({ "handoffId": second, "tab": tab }), Some(&start), None);
    assert_eq!(at, start);
    world.finish(tab);
    let end = mcp.finished(id, &second, "continued");

    // Replayed, and replayed again from where the stream said it began.
    let (id, before) = mcp.stream(json!({ "handoffId": second }), None, None);
    assert_eq!(mcp.finished(id, &second, "continued"), end);
    let (scope, seq) = browse_relay::parse_handoff_cursor(&end).unwrap();
    assert_eq!(before, format!("{scope}:{}", seq - 1));
    let (id, again) = mcp.stream(json!({ "handoffId": second }), Some(&before), None);
    assert_eq!((again, mcp.finished(id, &second, "continued")), (before.clone(), end.clone()));

    // The session's own stream for the tab does see it.
    let (own, _) = mcp.stream(json!({ "tab": tab }), Some(&before), Some("ses_a"));
    mcp.event(own, &second, "continued");
    mcp.cancel(own);

    // Closing the session closes the handoff.
    let (third, _) = mcp.handoff(tab);
    let (id, _) = mcp.stream(json!({ "handoffId": third }), None, None);
    world.host.send(event("sessions.sync", json!({ "preferInApp": true, "sessions": {} }))).unwrap();
    mcp.finished(id, &third, "closed");

    std::thread::sleep(Duration::from_millis(1200));
    let rest: Vec<Value> = mcp.stdout.try_iter().chain(mcp.skipped.drain(..)).collect();
    assert!(rest.iter().all(|m| m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] != blind), "the blind stream stayed quiet");
}

#[test]
fn ending_a_session_with_a_running_capture_keeps_the_relay_up() {
    let world = World::new();
    let mut mcp = Mcp::start(&world, "opencode");
    let captured = |mcp: &mut Mcp| {
        let tab = mcp.open();
        mcp.ok("ses_a", "network", json!({ "tab": tab, "action": "start" }));
        tab
    };
    let live = |tab: i64| world.relay.relay.st().table_of(tab).contains_key(&tab);
    let settle = |what: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !what() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let tab = captured(&mut mcp);
    assert!(!world.relay.idle(Duration::ZERO));
    world.host.send(event("sessions.sync", json!({ "preferInApp": true, "sessions": { "ses_b": "ses_b" } }))).unwrap();
    settle(&|| !live(tab));
    settle(&|| world.relay.idle(Duration::ZERO));

    // And when another host takes over.
    world.host.send(event("sessions.sync", json!({ "preferInApp": true, "sessions": { "ses_a": "ses_a" } }))).unwrap();
    settle(&|| world.relay.relay.st().panes.values().any(|pane| pane.scope.as_str() == "ses_a"));
    let tab = captured(&mut mcp);
    let _next = connect(&world.runtime, &world.relay);
    assert!(!live(tab));
    settle(&|| world.relay.idle(Duration::ZERO));
    captured(&mut mcp);
}

#[test]
fn a_stream_skips_a_handoff_older_than_it_asked_for() {
    let world = World::new();
    let mut mcp = Mcp::start(&world, "opencode");
    let tab = mcp.open();
    let (old, _) = mcp.handoff(tab);
    world.finish(tab);
    let (probe, _) = mcp.stream(json!({ "handoffId": old }), None, None);
    let end = mcp.finished(probe, &old, "continued");

    let mut quiet = Vec::new();
    for arguments in [json!({ "handoffId": old }), json!({ "handoffId": old, "tab": tab })] {
        let id = mcp.send("events/stream", json!({ "name": "handoff.finished", "arguments": arguments, "cursor": null, "maxAgeMs": 0 }), None);
        let active = mcp.about(id);
        assert_eq!((&active["params"]["cursor"], &active["params"]["truncated"]), (&json!(end), &json!(false)), "{active}");
        quiet.push(id);
    }
    // A later handoff wakes every waiting poll; the expired one stays unsent.
    let (new, _) = mcp.handoff(tab);
    let (id, _) = mcp.stream(json!({ "handoffId": new }), None, None);
    world.finish(tab);
    mcp.finished(id, &new, "continued");
    std::thread::sleep(Duration::from_millis(1200));
    let rest: Vec<Value> = mcp.stdout.try_iter().chain(mcp.skipped.drain(..)).collect();
    for id in quiet {
        assert!(rest.iter().all(|m| m["id"] != id && m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] != id), "{rest:?}");
    }
}
