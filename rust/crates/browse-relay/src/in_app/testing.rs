//! A relay under test and a scripted in-app host at the other end of its connection, whose pages load at once.

pub(super) use std::sync::Arc;
pub(super) use std::time::Duration;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

pub(super) use browse_core::{Browser, TabOptions, TargetId, ToolContext};
use browse_core::{Content, Tool, ToolCallRequest, ToolOutput, ToolSpec};
pub(super) use futures_util::{FutureExt, SinkExt, StreamExt};
pub(super) use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
pub(super) use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::WebSocketStream;
pub(super) use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::cdp::InAppTabCdp;
use super::transport::Transport;
pub(super) use crate::browser::ScopedBrowser;
use crate::paths::Paths;
pub(super) use crate::relay::{Caller, PaneId, Relay, TabOwner};
pub(super) use crate::tests::drivers_tests::{FakeBrowser, register};

pub(super) type Socket = WebSocketStream<DuplexStream>;

const PATIENCE: Duration = Duration::from_secs(20);

// ---- Raw sockets ----

pub(super) async fn pair(buffer: usize) -> (Socket, Socket) {
    let (a, b) = tokio::io::duplex(buffer);
    (WebSocketStream::from_raw_socket(a, Role::Server, None).await, WebSocketStream::from_raw_socket(b, Role::Client, None).await)
}

fn text(value: &Value) -> Message {
    Message::Text(value.to_string().into())
}

pub(super) async fn send<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, value: Value) { ws.send(text(&value)).await.unwrap(); }

/// The next JSON frame, or `{ "close": code }`. Reading answers pings.
pub(super) async fn next<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    loop {
        match timeout(Duration::from_secs(200), ws.next()).await.expect("an answer").expect("the socket stays open").unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Close(close) => return json!({ "close": close.map(|c| u16::from(c.code)) }),
            _ => {}
        }
    }
}

pub(super) fn event(name: &str, params: Value) -> Value { json!({ "type": "event", "event": name, "params": params }) }

pub(super) fn hello(sessions: Value) -> Value {
    json!({ "method": "hello", "params": {
        "driverVersion": 1, "version": " 2.0 ", "capabilities": ["tabs-focus"], "urlSource": "frame-tree", "preferInApp": true, "sessions": sessions,
    } })
}

pub(super) fn hello_with(sessions: Value, key: &str, value: Value) -> Value {
    let mut hello = hello(sessions);
    hello["params"][key] = value;
    hello
}

pub(super) fn cdp_event(target: &str, method: &str, params: Value) -> Value {
    event("cdp.event", json!({ "targetId": target, "method": method, "params": params }))
}

pub(super) fn who(id: &str) -> Caller { Caller::OpenCode(id.parse().unwrap()) }

pub(super) async fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(5)).await;
    }
}

// ---- The relay ----

/// Stands in for tools the relay can't link or keep running: `pdf` gates on its lab like the real one, `hold` works in
/// a tab without end, and any other name stays where the relay started it without touching anything.
struct StandIn(ToolSpec);

impl StandIn {
    fn named(name: &str) -> Arc<dyn Tool> {
        Arc::new(Self(ToolSpec { name: name.into(), description: String::new(), input_schema: json!({ "type": "object" }), output_schema: None }))
    }
}

#[async_trait::async_trait]
impl Tool for StandIn {
    fn spec(&self) -> ToolSpec {
        self.0.clone()
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let tab = browse_core::require_tab(&args)?;
        match self.0.name.as_str() {
            "pdf" if !ctx.browser.lab_enabled(tab, "pdf").await => return Ok(ToolOutput::error("pdf is off")),
            "pdf" => {
                ctx.browser.tab_driver(tab).await?;
                return Ok(ToolOutput::text("printed"));
            }
            "hold" => drop(ctx.browser.tab_driver(tab).await?),
            _ => {}
        }
        std::future::pending().await
    }
}

pub(super) fn fresh_paths() -> Paths { Paths::rooted(std::env::temp_dir().join(format!("browse-in-app-test-{}", browse_core::rand::random_hex(6)))) }

pub(super) struct Rig {
    pub handle: crate::RelayHandle,
    pub relay: Arc<Relay>,
    pub paths: Paths,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.handle.stop();
        let _ = std::fs::remove_dir_all(&self.paths.data);
    }
}

impl Rig {
    pub(super) async fn new() -> Self { Self::at(fresh_paths()).await }

    pub(super) async fn at(paths: Paths) -> Self {
        let mut tools = crate::tools();
        tools.extend(browse_page::tools());
        tools.push(StandIn::named("pdf"));
        tools.extend(browse_script::tools(&tools));
        tools.push(StandIn::named("hold"));
        let options = crate::ServeOptions { port: Some(0), paths: paths.clone(), version: "9.9.9".into(), ..Default::default() };
        let handle = crate::start(options, tools).await.unwrap();
        Self { relay: handle.relay.clone(), handle, paths }
    }

    /// From now on `name` never ends and touches nothing.
    pub(super) fn stall(&self, name: &str) {
        let mut tools = self.relay.tools.write().unwrap();
        tools.retain(|tool| tool.spec().name != name);
        tools.push(StandIn::named(name));
    }

    /// Connects a paired Chrome extension; returns its browser id and the commands it got.
    pub(super) async fn chrome(&self, profile: &str) -> (String, Arc<crate::tests::Seen>) {
        let socket = crate::tests::pair_with_token(self.handle.port(), &self.paths, profile).await;
        let (seen, events) = crate::tests::fake_extension(socket, 700);
        events.send(json!({ "method": "ready" })).unwrap();
        eventually("Chrome", || self.relay.st().connected()).await;
        (self.relay.st().links[0].id.clone(), seen)
    }

    pub(super) fn client(&self, session: &str) -> Client {
        let headers = vec![(browse_core::CLIENT_HEADER, "opencode".into()), (browse_core::SESSION_HEADER, session.into())];
        Client { relay: self.relay.clone(), caller: who(session), headers }
    }

    /// Another client, which may claim a session all the same.
    pub(super) fn other(&self, client: &str, session: Option<&str>) -> Client {
        let mut headers = vec![(browse_core::CLIENT_HEADER, client.to_string())];
        headers.extend(session.map(|s| (browse_core::SESSION_HEADER, s.to_string())));
        Client { relay: self.relay.clone(), caller: Caller::Shared, headers }
    }

    pub(super) fn nobody(&self) -> Client { Client { relay: self.relay.clone(), caller: Caller::Shared, headers: Vec::new() } }

    pub(super) fn transport(&self) -> Arc<Transport> { self.relay.st().pane_registry.in_app.as_ref().unwrap().transport.clone() }

    pub(super) fn pane(&self, session: &str) -> Option<PaneId> { self.relay.st().pane_of(&who(session)).map(|pane| pane.id) }

    pub(super) fn target(&self, tab: i64) -> String { self.relay.st().table_of(tab).get(&tab).unwrap().target_id().to_string() }

    pub(super) fn url(&self, tab: i64) -> String { self.relay.st().table_of(tab).get(&tab).map(|t| t.url.clone()).unwrap_or_default() }

    pub(super) fn has(&self, tab: i64) -> bool { self.relay.st().table_of(tab).contains_key(&tab) }

    /// How many tabs are published anywhere, and how many targets the host connection tracks.
    pub(super) fn live(&self) -> (usize, usize) {
        let tabs = self.relay.st().all_tables().map(|t| t.values().count()).sum();
        (tabs, self.transport().targets())
    }

    /// The CDP connection beneath a published tab's driver.
    pub(super) fn raw_cdp(&self, tab: i64) -> InAppTabCdp {
        let TabOwner::Pane(pane) = TabOwner::of(tab) else { panic!("not a pane tab") };
        let t = self.transport();
        let revoked = t.with_panes(|panes| panes[&pane].revoked.clone());
        let events = tokio::sync::broadcast::channel(1).0.downgrade();
        InAppTabCdp { transport: t, relay: Arc::downgrade(&self.relay), pane, target: self.target(tab).into(), revoked, events }
    }

    /// A candidate connection over an in-memory socket, and the task serving it.
    pub(super) async fn dial(&self) -> (Socket, JoinHandle<()>) {
        let (server, peer) = pair(1 << 20).await;
        (peer, tokio::spawn(super::run(self.relay.clone(), server)))
    }

    pub(super) async fn host(&self, sessions: Value) -> Host { self.host_with(hello(sessions)).await }

    pub(super) async fn host_with(&self, hello: Value) -> Host {
        let (mut peer, _) = self.dial().await;
        send(&mut peer, hello).await;
        assert_eq!(next(&mut peer).await["event"], "relay.ready");
        Host::serve(peer, self.relay.clone())
    }

    pub(super) async fn websocket(&self) -> WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
        let mut request = format!("ws://127.0.0.1:{}/in-app", self.relay.port).into_client_request().unwrap();
        request.headers_mut().insert("Authorization", format!("Bearer {}", self.relay.token).parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    pub(super) fn auth(&self) -> Vec<u8> { format!("Authorization: Bearer {}\r\n", self.relay.token).into_bytes() }

    /// One raw HTTP exchange over `stream`.
    pub(super) async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(&self, mut stream: S, method: &str, path: &str, headers: &[u8], body: &str) -> (u16, String) {
        let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: {}\r\n", self.relay.port, body.len());
        stream.write_all(&[head.as_bytes(), headers, b"\r\n", body.as_bytes()].concat()).await.unwrap();
        let mut answer = Vec::new();
        timeout(Duration::from_secs(300), stream.read_to_end(&mut answer)).await.expect("an answer").unwrap();
        let answer = String::from_utf8(answer).unwrap();
        (answer[9..12].parse().unwrap(), answer.split_once("\r\n\r\n").unwrap().1.to_string())
    }

    /// The status of a raw request over loopback.
    pub(super) async fn raw(&self, method: &str, path: &str, headers: &[u8]) -> u16 {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", self.relay.port)).await.unwrap();
        self.exchange(stream, method, path, headers, "").await.0
    }

    /// One in-memory connection served beside the listener, as if it came from `peer`.
    pub(super) fn served_as(&self, peer: &str) -> DuplexStream {
        let (server, client) = tokio::io::duplex(1 << 16);
        tokio::spawn(crate::serve::serve_as_peer(self.relay.clone(), peer.parse().unwrap(), server));
        client
    }

    pub(super) async fn http(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) { self.nobody().http(method, path, body).await }
}

/// One caller of the relay.
#[derive(Clone)]
pub(super) struct Client {
    relay: Arc<Relay>,
    caller: Caller,
    headers: Vec<(&'static str, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Out {
    pub failed: bool,
    pub text: String,
}

impl Out {
    #[track_caller]
    pub(super) fn ok(self) -> Value {
        assert!(!self.failed, "{}", self.text);
        serde_json::from_str(&self.text).or_else(|_| serde_json::from_str(self.text.split("\nWarning: ").next().unwrap())).unwrap_or(Value::String(self.text))
    }

    #[track_caller]
    pub(super) fn err(self) -> String {
        assert!(self.failed, "unexpected success: {}", self.text);
        self.text
    }
}

pub(super) fn new_tab(mut extra: Value) -> Value {
    extra["action"] = "new".into();
    extra
}

fn out_of(out: ToolOutput) -> Out {
    let text = out.content.into_iter().filter_map(|c| if let Content::Text { text } = c { Some(text) } else { None }).collect::<Vec<_>>().join("\n");
    Out { failed: out.is_error, text }
}

impl Client {
    pub(super) fn with(mut self, key: &'static str, value: &str) -> Self {
        self.headers.retain(|(k, _)| *k != key);
        self.headers.push((key, value.into()));
        self
    }

    pub(super) fn view(&self) -> ScopedBrowser { ScopedBrowser::new(self.relay.clone(), self.caller.clone()) }

    pub(super) fn ctx(&self) -> ToolContext { ToolContext { browser: Arc::new(self.view()), file_roots: Vec::new() } }

    pub(super) async fn http(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let auth = format!("Bearer {}", self.relay.token);
        let mut headers = vec![("Authorization", auth.as_str())];
        headers.extend(self.headers.iter().map(|(k, v)| (*k, v.as_str())));
        let body = body.map(|b| b.to_string());
        let r = crate::client::request(self.relay.port, method, path, &headers, body.as_deref().map(str::as_bytes), Duration::from_secs(30)).await.unwrap();
        (r.status, r.json().unwrap_or(Value::Null))
    }

    pub(super) async fn status(&self) -> Value { self.http("GET", "/extension/status", None).await.1 }

    /// A tool call over the HTTP API.
    pub(super) async fn post(&self, name: &str, arguments: Value) -> Out {
        let (status, out) = self.http("POST", "/tools/call", Some(json!({ "name": name, "arguments": arguments }))).await;
        assert_eq!(status, 200, "{out}");
        out_of(serde_json::from_value(out).unwrap())
    }

    /// The same over an in-memory connection, which a paused clock can't outrun.
    pub(super) async fn post_paused(&self, rig: &Rig, name: &str, arguments: Value) -> Out {
        let headers: String = self.headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
        let body = json!({ "name": name, "arguments": arguments }).to_string();
        let (status, out) = rig.exchange(rig.served_as("127.0.0.1:5000"), "POST", "/tools/call", &[rig.auth().as_slice(), headers.as_bytes()].concat(), &body).await;
        assert_eq!(status, 200, "{out}");
        out_of(serde_json::from_str(&out).unwrap())
    }

    /// A tool call the way the HTTP API runs it.
    pub(super) async fn call(&self, name: &str, arguments: Value) -> Out {
        let request = ToolCallRequest { name: name.into(), arguments };
        out_of(crate::serve::call_tool_as(&self.relay, self.caller.clone(), request, None, None).await.unwrap())
    }

    pub(super) fn spawn(&self, name: &'static str, arguments: Value) -> JoinHandle<Out> {
        let client = self.clone();
        tokio::spawn(async move { client.call(name, arguments).await })
    }

    pub(super) async fn ok(&self, name: &str, arguments: Value) -> Value {
        timeout(PATIENCE, self.call(name, arguments.clone())).await.unwrap_or_else(|_| panic!("{name} {arguments} hung")).ok()
    }

    pub(super) async fn err(&self, name: &str, arguments: Value) -> String {
        timeout(PATIENCE, self.call(name, arguments.clone())).await.unwrap_or_else(|_| panic!("{name} {arguments} hung")).err()
    }

    pub(super) async fn open(&self, extra: Value) -> i64 { self.ok("tabs", new_tab(extra)).await["tab"].as_i64().unwrap() }

    /// Starts a handoff nobody waits on and returns its id.
    pub(super) async fn handoff(&self, tab: i64) -> String {
        self.ok("handoff", json!({ "tab": tab, "message": "Sign in", "wait": false })).await["handoffId"].as_str().unwrap().to_string()
    }
}

// ---- The scripted host ----

struct Page {
    frame: String,
    url: String,
    scrolled: f64,
}

fn top_frame(id: &str, url: &str, load: u64) -> Value {
    // Embedded Chromium names a top-level frame's missing parent with an empty id.
    json!({ "id": id, "parentId": "", "loaderId": format!("L{load}"), "url": url })
}

/// The method a call runs, inside `cdp.send` or not.
fn step(call: &Value) -> &str {
    let method = call["method"].as_str().unwrap();
    if method == "cdp.send" { call["params"]["method"].as_str().unwrap() } else { method }
}

fn evaluated(value: Value) -> Value {
    json!({ "result": { "value": value } })
}

#[derive(Default)]
pub(super) struct Script {
    seen: Vec<Value>,
    /// Calls to these methods, or CDP methods, wait for [Host::release].
    hold: HashSet<&'static str>,
    held: Vec<Value>,
    /// Methods answered with an error code.
    pub fail: HashMap<&'static str, &'static str>,
    /// How often `Page.getFrameTree` fails before it answers.
    pub tree_failures: usize,
    /// `Page.getFrameTree` names no frame.
    pub empty_tree: bool,
    /// Each new target closes before its `tabs.open` is answered.
    pub close_early: bool,
    /// Each navigation commits in a new main frame.
    pub swap_frames: bool,
    /// What `location.href` says instead of the frame tree's URL.
    pub href: Option<String>,
    pub platform: &'static str,
    pages: HashMap<String, Page>,
    card_waits: Vec<Value>,
    opened: u64,
    loads: u64,
    closed_with: Option<u16>,
}

impl Script {
    fn page(&mut self, target: &str) -> &mut Page {
        self.pages.entry(target.into()).or_insert_with(|| Page { frame: format!("{target}-main"), url: "about:blank".into(), scrolled: 0.0 })
    }

    fn commit(&mut self, target: &str, url: &str, out: &mut Vec<Value>) -> Value {
        self.loads += 1;
        let (load, swap) = (self.loads, self.swap_frames);
        let page = self.page(target);
        page.url = url.into();
        if swap {
            page.frame = format!("{target}-swap{load}");
        }
        let frame = top_frame(&page.frame, url, load);
        out.push(cdp_event(target, "Page.frameNavigated", json!({ "frame": frame })));
        for name in ["DOMContentLoaded", "load", "networkIdle"] {
            out.push(cdp_event(target, "Page.lifecycleEvent", json!({ "frameId": frame["id"], "loaderId": frame["loaderId"], "name": name })));
        }
        json!({ "frameId": frame["id"], "loaderId": frame["loaderId"] })
    }

    fn answer(&mut self, call: Value, out: &mut Vec<Value>) {
        let (method, params) = (call["method"].as_str().unwrap().to_string(), call["params"].clone());
        let key = step(&call).to_string();
        if let Some(code) = self.fail.get(key.as_str()) {
            return out.push(json!({ "id": call["id"], "error": { "code": code, "message": "host says no" } }));
        }
        let target = params["targetId"].as_str().unwrap_or_default();
        let result = match method.as_str() {
            "tabs.open" => {
                self.opened += 1;
                let target = format!("t{}", self.opened);
                if self.close_early {
                    out.push(event("tabs.closed", json!({ "targetId": target })));
                } else {
                    self.page(&target);
                }
                json!({ "targetId": target })
            }
            "tabs.close" | "tabs.release" => {
                self.pages.remove(target);
                json!({})
            }
            "cdp.send" => match self.cdp(&call["id"], target, &key, &params["params"], out) {
                Some(result) => result,
                None => return,
            },
            _ => json!({}),
        };
        out.push(json!({ "id": call["id"], "result": result }));
    }

    fn cdp(&mut self, id: &Value, target: &str, method: &str, params: &Value, out: &mut Vec<Value>) -> Option<Value> {
        if !self.pages.contains_key(target) {
            return Some(json!({}));
        }
        let load = self.loads;
        Some(match method {
            "Page.getFrameTree" if self.tree_failures > 0 => {
                self.tree_failures -= 1;
                out.push(json!({ "id": id, "error": { "code": "protocol", "message": "not ready" } }));
                return None;
            }
            "Page.getFrameTree" if self.empty_tree => json!({}),
            "Page.getFrameTree" => {
                let page = self.page(target);
                json!({ "frameTree": { "frame": top_frame(&page.frame, &page.url, load) } })
            }
            "Page.navigate" => self.commit(target, params["url"].as_str().unwrap(), out),
            "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
            "Network.getCookies" => json!({ "cookies": [{ "domain": "example.com" }, { "domain": "bank.com" }] }),
            "Input.dispatchMouseEvent" => {
                self.page(target).scrolled += params["deltaY"].as_f64().unwrap_or(0.0);
                json!({})
            }
            "Runtime.evaluate" if params["returnByValue"] != true => json!({ "result": { "type": "object", "objectId": "1.7.1" } }),
            "Runtime.evaluate" => {
                let expression = params["expression"].as_str().unwrap();
                evaluated(match browse_page::packaged::parse_call(expression).map(|(script, _)| script.name) {
                    Some("tab-info") => json!([self.href.clone().unwrap_or_else(|| self.page(target).url.clone()), "Fake page"]),
                    Some("handoff-wait") => {
                        self.card_waits.push(id.clone());
                        return None;
                    }
                    Some(_) => json!(true),
                    None if expression == "navigator.platform" => json!(self.platform),
                    None => json!(42),
                })
            }
            "Runtime.callFunctionOn" => {
                let declaration = params["functionDeclaration"].as_str().unwrap();
                let helper = declaration.split_once("return this.").and_then(|(_, rest)| rest.split_once('(')).map_or("", |(name, _)| name);
                evaluated(match helper {
                    "scrollState" => json!({ "x": 0.0, "y": self.page(target).scrolled, "width": 800.0, "height": 6000.0, "clientWidth": 800.0, "clientHeight": 600.0, "hidden": false }),
                    "pageScrollPoint" => json!({ "x": 400.0, "y": 300.0 }),
                    "viewport" => json!({ "width": 800.0, "height": 600.0 }),
                    _ => Value::Null,
                })
            }
            _ => json!({}),
        })
    }

    fn receive(&mut self, message: &str, out: &mut Vec<Value>) {
        let call: Value = serde_json::from_str(message).unwrap();
        check_shape(&call);
        self.seen.push(call.clone());
        if self.hold.contains(step(&call)) { self.held.push(call) } else { self.answer(call, out) }
    }
}

/// Every outbound call has exactly the fields the protocol gives it, so none names a calling session for a tab.
pub(super) fn check_shape(call: &Value) {
    let keys = |v: &Value| -> BTreeSet<String> { v.as_object().unwrap().keys().cloned().collect() };
    let set = |keys: &[&str]| -> BTreeSet<String> { keys.iter().map(|k| k.to_string()).collect() };
    assert_eq!(keys(call), set(&["id", "method", "params"]));
    assert!(!call.to_string().contains("callerSessionId"));
    let params = &call["params"];
    let allowed = match call["method"].as_str().unwrap() {
        "tabs.open" => {
            assert!(params["options"].get("initialUrl").is_none() && params["options"].get("initial_url").is_none(), "{params}");
            set(&["sessionId", "options"])
        }
        "tabs.close" | "tabs.release" | "tabs.focus" => set(&["targetId"]),
        "cdp.send" if params.get("sessionId").is_some() => set(&["targetId", "method", "params", "sessionId"]),
        "cdp.send" => {
            assert!(params["params"].is_object(), "{call}");
            set(&["targetId", "method", "params"])
        }
        other => panic!("unknown call {other}"),
    };
    assert_eq!(keys(params), allowed, "{call}");
}

/// The host's end of a live connection. Dropping it disconnects.
pub(super) struct Host {
    script: Arc<Mutex<Script>>,
    tx: mpsc::UnboundedSender<Value>,
    relay: Arc<Relay>,
    task: JoinHandle<()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        // A malformed call panics in the serving task; fail the test with it.
        if let Some(Err(error)) = (&mut self.task).now_or_never()
            && error.is_panic()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

impl Host {
    pub(super) fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut ws: WebSocketStream<S>, relay: Arc<Relay>) -> Self {
        let script = Arc::new(Mutex::new(Script { platform: "MacIntel", ..Default::default() }));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let shared = script.clone();
        let task = tokio::spawn(async move {
            loop {
                let mut out = Vec::new();
                tokio::select! {
                    biased;
                    command = rx.recv() => match command {
                        Some(value) => out.push(value),
                        None => return,
                    },
                    message = ws.next() => match message {
                        Some(Ok(Message::Text(message))) => shared.lock().unwrap().receive(&message, &mut out),
                        Some(Ok(Message::Close(close))) => {
                            shared.lock().unwrap().closed_with = close.map(|c| u16::from(c.code));
                            return;
                        }
                        Some(Ok(_)) => {}
                        _ => return,
                    },
                }
                for value in out {
                    if ws.send(text(&value)).await.is_err() {
                        return;
                    }
                }
            }
        });
        Self { script, tx, relay, task }
    }

    pub(super) fn script(&self) -> MutexGuard<'_, Script> { self.script.lock().unwrap() }

    pub(super) fn send(&self, value: Value) { self.tx.send(value).unwrap(); }

    pub(super) fn emit(&self, name: &str, params: Value) { self.send(event(name, params)); }

    pub(super) fn cdp_event(&self, target: &str, method: &str, params: Value) { self.send(cdp_event(target, method, params)); }

    /// The page in `target` goes to `url` by itself, in main frame `frame`.
    pub(super) fn go(&self, target: &str, frame: &str, url: &str) {
        let mut out = Vec::new();
        let mut script = self.script();
        script.page(target).frame = frame.into();
        script.commit(target, url, &mut out);
        out.into_iter().for_each(|e| self.send(e));
    }

    pub(super) fn popup(&self, target: &str, opener: &str) {
        self.script().page(target);
        self.emit("tabs.opened", json!({ "targetId": target, "openerTargetId": opener }));
    }

    pub(super) fn close(&self, target: &str) {
        self.script().pages.remove(target);
        self.emit("tabs.closed", json!({ "targetId": target }));
    }

    /// Waits until the relay handled everything sent so far.
    pub(super) async fn settle(&self) {
        let t = self.relay.st().pane_registry.in_app.as_ref().unwrap().transport.clone();
        let mut probe = t.probe_target();
        self.cdp_event("probe", "Probe.ping", json!({}));
        timeout(PATIENCE, probe.recv()).await.expect("settled").unwrap();
    }

    pub(super) async fn sync(&self, prefer: bool, sessions: Value) {
        self.emit("sessions.sync", json!({ "preferInApp": prefer, "sessions": sessions }));
        self.settle().await;
    }

    pub(super) fn hold(&self, method: &'static str) { self.script().hold.insert(method); }

    pub(super) async fn held(&self) -> Value {
        eventually("a held call", || !self.script().held.is_empty()).await;
        self.script().held[0].clone()
    }

    /// How many calls are held.
    pub(super) fn holding(&self) -> usize { self.script().held.len() }

    /// Answers the first held call alone with an error.
    pub(super) fn refuse_held(&self, code: &str) {
        let call = self.script().held.remove(0);
        self.send(json!({ "id": call["id"], "error": { "code": code, "message": "host says no" } }));
    }

    pub(super) fn release(&self) {
        let mut script = self.script();
        script.hold.clear();
        let mut out = Vec::new();
        for call in std::mem::take(&mut script.held) {
            script.answer(call, &mut out);
        }
        out.into_iter().for_each(|o| self.send(o));
    }

    /// The user presses Continue on the handoff card shown.
    pub(super) async fn proceed(&self) {
        eventually("a handoff card", || !self.script().card_waits.is_empty()).await;
        for id in self.script().card_waits.drain(..) {
            self.send(json!({ "id": id, "result": evaluated(json!("continue")) }));
        }
    }

    /// Params of every `method` call so far.
    pub(super) fn calls(&self, method: &str) -> Vec<Value> {
        self.script().seen.iter().filter(|c| c["method"] == method).map(|c| c["params"].clone()).collect()
    }

    /// Params of every CDP `method` call so far.
    pub(super) fn cdp(&self, method: &str) -> Vec<Value> {
        self.calls("cdp.send").into_iter().filter(|c| c["method"] == method).map(|c| c["params"].clone()).collect()
    }

    pub(super) fn evaluated(&self, expression: &str) -> usize {
        self.cdp("Runtime.evaluate").iter().filter(|p| p["expression"] == expression).count()
    }

    pub(super) fn closed(&self) -> Vec<String> { self.calls("tabs.close").iter().map(|p| p["targetId"].as_str().unwrap().to_string()).collect() }

    pub(super) fn open_targets(&self) -> usize { self.script().pages.len() }

    pub(super) async fn closed_with(&self) -> u16 {
        eventually("the connection to close", || self.script().closed_with.is_some()).await;
        self.script().closed_with.unwrap()
    }
}
