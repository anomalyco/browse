//! The relay process: one HTTP listener for the extension's WebSocket (/extension), the open version probe
//! (/version) and the token-protected tool API (/tools, /tools/call), plus its housekeeping.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context;
use browse_core::{Content, Tool, ToolCallRequest, ToolContext, ToolOutput};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body as _, Incoming};
use hyper::header::{CONNECTION, EXPECT, HeaderValue, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

use crate::browser::RelayBrowser;
use crate::paths::Paths;
use crate::port::{self, RelayState};
use crate::protocol::{CLOSE_PAIRING_FAILED, EXTENSION_PROTOCOL_VERSION, MIN_EXTENSION_PROTOCOL_VERSION, PAIRING_SCHEME};
use crate::relay::{AutoUpdateStatus, InFlight, Relay, RelayConfig};
use crate::rlog;
use crate::secrets::secrets_equal;

pub(crate) const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_MESSAGE: usize = 256 * 1024 * 1024;
/// How long a turned-away request may keep the relay reading its body before the connection closes instead.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct ServeOptions {
    /// Listen here, with no fallback. None: OPENCODE_BROWSER_PORT, else 19988 falling back to 19990–19997.
    pub port: Option<u16>,
    pub paths: Paths,
    pub version: String,
    pub build_id: String,
    /// Replaces the `autoUpdate` status the extension's pages show (the binary's update state).
    pub auto_update: Option<AutoUpdateStatus>,
    /// Test-only: the ports an unpinned relay tries.
    pub port_candidates: Option<Vec<u16>>,
    /// Where to look for Firefox-family apps, for `nextStep`. The default looks at this computer, except in this
    /// crate's tests and with OPENCODE_BROWSER_FIREFOX_DISCOVERY=0.
    pub firefox: Option<crate::firefox::Discovery>,
    /// The Chrome-family browsers here with browse enabled, to name a local browser that says it is Chrome (Helium
    /// does, on purpose). None: the extension's word is kept.
    pub installed: Option<crate::relay::InstalledBrowsers>,
    /// Names a local browser after its profile when the user turned on the Labs feature. None: never.
    pub profile_names: Option<crate::relay::ProfileNames>,
}

fn default_firefox() -> Option<crate::firefox::Discovery> {
    let off = matches!(std::env::var("OPENCODE_BROWSER_FIREFOX_DISCOVERY").as_deref().map(str::trim), Ok("0" | "false" | "off"));
    (!cfg!(test) && !off).then(crate::firefox::Discovery::system)
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            port: None,
            paths: Paths::from_env(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_id: String::new(),
            auto_update: None,
            port_candidates: None,
            firefox: default_firefox(),
            installed: None,
            profile_names: None,
        }
    }
}

/// A started relay.
pub struct RelayHandle {
    pub relay: Arc<Relay>,
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl RelayHandle {
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn browser(&self) -> RelayBrowser {
        RelayBrowser(self.relay.clone())
    }

    pub fn token(&self) -> &str {
        &self.relay.token
    }

    pub fn stop(&self) {
        self.relay.stop();
    }

    /// See `Relay::set_update_notice`: `(summary, command)`, or None once browse is current.
    pub fn update_notice(&self, notice: Option<(String, String)>) {
        self.relay.set_update_notice(notice);
    }

    /// See `Relay::idle`.
    pub fn idle(&self, quiet: Duration) -> bool {
        self.relay.idle(quiet)
    }

    /// Runs until the relay stops (`stop`, POST /shutdown).
    pub async fn wait(self) {
        let _ = self.task.await;
    }
}

impl Relay {
    /// Nothing would be interrupted by a restart (an update): no call running, no handoff waiting, and no agent
    /// activity for `quiet`. Connected client processes don't count: an agent's `browse mcp` server stays running for
    /// as long as the agent does, and its calls are what actually use the browser.
    pub fn idle(&self, quiet: Duration) -> bool {
        let st = self.st();
        !st.busy() && !st.tabs.has_any_handoff() && st.last_activity.elapsed() >= quiet
    }
}

/// Runs the relay until it stops (SIGINT, SIGTERM, POST /shutdown). `tools` are every crate's tools;
/// the relay's own come from `browse_relay::tools()`.
pub async fn serve(options: ServeOptions, tools: Vec<Arc<dyn Tool>>) -> anyhow::Result<()> {
    serve_until(options, tools, async {
        #[cfg(unix)]
        {
            let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else {
                return std::future::pending().await;
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// Runs the relay until `stop` resolves (or it stops by itself), then closes it cleanly.
pub async fn serve_until(options: ServeOptions, tools: Vec<Arc<dyn Tool>>, stop: impl std::future::Future<Output = ()> + Send + 'static) -> anyhow::Result<()> {
    let handle = start(options, tools).await?;
    let relay = handle.relay.clone();
    tokio::spawn(async move {
        stop.await;
        relay.stop();
    });
    handle.wait().await;
    Ok(())
}

fn relay_host(paths: &Paths) -> IpAddr {
    match crate::config::read_hostname(paths).as_str() {
        "0.0.0.0" => IpAddr::from([0, 0, 0, 0]),
        _ => IpAddr::from([127, 0, 0, 1]),
    }
}

/// Binds the relay and starts serving in the background.
pub async fn start(options: ServeOptions, tools: Vec<Arc<dyn Tool>>) -> anyhow::Result<RelayHandle> {
    let paths = options.paths.clone();
    crate::host::tune_allocator();
    crate::log::set_path(paths.relay_log());
    crate::settings::log_labs_override();
    crate::secrets::remove_stored_secrets(&paths);
    let configured = options.port.unwrap_or_else(port::configured_port);
    let pinned = options.port.is_some() || port::pinned();
    let host = relay_host(&paths);
    let chosen = port::choose_port(&paths, configured, pinned, host, options.port_candidates.clone()).await?;
    let listener = TcpListener::bind((host, chosen)).await.with_context(|| format!("listen on {host}:{chosen}"))?;
    let addr = listener.local_addr()?;
    let relay = Relay::new(RelayConfig {
        paths: paths.clone(),
        configured_port: configured,
        port: addr.port(),
        host: "127.0.0.1".into(),
        version: options.version.clone(),
        build_id: options.build_id.clone(),
        auto_update: options.auto_update.clone(),
        firefox: options.firefox.clone(),
        installed: options.installed.clone(),
        profile_names: options.profile_names.clone(),
    })?;
    *relay.tools.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = tools;
    let state = RelayState { port: addr.port(), configured_port: configured, pid: std::process::id(), instance_id: relay.instance_id.clone(), started_at: relay.started_at.clone() };
    if let Err(error) = port::write_relay_state(&paths, &state) {
        rlog!("relay.state.write_failed", error = error.to_string());
        if addr.port() != configured {
            anyhow::bail!("Write the relay port file: {error}");
        }
    }
    let _ = port::write_last_port(&paths, configured, addr.port());
    // Sessions are gone: tabs are the handle, and their registry replaces the session catalog.
    let _ = std::fs::remove_file(paths.legacy_session_catalog(configured));
    relay.st().load_restorable(crate::registry::load(&paths.tab_registry(configured)));
    relay.ready.store(true, Ordering::SeqCst);
    rlog!(
        "relay.ready",
        url = format!("http://127.0.0.1:{}", addr.port()),
        version = relay.version.clone(),
        pid = std::process::id(),
    );
    crate::watchdog::spawn(&relay);
    let task = tokio::spawn(run(relay.clone(), listener));
    // The Firefox profiles `browse firefox` connected come back by themselves while they listen.
    let attaching = relay.clone();
    tokio::spawn(async move { attaching.auto_attach_firefox().await });
    Ok(RelayHandle { relay, addr, task })
}

async fn run(relay: Arc<Relay>, listener: TcpListener) {
    let heartbeat = tokio::spawn(crate::watchdog::heartbeat(relay.clone()));
    let persister = tokio::spawn(persist_loop(relay.clone()));
    let housekeeping = tokio::spawn(housekeeping(relay.clone()));
    loop {
        let stopped = relay.stopped.notified();
        tokio::pin!(stopped);
        stopped.as_mut().enable();
        if relay.is_stopping() {
            break;
        }
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                let relay = relay.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let relay = relay.clone();
                        async move { Ok::<_, Infallible>(route(relay, peer, request).await) }
                    });
                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).with_upgrades().await;
                });
            }
            _ = &mut stopped => break,
        }
    }
    rlog!("relay.shutdown.start", tabs = relay.st().tabs.active_count());
    drop(listener);
    let links: Vec<_> = relay.st().links.clone();
    for link in &links {
        link.reject_all("Relay closed");
        link.close(1001, "Relay closed");
    }
    // Direct browsers' agent tabs close and their sessions end (each step capped), alongside the links' close.
    tokio::join!(tokio::time::sleep(Duration::from_millis(100)), relay.shutdown_drivers());
    persister.abort();
    housekeeping.abort();
    if let Some(delay) = test_shutdown_delay() {
        tokio::time::sleep(delay).await;
    }
    relay.persist_final();
    rlog!("relay.shutdown.closed", pid = std::process::id());
    // Last, so a client that waits for it to go (relay::stop, before uninstall deletes browse's folders) knows every
    // write is done: relay.json is the relay's "finished with my files" marker while it stops answering.
    port::remove_relay_state(&relay.paths, relay.configured_port, &relay.instance_id);
    heartbeat.abort();
    relay.finished.store(true, Ordering::SeqCst);
}

/// Test-only: holds open the window between the listener closing and the shutdown's final registry write, so the
/// uninstall test sees the writes a client that only waits for /version would miss.
#[cfg(debug_assertions)]
fn test_shutdown_delay() -> Option<Duration> {
    std::env::var("OPENCODE_BROWSER_TEST_SHUTDOWN_DELAY_MS").ok()?.trim().parse::<u64>().ok().filter(|ms| *ms > 0).map(Duration::from_millis)
}

/// Release builds never delay shutdown for tests.
#[cfg(not(debug_assertions))]
fn test_shutdown_delay() -> Option<Duration> {
    None
}

async fn persist_loop(relay: Arc<Relay>) {
    loop {
        relay.persist.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let relay = relay.clone();
        let _ = tokio::task::spawn_blocking(move || relay.persist_now()).await;
    }
}

const PAIR_PAGE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>OpenCode Browse — Pairing</title>
  <style>
    :root { color-scheme: light dark; --bg: #fafafa; --surface: #ffffff; --hair: rgba(0,0,0,0.09); --text: #141416; --muted: #6e6e77; }
    @media (prefers-color-scheme: dark) { :root { --bg: #121214; --surface: #1a1a1d; --hair: rgba(255,255,255,0.10); --text: #f4f4f5; --muted: #a1a1aa; } }
    * { box-sizing: border-box; }
    body { margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 24px; background: var(--bg); color: var(--text); font: 13px/1.5 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; letter-spacing: -0.04px; }
    main { width: 100%; max-width: 400px; padding: 20px; border-radius: 8px; background: var(--surface); border: 1px solid var(--hair); }
    h1 { margin: 0 0 8px; font-size: 15px; font-weight: 600; line-height: 1.35; }
    p { margin: 0; color: var(--muted); }
  </style>
</head>
<body>
  <main>
    <h1>Pairing Firefox with OpenCode Browse</h1>
    <p>If OpenCode Browse settings didn't open automatically, make sure the extension is loaded, then click its toolbar icon and enter the pairing code printed by <code>browse firefox --webext</code>.</p>
  </main>
</body>
</html>
"#;

pub(crate) fn pair_page_response(peer: &SocketAddr, method: &hyper::Method) -> Response<Full<Bytes>> {
    if !crate::origins::is_local_peer(peer) {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "Pairing page is only available on loopback" }));
    }
    if method != hyper::Method::GET {
        return json_response(StatusCode::METHOD_NOT_ALLOWED, &json!({ "error": "Method not allowed" }));
    }
    let mut response = Response::new(Full::new(Bytes::from_static(PAIR_PAGE_HTML.as_bytes())));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("text/html; charset=utf-8"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'"),
    );
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

fn json_response(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    *response.status_mut() = status;
    response.headers_mut().insert("content-type", HeaderValue::from_static("application/json"));
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

fn header<'a>(request: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    request.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Reads and drops what is left of a request body before the answer goes out: closing a connection with body bytes
/// still unread makes the kernel send a reset instead of a clean close, and a macOS client then loses the answer it
/// hasn't read yet. Frames are dropped as they arrive; MAX_BODY and DRAIN_TIMEOUT bound the bytes and the time one
/// request can keep the relay reading. True means the body ended within both, so the connection can be reused.
async fn discard_body(mut body: Incoming) -> bool {
    let drain = async {
        let mut left = MAX_BODY;
        while let Some(frame) = body.frame().await {
            let Ok(frame) = frame else { return false };
            let Ok(data) = frame.into_data() else { continue };
            let Some(remaining) = left.checked_sub(data.len()) else { return false };
            left = remaining;
        }
        true
    };
    tokio::time::timeout(DRAIN_TIMEOUT, drain).await.unwrap_or(false)
}

/// What a route did with the request body, which decides the drain.
#[derive(Clone, Copy)]
enum Body {
    /// It read the body (a POST body), so nothing is left.
    Taken,
    /// It answered without touching the body: drain it before the answer.
    Untouched,
    /// It refused the body unread (413): polling it would read the upload it already turned away.
    Refused,
}

/// The answer to a request, and what it did with the body.
struct Answer {
    response: Response<Full<Bytes>>,
    body: Body,
}

fn untouched(response: Response<Full<Bytes>>) -> Answer {
    Answer { response, body: Body::Untouched }
}

fn too_large() -> Answer {
    let error = json!({ "error": format!("Request body exceeds {MAX_BODY} bytes"), "code": "invalid-request" });
    Answer { response: json_response(StatusCode::PAYLOAD_TOO_LARGE, &error), body: Body::Refused }
}

/// A client announcing `Expect: 100-continue` waits for it before sending the body: polling the body would send
/// `100 Continue`, inviting an upload to a request already turned away, and waiting for a body it may never send.
fn expects_continue(request: &Request<Incoming>) -> bool {
    request.headers().get_all(EXPECT).iter().any(|value| value.to_str().is_ok_and(|v| v.eq_ignore_ascii_case("100-continue")))
}

/// Tells hyper not to reuse the connection: the body was left unread, or the drain couldn't finish, so it can't carry
/// another request.
fn close(mut response: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    response.headers_mut().insert(CONNECTION, HeaderValue::from_static("close"));
    response
}

/// Answers a request, settling whatever is left of its body first: every response goes through here, so an early one
/// (a turned-away request, the version probe) can't leave body bytes unread.
async fn route(relay: Arc<Relay>, peer: SocketAddr, mut request: Request<Incoming>) -> Response<Full<Bytes>> {
    let local = crate::origins::is_local_peer(&peer);
    let Answer { response, body } = answer(relay, peer, &mut request).await;
    // The extension's upgrade hands the connection over; what follows on it is WebSocket frames, not a body.
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return response;
    }
    match body {
        Body::Taken => return response,
        Body::Refused => return close(response),
        Body::Untouched => {}
    }
    // A remote peer has no route that takes a body: /extension is its only one, and that is the upgrade above.
    if !local {
        return close(response);
    }
    // Polling this body would send the 100 Continue it is waiting on; hyper closes a connection it never read instead.
    if expects_continue(&request) {
        return close(response);
    }
    if discard_body(request.into_body()).await {
        response
    } else {
        close(response)
    }
}

async fn answer(relay: Arc<Relay>, peer: SocketAddr, request: &mut Request<Incoming>) -> Answer {
    let local = crate::origins::is_local_peer(&peer);
    let path = request.uri().path().trim_end_matches('/').to_string();
    let path = if path.is_empty() { "/".to_string() } else { path };
    if path == "/pair" && !local {
        return untouched(pair_page_response(&peer, request.method()));
    }
    if !local && path != "/extension" {
        return untouched(json_response(StatusCode::NOT_FOUND, &json!({})));
    }
    if !relay.ready.load(Ordering::SeqCst) {
        return untouched(json_response(StatusCode::SERVICE_UNAVAILABLE, &json!({ "error": "browse relay is starting", "code": "relay-starting" })));
    }
    if local
        && let Err(error) = crate::origins::validate_host_header(header(request, "host"), &relay.host, relay.port) {
            return untouched(json_response(StatusCode::FORBIDDEN, &json!({ "error": error })));
        }
    if path == crate::protocol::EXTENSION_ROUTE {
        return untouched(upgrade_extension(relay, peer, request));
    }
    if path == crate::protocol::FIREFOX_EXTENSION_ROUTE {
        return untouched(upgrade_firefox_extension(relay, peer, request));
    }
    let probing = header(request, "x-browse-install") == Some("probe") && relay.st().install_waiting_until.is_some_and(|until| Instant::now() < until);
    let compatibility = json!({ "extensionProtocol": { "min": MIN_EXTENSION_PROTOCOL_VERSION, "version": EXTENSION_PROTOCOL_VERSION }, "pairing": PAIRING_SCHEME });
    if let Err(error) = crate::origins::validate_fetch_site(header(request, "sec-fetch-site")) {
        let mut body = json!({ "error": error });
        if request.method() == hyper::Method::GET && path == "/version" {
            body["extensionProtocol"] = compatibility["extensionProtocol"].clone();
            body["pairing"] = compatibility["pairing"].clone();
            if probing {
                body["installWaiting"] = true.into();
            }
        }
        return untouched(json_response(StatusCode::FORBIDDEN, &body));
    }
    if path == "/pair" {
        return untouched(pair_page_response(&peer, request.method()));
    }
    if path == "/" || path == "/version" {
        let mut body = json!({
            "version": relay.version,
            "buildId": relay.build_id,
            "instanceId": relay.instance_id,
            "startedAt": relay.started_at,
            "pid": std::process::id(),
            // Every relay stops on POST /shutdown; clients before this field went away check it first.
            "managed": true,
            "shutdownProtocol": 2,
            "runtime": "rust",
        });
        body["extensionProtocol"] = compatibility["extensionProtocol"].clone();
        body["pairing"] = compatibility["pairing"].clone();
        if probing {
            body["installWaiting"] = true.into();
        }
        return untouched(json_response(StatusCode::OK, &body));
    }
    // A relay that is stopping for an update must not start new work: answer before the tool would wait on a browser
    // that is already going away. The client retries this (the request never ran) once a restarted relay answers.
    if relay.is_stopping() {
        return untouched(json_response(StatusCode::SERVICE_UNAVAILABLE, &json!({ "error": "browse relay is restarting; try again in a moment", "code": "relay-restarting" })));
    }
    if path == crate::in_app::IN_APP_ROUTE {
        return untouched(upgrade_in_app(relay, peer, request));
    }
    let mut authorized = bearer_token(request);
    // The TypeScript relay's /json/version handed connectOverCDP clients a WebSocket URL with the token in its query.
    if authorized.is_none() && path.starts_with("/devtools/") {
        authorized = url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes()).find(|(k, _)| k == LEGACY_TOKEN_PARAM).map(|(_, v)| v.into_owned());
    }
    if !secrets_equal(&relay.token, authorized.as_deref()) {
        return untouched(json_response(StatusCode::UNAUTHORIZED, &json!({ "error": "Missing or invalid browse relay token", "code": "unauthorized" })));
    }
    let method = request.method().clone();
    let waiting = header(request, "x-browse-install") == Some("waiting");
    let client_pid = header(request, "opencode-browser-client-pid").and_then(|v| v.parse::<u32>().ok()).filter(|p| *p > 0);
    let client = header(request, &browse_core::CLIENT_HEADER.to_ascii_lowercase()).map(str::to_string);
    let requested = header(request, &browse_core::TOOLS_HEADER.to_ascii_lowercase()).map(str::to_string);
    let call_key = header(request, &browse_core::CALL_HEADER.to_ascii_lowercase()).filter(|k| !k.is_empty() && k.len() <= 128).map(str::to_string);
    let session_id = header(request, &browse_core::SESSION_HEADER.to_ascii_lowercase())
        .filter(|s| browse_core::valid_session_id(s))
        .map(str::to_string);
    // The TypeScript client's HTTP client (Effect's) sends trace headers on every request; this build's never does.
    let typescript_client = header(request, "b3").is_some();
    // A route that reads the body takes it here, under the size limit; anything else is discarded before the answer
    // (route). Only POST carries one, and one announced over the limit is refused without reading a byte.
    let body = if method == hyper::Method::POST {
        if request.body().size_hint().lower() > MAX_BODY as u64 {
            return too_large();
        }
        match Limited::new(request.body_mut(), MAX_BODY).collect().await {
            Ok(collected) => collected.to_bytes(),
            Err(_) => return too_large(),
        }
    } else {
        Bytes::new()
    };
    let taken = if method == hyper::Method::POST { Body::Taken } else { Body::Untouched };
    let finish = |response: Response<Full<Bytes>>| Answer { response, body: taken };
    let parsed = || -> Result<Value, Box<Response<Full<Bytes>>>> {
        if body.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&body).map_err(|_| Box::new(json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Invalid JSON body", "code": "invalid-request" }))))
    };
    finish(match (method.as_str(), path.as_str()) {
        ("GET", "/tools") => {
            let specs: Vec<_> = relay
                .tools
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .map(|t| t.spec())
                .collect();
            let specs = crate::surface::labs(crate::surface::tools(client.as_deref(), requested.as_deref(), specs), |lab| relay.lab_on_anywhere(lab));
            json_response(StatusCode::OK, &serde_json::to_value(specs).unwrap_or_default())
        }
        ("GET", "/instructions") => json_response(StatusCode::OK, &json!({ "instructions": crate::surface::instructions(client.as_deref().unwrap_or_default(), requested.as_deref()) })),
        ("GET", "/skill") => json_response(StatusCode::OK, &json!({ "skill": crate::surface::skill(client.as_deref().unwrap_or_default(), requested.as_deref()) })),
        ("POST", "/tools/call") => {
            let request: ToolCallRequest = match parsed().map(serde_json::from_value) {
                Ok(Ok(request)) => request,
                Ok(Err(error)) => return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("Invalid tool call: {error}"), "code": "invalid-request" }))),
                Err(response) => return finish(*response),
            };
            match call_tool_for(&relay, request, client_pid, call_key, client, session_id).await {
                Ok(output) => json_response(StatusCode::OK, &serde_json::to_value(output).unwrap_or_default()),
                Err((status, message)) => json_response(status, &json!({ "error": message })),
            }
        }
        ("POST", "/tools/cancel") => {
            let Ok(body) = parsed() else { return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Invalid JSON body" }))) };
            let Some(key) = body["call"].as_str().filter(|k| !k.is_empty()) else {
                return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": "call is required", "code": "invalid-request" })));
            };
            let stopped = relay.cancel_call(key);
            rlog!("tool.cancel", stopped = stopped);
            json_response(StatusCode::OK, &json!({ "stopped": stopped }))
        }
        ("GET", "/events/handoff") => {
            let mut cursor: Option<(String, u64)> = None;
            let mut handoff_id: Option<String> = None;
            let mut tab: Option<i64> = None;
            let mut max_age_ms: Option<u64> = None;
            let mut wait_ms: u64 = 0;
            for (k, v) in url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes()) {
                match k.as_ref() {
                    "cursor" if !v.is_empty() => match crate::presentation::parse_handoff_cursor(&v) {
                        Some((instance, seq)) => cursor = Some((instance.to_string(), seq)),
                        None => return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("Invalid cursor: {v}"), "code": "invalid-request" }))),
                    },
                    "handoffId" if !v.is_empty() => handoff_id = Some(v.into_owned()),
                    "tab" if !v.is_empty() => match v.parse::<i64>() {
                        Ok(id) => tab = Some(id),
                        Err(_) => return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("Invalid tab: {v}"), "code": "invalid-request" }))),
                    },
                    "maxAgeMs" if !v.is_empty() => match v.parse::<u64>() {
                        Ok(ms) => max_age_ms = Some(ms),
                        Err(_) => return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("Invalid maxAgeMs: {v}"), "code": "invalid-request" }))),
                    },
                    "waitMs" if !v.is_empty() => match v.parse::<u64>() {
                        Ok(ms) => wait_ms = ms.min(25_000),
                        Err(_) => return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("Invalid waitMs: {v}"), "code": "invalid-request" }))),
                    },
                    _ => {}
                }
            }
            let cursor_ref = cursor.as_ref().map(|(inst, seq)| (inst.as_str(), *seq));
            let payload = CALLER
                .scope(
                    Caller::External { client, session: session_id },
                    relay.poll_handoff_events(cursor_ref, handoff_id.as_deref(), tab, max_age_ms, wait_ms),
                )
                .await;
            json_response(StatusCode::OK, &payload)
        }
        // An old MCP server checks the extension before each browser call, and this relay's answer doesn't decode there.
        ("GET", "/extension/status") if typescript_client => json_response(StatusCode::GONE, &json!({ "error": LEGACY_CLIENT })),
        ("GET", "/extension/status") => {
            if waiting {
                relay.st().install_waiting_until = Some(Instant::now() + Duration::from_secs(5));
            }
            let status = CALLER.sync_scope(Caller::External { client, session: session_id }, || {
                let mut status = relay.extension_status();
                status["targets"] = Value::Array(relay.tab_summaries());
                status
            });
            json_response(StatusCode::OK, &status)
        }
        ("POST", "/extension/revoke") => {
            let Ok(body) = parsed() else { return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Invalid JSON body" }))) };
            let Some(key) = body["key"].as_str() else { return finish(json_response(StatusCode::BAD_REQUEST, &json!({ "error": "key is required", "code": "invalid-request" }))) };
            let links: Vec<_> = relay.st().links.iter().filter(|l| l.key == key).cloned().collect();
            for link in &links {
                link.close(CLOSE_PAIRING_FAILED, "Pairing revoked: run `pair` and enter the code to pair again");
            }
            let dropped_ffext = crate::ffext::revoke(&relay, key).await;
            json_response(StatusCode::OK, &json!({ "dropped": !links.is_empty() || dropped_ffext }))
        }
        ("POST", "/extension/reload") => {
            let links: Vec<_> = relay.st().links.iter().filter(|l| l.connected()).cloned().collect();
            for link in &links {
                link.send_raw(&json!({ "id": 0, "method": "runtime.reload" }));
            }
            json_response(StatusCode::OK, &json!({ "reloaded": links.len() }))
        }
        // Direct protocol drivers: never MCP tools, only the token-holding CLI.
        ("POST", "/drivers/connect") => {
            let body = match parsed() {
                Ok(body) => body,
                Err(response) => return finish(*response),
            };
            let (status, value) = crate::drivers::connect(&relay, &body).await;
            json_response(status, &value)
        }
        ("POST", "/drivers/disconnect") => {
            let body = match parsed() {
                Ok(body) => body,
                Err(response) => return finish(*response),
            };
            let (status, value) = CALLER.scope(Caller::External { client, session: session_id }, crate::drivers::disconnect(&relay, &body)).await;
            json_response(status, &value)
        }
        // `browse show`: the user brings a tab waiting on them to the front. Never an MCP tool; only a tab with a
        // handoff waiting, so it gives an agent no way to take the user's focus.
        ("POST", "/tabs/show") => {
            let body = match parsed() {
                Ok(body) => body,
                Err(response) => return finish(*response),
            };
            CALLER
                .scope(Caller::External { client, session: session_id }, async {
                    let tab = match body.get("tab").filter(|value| !value.is_null()).map(browse_core::tab_argument) {
                        None => None,
                        Some(Ok(browse_core::TabArg::Id(tab))) => Some(tab),
                        Some(Ok(browse_core::TabArg::Chosen(name))) => match relay.resolve_chosen_tab(&name) {
                            Ok(tab) => Some(tab),
                            Err(error) => return json_response(StatusCode::NOT_FOUND, &json!({ "error": format!("{error:#}") })),
                        },
                        Some(Err(error)) => {
                            return json_response(StatusCode::BAD_REQUEST, &json!({ "error": format!("{error:#}"), "code": "invalid-request" }));
                        }
                    };
                    match relay.show_handoff_tab(tab).await {
                        Ok(shown) => json_response(StatusCode::OK, &shown),
                        Err((status, error)) => json_response(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), &json!({ "error": error })),
                    }
                })
                .await
        }
        ("POST", "/config") => {
            let body = match parsed() {
                Ok(body) => body,
                Err(response) => return finish(*response),
            };
            let preferred = match body.get("preferredBrowser") {
                Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                Some(_) => {
                    return finish(json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "preferredBrowser must be a string or null", "code": "invalid-request" }),
                    ));
                }
                None => {
                    return finish(json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "preferredBrowser is required", "code": "invalid-request" }),
                    ));
                }
            };
            match relay.set_preferred_browser(preferred) {
                Ok(saved) => json_response(StatusCode::OK, &json!({ "preferredBrowser": saved })),
                Err(error) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": format!("couldn't save relay config: {error}") })),
            }
        }
        ("POST", "/shutdown") => {
            relay.stop();
            json_response(StatusCode::OK, &json!({ "stopping": true }))
        }
        // An error envelope without a code, which the TypeScript client (cli/src/relay/client.ts) passes on as the
        // tool's error text as is.
        (_, path) if legacy_route(path) => json_response(StatusCode::GONE, &json!({ "error": LEGACY_CLIENT })),
        _ => json_response(StatusCode::NOT_FOUND, &json!({ "error": "Not found", "code": "not-found" })),
    })
}

/// What a client of the TypeScript browse (0.0.17 and earlier) gets from this relay: an MCP server OpenCode started
/// before the update keeps running the old build until it is restarted.
pub const LEGACY_CLIENT: &str = "browse was updated to a new version, but this browse MCP server is the old one still running, so it can't use the browser until it restarts. If you are running in OpenCode, reconnect it yourself and retry: run `opencode api post /api/experimental/mcp/browse/disconnect`, then `opencode api post /api/experimental/mcp/browse/connect`, from this project's directory (use opencode-browser instead of browse if that is the server's name in the config); if that fails, tell the user to restart OpenCode. In any other app, tell the user browse was updated and how to restart it there: in Claude Code, run /mcp, pick browse and choose Reconnect; in Codex, quit and start codex again (it starts MCP servers with each session); in Cursor, turn browse off and on under Settings > MCP; anywhere else, restart the browse MCP server or the app. The new version's tools replace these after the restart.";

const LEGACY_TOKEN_PARAM: &str = "opencodeBrowserToken";

/// The TypeScript relay's HTTP API (cli/src/http-api.ts) and its CDP WebSocket (/devtools/browser/<id>), which this
/// relay doesn't serve.
fn legacy_route(path: &str) -> bool {
    ["/v1/", "/cli/", "/network/", "/recording/", "/auth/", "/devtools/", "/json/"].iter().any(|prefix| path.starts_with(prefix))
        || matches!(path, "/json" | "/tabs/cleanup" | "/settings")
}

fn upgrade_extension(relay: Arc<Relay>, peer: SocketAddr, request: &mut Request<Incoming>) -> Response<Full<Bytes>> {
    let origin = header(request, "origin").map(str::to_string);
    if let Err(error) = crate::origins::validate_extension_origin(origin.as_deref(), &relay.origins) {
        rlog!("extension.rejected", reason = error, origin = origin);
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": error }));
    }
    finish_ws_upgrade(relay, peer, request, origin, crate::handshake::Route::Chromium)
}

fn bearer_token(request: &Request<Incoming>) -> Option<String> {
    header(request, "authorization")
        .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
        .map(str::trim)
        .map(str::to_string)
}

fn upgrade_in_app(relay: Arc<Relay>, peer: SocketAddr, request: &mut Request<Incoming>) -> Response<Full<Bytes>> {
    if !crate::origins::is_local_peer(&peer) {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "In-app driver connections must be local" }));
    }
    if request.method() != hyper::Method::GET {
        return json_response(StatusCode::METHOD_NOT_ALLOWED, &json!({ "error": "Method not allowed" }));
    }
    // Check header presence directly so non-UTF-8 / non-ASCII Origin values are also rejected.
    if request.headers().contains_key("origin") {
        let error = crate::origins::validate_in_app_origin(Some("")).unwrap_err();
        rlog!("in_app.rejected", reason = error, origin = header(request, "origin").map(str::to_string));
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": error }));
    }
    let authorized = bearer_token(request);
    if !secrets_equal(&relay.token, authorized.as_deref()) {
        return json_response(StatusCode::UNAUTHORIZED, &json!({ "error": "Missing or invalid browse relay token", "code": "unauthorized" }));
    }
    let websocket = header(request, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let Some(key) = header(request, "sec-websocket-key").filter(|_| websocket).map(|k| derive_accept_key(k.as_bytes())) else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Expected a WebSocket upgrade" }));
    };
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
        let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(config)).await;
        crate::in_app::run(relay, ws).await;
    });
    ws_upgrade_response(&key)
}

fn ws_upgrade_response(accept_key: &str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert("connection", HeaderValue::from_static("Upgrade"));
    headers.insert("sec-websocket-accept", HeaderValue::from_str(accept_key).expect("base64 is a valid header"));
    response
}

fn upgrade_firefox_extension(relay: Arc<Relay>, peer: SocketAddr, request: &mut Request<Incoming>) -> Response<Full<Bytes>> {
    if !crate::origins::is_local_peer(&peer) {
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": "Firefox extension connections must be local" }));
    }
    let origin = header(request, "origin").map(str::to_string);
    if let Err(error) = crate::origins::validate_firefox_extension_origin(origin.as_deref()) {
        rlog!("extension.rejected", reason = error, origin = origin);
        return json_response(StatusCode::FORBIDDEN, &json!({ "error": error }));
    }
    finish_ws_upgrade(relay, peer, request, origin, crate::handshake::Route::FirefoxWebExt)
}

fn finish_ws_upgrade(
    relay: Arc<Relay>,
    peer: SocketAddr,
    request: &mut Request<Incoming>,
    origin: Option<String>,
    route: crate::handshake::Route,
) -> Response<Full<Bytes>> {
    let websocket = header(request, "upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let Some(key) = header(request, "sec-websocket-key").filter(|_| websocket).map(|k| derive_accept_key(k.as_bytes())) else {
        return json_response(StatusCode::BAD_REQUEST, &json!({ "error": "Expected a WebSocket upgrade" }));
    };
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
        let ws = WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Server, Some(config)).await;
        crate::handshake::run(relay, ws, peer, origin, route).await;
    });
    ws_upgrade_response(&key)
}

tokio::task_local! {
    /// The relay running the call, for the relay's own tools.
    pub static RELAY: Arc<Relay>;
    /// The running call's id: the tabs it uses are noted under it, and it never stops itself.
    pub static CALL: u64;
    /// The running call's tool name.
    pub static TOOL: String;
    /// The process that made the running call (OpenCode-Browser-Client-Pid).
    pub static CLIENT: Option<u32>;
    /// Explicit caller identity for the running task. Unset defaults to an unauthenticated external
    /// caller (fail closed — never `Caller::Internal`).
    pub(crate) static CALLER: Caller;
}

/// Identity of the task touching relay/driver state. Unset always resolves to `External { None, None }`
/// unless the task was explicitly spawned under [`browse_core::run_internal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    /// Explicit relay-internal work (idle reaper, shutdown, teardown, orphan cleanup, handoff card,
    /// allowlist remediation, popup adoption, or harness background tasks).
    Internal,
    /// An incoming HTTP/MCP request or tool call.
    External { client: Option<String>, session: Option<String> },
}

/// Runs `fut` with an explicit [`Caller::Internal`] scope.
pub(crate) async fn as_internal<F: std::future::Future>(fut: F) -> F::Output {
    CALLER.scope(Caller::Internal, fut).await
}

/// The current task's caller identity (fail closed when unset).
pub(crate) fn caller() -> Caller {
    if let Ok(caller) = CALLER.try_with(Clone::clone) {
        return caller;
    }
    if browse_core::is_internal_task() {
        return Caller::Internal;
    }
    Caller::External { client: None, session: None }
}

/// Whether the current task was explicitly scoped as relay/harness-internal.
pub(crate) fn caller_is_internal() -> bool {
    matches!(caller(), Caller::Internal)
}

/// The validated OpenCode session ID for the running request or tool call, if any (only for OpenCode callers).
pub(crate) fn caller_session_id() -> Option<String> {
    match caller() {
        Caller::External { client: Some(client), session: Some(session) }
            if crate::surface::is_opencode(&client) && browse_core::valid_session_id(&session) =>
        {
            Some(session)
        }
        _ => None,
    }
}

/// Runs one tool call. The tabs it uses (named in its arguments, or opened by it) count as busy until it ends, and
/// their news comes back as warnings.
pub async fn call_tool(relay: &Arc<Relay>, request: ToolCallRequest, client_pid: Option<u32>) -> Result<ToolOutput, (StatusCode, String)> {
    call_tool_keyed(relay, request, client_pid, None).await
}

/// Rewrites `tab` (and every entry of `tabs`) from a caller-chosen id like `work-mail` to the relay's numeric id, and
/// says which chosen id `tab` named. A numeric id sent as a string (some MCP clients do that) becomes the number.
/// Arguments every tool shares pass through here once.
async fn resolve_tab_arguments(relay: &Arc<Relay>, arguments: &mut Value, allow_away: bool) -> Result<Option<String>, String> {
    let Some(map) = arguments.as_object_mut() else { return Ok(None) };
    let mut chosen = None;
    if let Some(value) = map.get_mut("tab").filter(|value| !value.is_null()) {
        match browse_core::tab_argument(value).map_err(|error| format!("{error:#}"))? {
            browse_core::TabArg::Id(tab) => *value = json!(tab),
            browse_core::TabArg::Chosen(name) => {
                let tab = if allow_away {
                    relay.resolve_chosen_tab_including_away(&name)
                } else {
                    relay.await_chosen_tab(&name).await;
                    relay.resolve_chosen_tab(&name)
                }
                .map_err(|error| format!("{error:#}"))?;
                *value = json!(tab);
                chosen = Some(name);
            }
        }
    }
    if let Some(Value::Array(list)) = map.get_mut("tabs") {
        for value in list.iter_mut().filter(|value| !value.is_null()) {
            match browse_core::tab_argument(value).map_err(|error| format!("{error:#}"))? {
                browse_core::TabArg::Id(tab) => *value = json!(tab),
                browse_core::TabArg::Chosen(name) => {
                    relay.await_chosen_tab(&name).await;
                    let tab = relay.resolve_chosen_tab(&name).map_err(|error| format!("{error:#}"))?;
                    *value = json!(tab);
                }
            }
        }
    }
    Ok(chosen)
}

/// [call_tool], with the caller's key for the call (CALL_HEADER) so POST /tools/cancel can stop it.
pub async fn call_tool_keyed(relay: &Arc<Relay>, request: ToolCallRequest, client_pid: Option<u32>, key: Option<String>) -> Result<ToolOutput, (StatusCode, String)> {
    call_tool_for(relay, request, client_pid, key, None, None).await
}

/// [call_tool_keyed], with the MCP client's name (CLIENT_HEADER) and optional OpenCode session ID (SESSION_HEADER).
pub(crate) async fn call_tool_for(
    relay: &Arc<Relay>,
    request: ToolCallRequest,
    client_pid: Option<u32>,
    key: Option<String>,
    client_name: Option<String>,
    session_id: Option<String>,
) -> Result<ToolOutput, (StatusCode, String)> {
    let tool = relay.tools.read().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().find(|t| t.spec().name == request.name).cloned();
    let Some(tool) = tool else { return Err((StatusCode::NOT_FOUND, format!("Unknown tool: {}", request.name))) };
    relay.note_activity();
    let context = ToolContext { browser: Arc::new(RelayBrowser(relay.clone())), file_roots: relay.file_roots.clone() };
    let id = relay.next_call.fetch_add(1, Ordering::SeqCst);
    let mut arguments = if request.arguments.is_null() { json!({}) } else { request.arguments };
    // Wrong types and values fail before the tool runs; arguments the tool doesn't take are named if the call fails.
    let spec = tool.spec();
    let declares_output = spec.output_schema.is_some();
    let ignored = match crate::validate::arguments(spec, &arguments, |lab| relay.lab_on_anywhere(lab)) {
        Ok(note) => note,
        Err(message) => return Ok(ToolOutput::error(message)),
    };
    enum CallOutcome {
        Early(ToolOutput),
        Ran(anyhow::Result<ToolOutput>),
    }
    // `handoff` and `demonstrate` wait on the user, not the page: they still respect a call already running in the
    // tab, then let later calls on the same chosen id proceed (matching numeric-id tabs and MCP ordering).
    let cancels_handoff = browse_core::is_handoff_cancel(&request.name, &arguments);
    let waits_on_user = matches!(request.name.as_str(), "handoff" | "demonstrate") && !cancels_handoff;
    let initial_tab = arguments.get("tab").and_then(Value::as_i64);
    let name = request.name.clone();
    let started = Instant::now();
    relay.inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id, InFlight { tool: name.clone(), tab: initial_tab, since: started });
    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
    let task_relay = relay.clone();
    let task_name = name.clone();
    // Resolve chosen ids inside the registered task so POST /tools/cancel and client disconnects interrupt any
    // reconnect wait, while keeping the chosen-id reservation atomic under the state lock afterward.
    let caller = Caller::External { client: client_name, session: session_id };
    let task = tokio::spawn(RELAY.scope(relay.clone(), CALL.scope(id, TOOL.scope(name.clone(), CLIENT.scope(client_pid, CALLER.scope(caller, async move {
        let Ok(()) = start_rx.await else {
            return CallOutcome::Ran(Err(anyhow::anyhow!("call cancelled before start")));
        };
        // `tab` takes a numeric id or a chosen id (`work-mail`); tools below this line see the numeric one.
        let chosen = match resolve_tab_arguments(&task_relay, &mut arguments, cancels_handoff).await {
            Ok(chosen) => chosen,
            Err(message) => return CallOutcome::Early(ToolOutput::error(message)),
        };
        if let Some(tab) = arguments.get("tab").and_then(Value::as_i64) {
            let hidden = {
                let st = task_relay.st();
                st.tabs.get(&tab).is_some_and(|t| !t.visible_to_caller())
                    || st.tabs.gone_tab(tab).is_some_and(|g| !st.scope_visible_to_caller(&g.scope))
            };
            if hidden && let Err(error) = task_relay.usable_tab(tab) {
                return CallOutcome::Early(ToolOutput::error(format!("{error:#}")));
            }
        }
        // `dialog` never waits or holds the tab: the dialog it answers can be what keeps the running call from finishing.
        if let Some(chosen) = chosen.as_ref().filter(|_| task_name != "dialog") {
            let tab = arguments["tab"].as_i64().unwrap_or_default();
            // A second call on a chosen-id tab gets a clear error instead of interleaving with the one running there.
            // A capture, recording, or call waiting on the user doesn't refuse ordinary calls by the chosen id, while
            // a second user wait is refused so it cannot replace the active handoff or demonstration.
            let reserved = {
                let mut st = task_relay.st();
                if st.calls.stopped.contains_key(&id) || !st.calls.running.contains_key(&id) {
                    Err(st.calls.stopped.get(&id).cloned().unwrap_or_else(|| "The call was stopped.".into()))
                } else if st.tab_chosen_busy(tab)
                    || st.tabs.chosen_reserved(chosen)
                    || (waits_on_user && st.tab_user_wait_busy(tab))
                {
                    Err(format!("{chosen} is busy: another call is running in that tab. Wait for it to finish, then try again."))
                } else {
                    if waits_on_user {
                        st.calls.user_waits.insert(id, tab);
                    } else {
                        st.calls.chosen.insert(id, tab);
                    }
                    Ok(())
                }
            };
            if let Err(message) = reserved {
                return CallOutcome::Early(ToolOutput::error(message));
            }
        } else if waits_on_user
            && let Some(tab) = arguments.get("tab").and_then(Value::as_i64)
        {
            // Numeric-id user waits may still replace each other, but record the slot from admission so a concurrent
            // chosen-id user wait will not clobber one (including during `demonstrate` setup).
            let mut st = task_relay.st();
            if st.calls.stopped.contains_key(&id) || !st.calls.running.contains_key(&id) {
                let message = st.calls.stopped.get(&id).cloned().unwrap_or_else(|| "The call was stopped.".into());
                return CallOutcome::Early(ToolOutput::error(message));
            }
            st.calls.user_waits.insert(id, tab);
        }
        let resolved_tab = arguments.get("tab").and_then(Value::as_i64);
        if resolved_tab != initial_tab
            && let Some(entry) = task_relay.inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_mut(&id)
        {
            entry.tab = resolved_tab;
        }
        CallOutcome::Ran(tool.call(context, arguments).await)
    }))))));
    let abort = task.abort_handle();
    relay.call_started(id, abort.clone(), client_pid, key, !waits_on_user);
    let _ = start_tx.send(());

    /// If Hyper drops this route future (e.g. client TCP disconnect) before the tool completes, abort the spawned tool
    /// task immediately and release its call/inflight entries instead of waiting for `sweep_clients`.
    struct CallAbortGuard {
        relay: Arc<Relay>,
        id: u64,
        abort: tokio::task::AbortHandle,
        armed: bool,
    }
    impl Drop for CallAbortGuard {
        fn drop(&mut self) {
            if self.armed {
                self.abort.abort();
                self.relay.st().calls.stopped.remove(&self.id);
                let _ = self.relay.call_finished(self.id);
                self.relay.inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.id);
            }
        }
    }
    let mut call_guard = CallAbortGuard { relay: relay.clone(), id, abort, armed: true };
    let outcome = task.await;
    call_guard.armed = false;
    let stopped = relay.st().calls.stopped.remove(&id);
    let used = relay.call_finished(id);
    let tab = relay.inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&id).and_then(|entry| entry.tab).or(initial_tab);
    let ms = started.elapsed().as_millis() as u64;
    let cancelled = matches!(&outcome, Err(join) if join.is_cancelled());
    let mut output = match outcome {
        Ok(CallOutcome::Early(output)) => {
            if let Some(reason) = stopped {
                rlog!("tool.stopped", tool = name.clone(), tabId = tab, ms = ms, reason = Some(reason.clone()));
                return Ok(ToolOutput::error(reason));
            }
            return Ok(output);
        }
        Ok(CallOutcome::Ran(Ok(output))) => output,
        Ok(CallOutcome::Ran(Err(error))) => ToolOutput::error(format!("{error:#}")),
        Err(_) if cancelled => {
            rlog!("tool.stopped", tool = name.clone(), tabId = tab, ms = ms, reason = stopped.clone());
            ToolOutput::error(stopped.unwrap_or_else(|| "The call was stopped.".into()))
        }
        Err(join) => {
            rlog!("tool.panicked", tool = name.clone(), tabId = tab, ms = ms, error = join.to_string());
            ToolOutput::error(format!("The tool failed: {join}"))
        }
    };
    if output.is_error {
        let text: String = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join(" ");
        // A handoff the user didn't finish (timeout, closed, cancelled) is an outcome, not a failure.
        let outcome = matches!(name.as_str(), "handoff" | "demonstrate")
            .then(|| serde_json::from_str::<Value>(&text).ok())
            .flatten()
            .and_then(|v| v["outcome"].as_str().map(str::to_string));
        match outcome {
            Some(outcome) => rlog!("tool.outcome", tool = name.clone(), tabId = tab, ms = ms, outcome = outcome),
            None => {
                rlog!("tool.error", tool = name.clone(), tabId = tab, ms = ms, error = text.chars().take(500).collect::<String>());
                // The call failed: an argument it ignored is often the one it needed under another name.
                if let Some(note) = ignored.filter(|_| !cancelled) {
                    match output.content.iter_mut().rev().find_map(|c| if let Content::Text { text } = c { Some(text) } else { None }) {
                        // A stale-ref error can end with a fresh snapshot. Keep the hint in its own paragraph.
                        Some(text) => text.push_str(&format!("\n\n{note}")),
                        None => output.content.push(Content::Text { text: note }),
                    }
                }
            }
        }
    } else if ms >= 20_000 {
        rlog!("tool.slow", tool = name.clone(), tabId = tab, ms = ms);
    }
    let size: usize = output
        .content
        .iter()
        .map(|c| match c {
            Content::Text { text } => text.len(),
            Content::Image { data, .. } => data.len(),
        })
        .sum();
    if size >= LARGE_OUTPUT {
        release_memory_soon();
    }
    let warnings: Vec<String> = {
        let mut st = relay.st();
        let mut warnings = Vec::new();
        for tab in &used {
            if let Some(entry) = st.tabs.get_mut(tab) {
                warnings.append(&mut entry.warnings);
            }
        }
        warnings
    };
    for warning in &warnings {
        rlog!("tool.warning", tool = name.clone(), tabId = tab, warning = warning.chars().take(500).collect::<String>());
    }
    if declares_output {
        structure(&mut output);
    }
    add_warnings(&mut output, warnings);
    Ok(output)
}

/// A tool with an outputSchema returns its JSON object as structured content too: clients that read it (OpenCode's
/// Code Mode) get the object itself instead of text, which a warning appended after it would make unparseable.
fn structure(output: &mut ToolOutput) {
    if output.is_error || output.structured_content.is_some() {
        return;
    }
    let Some(Content::Text { text }) = output.content.first() else { return };
    if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(text) {
        output.structured_content = Some(value);
    }
}

/// Warnings go after the output as text, and into its structured content when it has some: clients that read that
/// would never see the text.
fn add_warnings(output: &mut ToolOutput, warnings: Vec<String>) {
    if warnings.is_empty() {
        return;
    }
    if let Some(Value::Object(structured)) = output.structured_content.as_mut() {
        structured.insert("warnings".into(), json!(warnings));
    }
    output.content.extend(warnings.into_iter().map(|warning| Content::Text { text: format!("Warning: {warning}") }));
}

/// An output this big (a large eval result, a full-page screenshot) leaves freed memory worth handing back.
const LARGE_OUTPUT: usize = 1024 * 1024;

/// Returns freed memory to the OS shortly, once at a time.
fn release_memory_soon() {
    static RELEASING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if RELEASING.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        // After the response is written and its buffers are gone.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = tokio::task::spawn_blocking(crate::host::release_memory).await;
        RELEASING.store(false, Ordering::SeqCst);
    });
}

/// Calls and handoffs whose own process exited are stopped; every other client's carry on.
pub(crate) async fn sweep_clients(relay: &Arc<Relay>) {
    let dead: Vec<u32> = {
        let mut st = relay.st();
        let mut alive = HashMap::new();
        let mut alive = |pid: u32| *alive.entry(pid).or_insert_with(|| browse_core::sys::process_alive(pid));
        let mut dead: Vec<u32> = st.calls.running.values().filter_map(|c| c.pid).chain(st.tabs.handoffs().filter_map(|h| h.pid)).filter(|pid| !alive(*pid)).collect();
        dead.sort();
        dead.dedup();
        st.calls.clients.retain(|pid| alive(*pid));
        dead
    };
    for pid in dead {
        let message = format!("The client that called this (process {pid}) exited, so it was stopped.");
        let stopped = relay.stop_calls_where(&message, |call| call.pid == Some(pid));
        rlog!("client.gone", pid = pid, calls = stopped);
        relay.finish_client_handoffs(pid);
    }
}

/// The shortest idle time the extension's idleMinutes setting offers: no extension tab is reaped sooner. Keep in
/// step with the options page's list (10 min, 30 min, 1 hour, never; src/status/settings.tsx).
const SHORTEST_IDLE_SETTING: Duration = Duration::from_secs(10 * 60);

/// How long a lent extension tab may stay idle: the browser's pushed `idleMinutes` setting (None for never),
/// falling back to `settings.get` only for older extensions that don't push it in their `settings` event. A browser
/// too old for `settings.get` gets `fallback`; one that isn't connected gets None.
async fn extension_idle_ttl(relay: &Arc<Relay>, link_key: &str, fallback: Option<Duration>) -> Option<Duration> {
    let link = relay.st().link(link_key).filter(|l| l.connected())?;
    if let Some(ttl) = link.idle_ttl() {
        return ttl;
    }
    match relay.ext_link(&link, "settings.get", Value::Null).await {
        Ok(answer) => crate::settings::from_extension(&answer).ok().and_then(|s| crate::settings::idle_ttl(&s)),
        Err(error) if error.to_string().contains("Invalid extension command") => fallback,
        Err(_) => None,
    }
}

/// Tabs the relay itself owns idle cleanup for: directly driven tabs close or release past `direct_ttl`
/// (OPENCODE_BROWSER_IDLE_TAB_TTL_MS, None for never), and lent extension tabs detach back to the user past their
/// browser's `idleMinutes` setting. Agent-opened extension tabs are closed by the extension's own `TabCleanup` alarm,
/// which sees active/audible/pinned/ungrouped state in Chrome.
pub(crate) async fn reap_idle(relay: &Arc<Relay>, direct_ttl: Option<Duration>) {
    let shortest = direct_ttl.map_or(SHORTEST_IDLE_SETTING, |ttl| ttl.min(SHORTEST_IDLE_SETTING));
    let mut ttls: HashMap<String, Option<Duration>> = HashMap::new();
    let mut idle = Vec::new();
    for candidate in relay.idle_candidates().into_iter().filter(|c| c.idle >= shortest) {
        let ttl = if candidate.direct {
            direct_ttl
        } else if let Some(ttl) = ttls.get(&candidate.link_key) {
            *ttl
        } else {
            let ttl = extension_idle_ttl(relay, &candidate.link_key, direct_ttl).await;
            ttls.insert(candidate.link_key.clone(), ttl);
            ttl
        };
        if ttl.is_some_and(|ttl| candidate.idle >= ttl) {
            idle.push((candidate.tab, candidate.owner, candidate.direct));
        }
    }
    for (tab, owner, direct) in idle {
        rlog!("tab.reaped", tabId = tab, owner = owner.name());
        if direct {
            let _ = as_internal(relay.close_or_release_why(tab, "idle")).await;
        } else {
            let _ = relay.detach_tab(tab, "idle").await;
        }
    }
}

/// Keepalive pings, idle tabs and calls whose client exited.
async fn housekeeping(relay: Arc<Relay>) {
    let keepalive = std::env::var("OPENCODE_BROWSER_KEEPALIVE_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(20_000);
    let started = Instant::now();
    let (mut last_ping, mut last_reap, mut last_orphans, mut last_memory) = (started, started, started, started);
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        interval.tick().await;
        let now = Instant::now();
        if keepalive > 0 && now - last_ping >= Duration::from_millis(keepalive) {
            last_ping = now;
            let pairings = crate::pairing::read_browser_pairings(&relay.paths);
            let legacy = crate::pairing::legacy_pairing_code(&relay.paths).is_some();
            let revoked: Vec<_> = relay.st().links.iter().filter(|l| !legacy && !pairings.contains_key(&l.key)).cloned().collect();
            for link in revoked {
                rlog!("extension.revoked", browser = link.id.clone());
                link.close(CLOSE_PAIRING_FAILED, "Pairing revoked: run `pair` and enter the code to pair again");
            }
            crate::ffext::drop_revoked(&relay, &pairings).await;
            let links: Vec<_> = relay.st().links.iter().filter(|l| (l.connected() || l.unresponsive()) && !l.ping_pending()).cloned().collect();
            for link in links {
                let relay = relay.clone();
                tokio::spawn(async move {
                    if link.call("ping", Value::Null, None).await.is_err() && link.unresponsive() {
                        let tabs: std::collections::HashSet<i64> = relay.st().tabs.values().filter(|t| t.link_key() == link.key).map(|t| t.id()).collect();
                        relay.stop_calls_where(crate::protocol::BROWSER_UNRESPONSIVE, |call| call.tabs.iter().any(|tab| tabs.contains(tab)));
                    }
                });
            }
        }
        if now - last_reap >= Duration::from_secs(60) {
            last_reap = now;
            reap_idle(&relay, relay.idle_tab_ttl).await;
        }
        if now - last_orphans >= Duration::from_secs(5) {
            last_orphans = now;
            sweep_clients(&relay).await;
        }
        if now - last_memory >= Duration::from_secs(60) {
            last_memory = now;
            release_memory_soon();
            if let Some(bytes) = crate::host::resident_bytes().filter(|b| *b >= 256 * 1024 * 1024) {
                let tabs = relay.st().tabs.active_count();
                rlog!("relay.memory", rssMb = bytes / (1024 * 1024), tabs = tabs);
            }
        }
    }
}

#[cfg(test)]
mod warning_tests {
    use super::*;

    #[test]
    fn json_objects_become_structured_content() {
        let mut object = ToolOutput::text("{\"tab\": 3, \"url\": \"https://example.com/\"}");
        structure(&mut object);
        assert_eq!(object.structured_content, Some(json!({ "tab": 3, "url": "https://example.com/" })));
        add_warnings(&mut object, vec!["went elsewhere".into()]);
        assert_eq!(object.structured_content.as_ref().unwrap()["warnings"], json!(["went elsewhere"]));
        for text in ["- button \"Go\" [ref=e1]", "[1, 2]", "\"x\""] {
            let mut other = ToolOutput::text(text);
            structure(&mut other);
            assert!(other.structured_content.is_none(), "{text}");
        }
        let mut failed = ToolOutput::error("{\"outcome\": \"timeout\"}");
        structure(&mut failed);
        assert!(failed.structured_content.is_none());
        let mut kept = ToolOutput { structured_content: Some(json!({ "value": 1 })), ..ToolOutput::text("1") };
        structure(&mut kept);
        assert_eq!(kept.structured_content, Some(json!({ "value": 1 })));
    }

    #[test]
    fn warnings_reach_text_and_structured_content() {
        let mut plain = ToolOutput::text("{}");
        add_warnings(&mut plain, vec!["went elsewhere".into()]);
        assert!(matches!(&plain.content[1], Content::Text { text } if text == "Warning: went elsewhere"));
        assert!(plain.structured_content.is_none());

        let mut structured = ToolOutput { structured_content: Some(json!({ "value": 1 })), ..ToolOutput::text("1") };
        add_warnings(&mut structured, vec!["went elsewhere".into()]);
        assert_eq!(structured.structured_content, Some(json!({ "value": 1, "warnings": ["went elsewhere"] })));
        assert_eq!(structured.content.len(), 2);

        let mut quiet = ToolOutput { structured_content: Some(json!({ "value": 1 })), ..ToolOutput::text("1") };
        add_warnings(&mut quiet, Vec::new());
        assert_eq!(quiet.structured_content, Some(json!({ "value": 1 })));
    }
}
