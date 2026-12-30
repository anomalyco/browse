//! A throwaway headless Firefox (own profile, random port) driven through `BiDiBrowserDriver`, a fake `Browser` with
//! one tab, and a tiny HTTP server for multi-origin pages. Skipped when no Firefox is found (unless
//! BROWSE_TEST_FIREFOX names one).

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use browse_bidi::BiDiBrowserDriver;
use browse_core::{BrowserDriver, Content, TabDriver, TabOptions, TabState, TargetId, Tool, ToolContext, ToolOutput};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// At most this many Firefox instances run at once (two on Windows, where three concurrent
/// multi-process instances contend on 4-vCPU runners and stall past 10 s timeouts).
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(if cfg!(windows) { 2 } else { 3 });

pub fn firefox_binary() -> Option<PathBuf> {
    browse_core::testing::firefox_binary()
}

fn unique() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u64;
    nanos ^ (NEXT.fetch_add(1, Ordering::Relaxed) << 32)
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!("browse-bidi-{name}-{}-{:x}", std::process::id(), unique()));
        std::fs::create_dir_all(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        TempDir(std::fs::canonicalize(&path).unwrap())
    }
}

/// `path` without the verbatim prefix `std::fs::canonicalize` gives on Windows: `\\?\C:\x` is `C:\x` and
/// `\\?\UNC\server\share` is `\\server\share`. Other verbatim forms (`\\?\Volume{..}`) have no plain spelling.
fn profile_arg(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let Some(text) = path.to_str() else { return path.to_path_buf() };
        let Some(rest) = text.strip_prefix(r"\\?\") else { return path.to_path_buf() };
        let bytes = rest.as_bytes();
        if bytes.len() > 4 && bytes[..3].eq_ignore_ascii_case(b"UNC") && matches!(bytes[3], b'\\' | b'/') {
            return PathBuf::from(format!(r"\\{}", &rest[4..]));
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes.get(2), None | Some(b'\\' | b'/')) {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const STDERR_TAIL_LINES: usize = 40;
const STDERR_LINE_LIMIT: usize = 512;

fn push_stderr(tail: &Mutex<VecDeque<String>>, mut line: String) {
    if line.len() > STDERR_LINE_LIMIT
        && let Some((end, _)) = line.char_indices().nth(STDERR_LINE_LIMIT)
    {
        line.truncate(end);
        line.push_str("...");
        line.shrink_to_fit();
    }
    let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
    if tail.len() == STDERR_TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(line);
}

fn format_stderr(tail: &Mutex<VecDeque<String>>) -> String {
    let tail = tail.lock().unwrap_or_else(|e| e.into_inner());
    if tail.is_empty() {
        return "<empty>".to_string();
    }
    tail.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
}

pub struct Firefox {
    child: tokio::process::Child,
    pub ws: String,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stderr_printed: bool,
    _profile: TempDir,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for Firefox {
    fn drop(&mut self) {
        let panic_status = (std::thread::panicking() && !self.stderr_printed).then(|| self.child.try_wait());
        let _ = self.child.start_kill();
        if let Some(status) = panic_status {
            use std::io::Write as _;
            let stderr = format_stderr(&self.stderr);
            let _ = writeln!(std::io::stderr().lock(), "Firefox ({}) status on panic: {status:?}\nstderr tail:\n{stderr}", self.ws);
        }
    }
}

const PREFS: &str = r#"user_pref("app.update.disabledForTesting", true);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("browser.tabs.warnOnClose", false);
"#;

impl Firefox {
    /// Waits for Firefox to exit by itself; whether it did within `limit`.
    pub async fn exited_within(&mut self, limit: Duration) -> bool {
        tokio::time::timeout(limit, self.child.wait()).await.is_ok()
    }

    /// Kills Firefox and waits for it to exit before its profile and slot are dropped.
    pub async fn stop(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.kill()).await;
    }
}

/// Launches a headless Firefox; None when there is none (a panic when BROWSE_TEST_FIREFOX names a broken one).
pub async fn launch() -> Option<Firefox> {
    launch_with_prefs("").await
}

/// `launch` with extra prefs.js lines in the profile (as `browse firefox` writes to a real profile).
pub async fn launch_with_prefs(extra: &str) -> Option<Firefox> {
    let required = browse_core::testing::browser_required("BROWSE_TEST_FIREFOX");
    let Some(binary) = firefox_binary() else {
        assert!(!required, "no Firefox found (set BROWSE_TEST_FIREFOX)");
        return None;
    };
    let slot = SLOTS.acquire().await.unwrap();
    let profile = TempDir::new("profile");
    std::fs::write(profile.0.join("user.js"), PREFS).unwrap();
    if !extra.is_empty() {
        std::fs::write(profile.0.join("prefs.js"), extra).unwrap();
    }
    let spawned = tokio::process::Command::new(&binary)
        .args(["--headless", "--no-remote", "--profile"])
        .arg(profile_arg(&profile.0))
        .args(["--remote-debugging-port", "0", "about:blank"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) if required => panic!("Firefox at {} did not start: {error}", binary.display()),
        Err(_) => return None,
    };
    let stderr = child.stderr.take().expect("piped stderr");
    let mut lines = BufReader::new(stderr).lines();
    let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
    let server_file = profile.0.join("WebDriverBiDiServer.json");
    let ws = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        let url = line.split("WebDriver BiDi listening on ").nth(1).map(|u| u.trim().to_string());
                        push_stderr(&stderr_tail, line);
                        if let Some(url) = url {
                            return Some(url);
                        }
                    }
                    _ => return None,
                },
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if let Ok(text) = std::fs::read_to_string(&server_file)
                        && let Ok(server) = serde_json::from_str::<Value>(&text)
                        && let (Some(host), Some(port)) = (server["ws_host"].as_str(), server["ws_port"].as_u64())
                    {
                        return Some(format!("ws://{host}:{port}"));
                    }
                }
            }
        }
    })
    .await
    .ok()
    .flatten();
    let Some(ws) = ws else {
        if required {
            let status = child.try_wait();
            let stderr = format_stderr(&stderr_tail);
            panic!(
                "Firefox at {} never opened its WebDriver BiDi port (status: {status:?})\nstderr tail:\n{stderr}",
                binary.display(),
            );
        }
        return None;
    };
    let drain_tail = stderr_tail.clone();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            push_stderr(&drain_tail, line);
        }
    });
    Some(Firefox { child, ws, stderr: stderr_tail, stderr_printed: false, _profile: profile, _slot: slot })
}



pub struct Harness {
    pub server: Server,
    pub files: TempDir,
    pub ctx: ToolContext,
    pub tools: Vec<Arc<dyn Tool>>,
    pub tab: Arc<dyn TabDriver>,
    pub target: TargetId,
    pub state: Arc<TabState>,
    pub busy: Arc<Mutex<HashMap<String, bool>>>,
    pub driver: Arc<BiDiBrowserDriver>,
    pub firefox: Firefox,
}

impl Harness {
    pub async fn start() -> Option<Harness> {
        Self::start_with(false, true).await
    }

    pub async fn start_with(human: bool, connected_locally: bool) -> Option<Harness> {
        Self::start_in(launch().await?, human, connected_locally).await
    }

    /// A harness whose profile's prefs.js has `prefs`.
    pub async fn start_with_prefs(prefs: &str) -> Option<Harness> {
        Self::start_in(launch_with_prefs(prefs).await?, false, true).await
    }

    /// A harness whose tab opens in the background, as agent tabs do by default.
    pub async fn start_background() -> Option<Harness> {
        Self::start_tab(launch().await?, false, true, false).await
    }

    async fn start_in(firefox: Firefox, human: bool, connected_locally: bool) -> Option<Harness> {
        Self::start_tab(firefox, human, connected_locally, true).await
    }

    async fn start_tab(mut firefox: Firefox, human: bool, connected_locally: bool, keep_visible: bool) -> Option<Harness> {
        let driver = BiDiBrowserDriver::connect(&firefox.ws).await.unwrap_or_else(|error| {
            firefox.stderr_printed = true;
            let status = firefox.child.try_wait();
            let stderr = format_stderr(&firefox.stderr);
            panic!(
                "failed to connect to WebDriver BiDi at {}: {error:?} (status: {status:?})\nstderr tail:\n{stderr}",
                firefox.ws,
            );
        });
        let target = driver
            .open(None, &TabOptions { keep_visible, ..TabOptions::default() })
            .await
            .unwrap_or_else(|error| {
                firefox.stderr_printed = true;
                let status = firefox.child.try_wait();
                let stderr = format_stderr(&firefox.stderr);
                panic!("failed to open tab: {error:?} (status: {status:?})\nstderr tail:\n{stderr}");
            });
        let tab = driver.attach(&target).await.unwrap_or_else(|error| {
            firefox.stderr_printed = true;
            let status = firefox.child.try_wait();
            let stderr = format_stderr(&firefox.stderr);
            panic!("failed to attach to target {target:?}: {error:?} (status: {status:?})\nstderr tail:\n{stderr}");
        });
        let state = Arc::new(TabState::default());
        let busy: Arc<Mutex<HashMap<String, bool>>> = Arc::default();
        let files = TempDir::new("files");
        let browser = browse_core::testing::SingleTabBrowser::new(tab.clone())
            .with_human(human)
            .with_connected_locally(connected_locally)
            .with_state(state.clone())
            .with_busy(busy.clone());
        let ctx = ToolContext { browser: Arc::new(browser), file_roots: vec![files.0.clone()] };
        let mut tools = browse_page::tools();
        tools.extend(browse_capture::tools());
        let server = Server::start().await;
        Some(Harness { server, files, ctx, tools, tab, target, state, busy, driver, firefox })
    }

    /// Ends the BiDi session cleanly and reaps Firefox before releasing its slot.
    pub async fn finish(mut self) {
        self.driver.shutdown().await;
        self.firefox.stop().await;
    }

    /// Calls a tool in tab 1 (`"tab": null` leaves it out).
    pub async fn call(&self, name: &str, mut args: Value) -> ToolOutput {
        let tool = self.tools.iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}"));
        if let Some(map) = args.as_object_mut() {
            match map.get("tab") {
                None => {
                    map.insert("tab".into(), json!(1));
                }
                Some(Value::Null) => {
                    map.remove("tab");
                }
                Some(_) => {}
            }
        }
        tool.call(self.ctx.clone(), args).await.unwrap()
    }

    pub async fn ok(&self, name: &str, args: Value) -> String {
        let output = self.call(name, args.clone()).await;
        let text = text_of(&output);
        assert!(!output.is_error, "{name} {args} failed: {text}");
        text
    }

    pub async fn json(&self, name: &str, args: Value) -> Value {
        let text = self.ok(name, args).await;
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("not JSON: {text}"))
    }

    pub async fn err(&self, name: &str, args: Value) -> String {
        let output = self.call(name, args.clone()).await;
        let text = text_of(&output);
        assert!(output.is_error, "{name} {args} should fail but returned: {text}");
        text
    }

    /// The JSON value of `expression` in the page (isolated world).
    pub async fn eval(&self, expression: &str) -> Value {
        let text = self.ok("eval", json!({ "expression": expression })).await;
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    pub async fn eval_main(&self, expression: &str) -> Value {
        let text = self.ok("eval", json!({ "expression": expression, "world": "main" })).await;
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    /// The image a tool returned.
    pub async fn image(&self, name: &str, args: Value) -> (Vec<u8>, Value) {
        let output = self.call(name, args.clone()).await;
        assert!(!output.is_error, "{name} {args} failed: {}", text_of(&output));
        let bytes = output
            .content
            .iter()
            .find_map(|c| match c {
                Content::Image { data, .. } => Some(base64::engine::general_purpose::STANDARD.decode(data).unwrap()),
                _ => None,
            })
            .expect("an image");
        let summary = serde_json::from_str(&text_of(&output)).unwrap_or(Value::Null);
        (bytes, summary)
    }
}

pub fn text_of(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

pub fn png_size(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[1..4], b"PNG", "not a PNG");
    (u32::from_be_bytes(bytes[16..20].try_into().unwrap()), u32::from_be_bytes(bytes[20..24].try_into().unwrap()))
}

/// Serves registered pages on 127.0.0.1 (and ::1); `localhost` on the same port is another site.
pub struct Server {
    pub port: u16,
    pages: Arc<Mutex<HashMap<String, String>>>,
    pub hits: Arc<Mutex<Vec<String>>>,
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(index) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let length = head
        .lines()
        .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some((head, buffer[header_end..].to_vec()))
}

async fn respond(mut stream: tokio::net::TcpStream, pages: Arc<Mutex<HashMap<String, String>>>, hits: Arc<Mutex<Vec<String>>>) {
    let Some((head, body)) = read_request(&mut stream).await else { return };
    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
    let path = target.split('?').next().unwrap_or("/").to_string();
    hits.lock().unwrap().push(target.clone());
    let reply = |status: &str, kind: &str, extra: &str, body: &[u8]| {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    };
    let response = if let Some(code) = path.strip_prefix("/__status/") {
        reply(&format!("{code} Status"), "text/html", "", b"")
    } else if let Some(ms) = path.strip_prefix("/__slow/") {
        tokio::time::sleep(Duration::from_millis(ms.parse().unwrap_or(0))).await;
        reply("200 OK", "text/html", "", b"<!doctype html><title>Slow</title>slow")
    } else if let Some(n) = path.strip_prefix("/__redirect/") {
        let n: u32 = n.parse().unwrap_or(0);
        let location = if n <= 1 { "/__landed".to_string() } else { format!("/__redirect/{}", n - 1) };
        reply("302 Found", "text/html", &format!("Location: {location}\r\n"), b"")
    } else if path == "/__download" {
        reply("200 OK", "application/octet-stream", "Content-Disposition: attachment; filename=file.bin\r\n", b"binary")
    } else if path == "/__count" {
        let count = hits.lock().unwrap().iter().filter(|hit| hit.starts_with("/__count")).count();
        reply("200 OK", "text/html", "Cache-Control: max-age=3600\r\n", format!("<!doctype html><title>Count</title><p id=n>{count}</p>").as_bytes())
    } else if path.starts_with("/api") {
        let echoed = String::from_utf8_lossy(&body).to_string();
        let answer = json!({ "ok": true, "session_token": "sessvalue1234567890", "echo": echoed }).to_string();
        reply("200 OK", "application/json", "Set-Cookie: sid=cookievalue1234567890; Path=/; HttpOnly\r\n", answer.as_bytes())
    } else {
        match pages.lock().unwrap().get(&path).cloned() {
            Some(page) => reply("200 OK", "text/html; charset=utf-8", "", page.as_bytes()),
            None => reply("404 Not Found", "text/plain", "", b"not found"),
        }
    };
    let _ = stream.write_all(&response).await;
    let _ = stream.shutdown().await;
}

impl Server {
    pub async fn start() -> Server {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let pages: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let mut listeners = vec![listener];
        // localhost may resolve to ::1 first.
        if let Ok(v6) = tokio::net::TcpListener::bind(("::1", port)).await {
            listeners.push(v6);
        }
        for listener in listeners {
            let pages = pages.clone();
            let hits = hits.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(respond(stream, pages.clone(), hits.clone()));
                }
            });
        }
        Server { port, pages, hits }
    }

    pub fn page(&self, path: &str, html: &str) -> String {
        self.pages.lock().unwrap().insert(path.to_string(), html.to_string());
        self.url(path)
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    pub fn other_origin(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.port)
    }

    pub fn hits(&self, prefix: &str) -> usize {
        self.hits.lock().unwrap().iter().filter(|hit| hit.starts_with(prefix)).count()
    }
}
