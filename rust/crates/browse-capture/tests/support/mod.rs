#![allow(dead_code)]
//! Harness for live checks against a throwaway headless Chromium (its own temp profile and a random debugging port). Skipped when
//! no Chromium is found; set BROWSE_TEST_CHROME to choose one. Never touches the user's browser or the browse relay.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::{Content, TabDriver, TabInfo, Tool, ToolContext, ToolOutput};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// At most this many Chromium instances run at once.
static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

pub fn find_chrome() -> Option<(PathBuf, bool)> {
    browse_core::testing::chromium_binary().map(|binary| (binary.path, !binary.headless_shell))
}

pub struct Chrome {
    pub child: tokio::process::Child,
    pub profile: PathBuf,
    _slot: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

pub type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct WsCdp {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    events: broadcast::Sender<CdpEvent>,
    page_session: Mutex<Option<String>>,
}

impl WsCdp {
    async fn raw(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CdpError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        self.out.send(message.to_string()).map_err(|_| CdpError::Disconnected)?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(CdpError::from_raw(error)),
            Ok(Err(_)) => Err(CdpError::Disconnected),
            Err(_) => Err(CdpError::Timeout(30_000)),
        }
    }
}

#[async_trait]
impl Cdp for WsCdp {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError> {
        let page = self.page_session.lock().unwrap().clone();
        self.raw(method, params, session_id.or(page.as_deref())).await
    }
    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }
}

pub async fn launch() -> Option<(Chrome, Arc<WsCdp>)> {
    launch_with(&["--hide-scrollbars"]).await
}

/// Launches with extra Chromium flags on top of the defaults (headless, 2x scale, 800×600 window).
pub async fn launch_with(extra: &[&str]) -> Option<(Chrome, Arc<WsCdp>)> {
    let required = browse_core::testing::browser_required("BROWSE_TEST_CHROME");
    let Some((binary, full)) = find_chrome() else {
        assert!(!required, "no Chromium found (set BROWSE_TEST_CHROME)");
        return None;
    };
    let slot = SLOTS.acquire().await.unwrap();
    let profile = std::env::temp_dir().join(format!("browse-capture-live-{}-{:x}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&profile).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = tokio::process::Command::new(&binary);
    command.arg(if full { "--headless=new" } else { "--headless" });
    command.args([
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-gpu",
        "--no-sandbox",
        "--force-device-scale-factor=2",
        "--window-size=800,600",
    ]);
    command.args(browse_core::testing::CHROMIUM_EXTRA_ARGS);
    #[cfg(target_os = "linux")]
    command.arg("--disable-dev-shm-usage");
    #[cfg(target_os = "macos")]
    command.arg("--use-mock-keychain");
    command
        .args(extra)
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&profile);
            if required {
                panic!("Chromium at {} did not start: {error}", binary.display());
            }
            return None;
        }
    };
    let stderr = child.stderr.take().expect("piped stderr");
    let mut chrome = Chrome { child, profile, _slot: slot };
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    let mut seen = Vec::new();
    let timeout = browse_core::testing::CHROMIUM_LAUNCH_TIMEOUT;
    let waited = tokio::time::timeout(timeout, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(url) = line.strip_prefix("DevTools listening on ") {
                return Some(url.trim().to_string());
            }
            if seen.len() < 40 {
                seen.push(line);
            }
        }
        None
    })
    .await;
    let timed_out = waited.is_err();
    let Some(url) = waited.ok().flatten() else {
        let reason = browse_core::testing::launch_failure_reason(timed_out, timeout, chrome.child.try_wait());
        assert!(
            !required,
            "Chromium at {} never printed a DevTools WebSocket URL ({reason}); stderr:\n{}",
            binary.display(),
            seen.join("\n")
        );
        return None;
    };
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    let (socket, _) = tokio_tungstenite::connect_async(url).await.expect("devtools websocket");
    let (mut sink, mut stream) = socket.split();
    let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(text) = outgoing.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let cdp = Arc::new(WsCdp {
        out,
        pending: Arc::default(),
        next: AtomicU64::new(1),
        events: broadcast::channel(4096).0,
        page_session: Mutex::new(None),
    });
    let reader = cdp.clone();
    tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else { continue };
            let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
            if let Some(id) = value.get("id").and_then(Value::as_u64) {
                if let Some(tx) = reader.pending.lock().unwrap().remove(&id) {
                    let result = match value.get("error") {
                        Some(error) => Err(error.get("message").and_then(Value::as_str).unwrap_or("error").to_string()),
                        None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(result);
                }
                continue;
            }
            let session = value.get("sessionId").and_then(Value::as_str).map(str::to_string);
            let page = reader.page_session.lock().unwrap().clone();
            if session.is_none() {
                continue;
            }
            let _ = reader.events.send(CdpEvent {
                method: value.get("method").and_then(Value::as_str).unwrap_or("").to_string(),
                params: value.get("params").cloned().unwrap_or(Value::Null),
                session_id: if session == page { None } else { session },
            });
        }
    });
    let target = cdp.raw("Target.createTarget", json!({ "url": "about:blank" }), None).await.expect("Target.createTarget");
    let target_id = target.get("targetId").and_then(Value::as_str).expect("targetId").to_string();
    let attached = cdp
        .raw("Target.attachToTarget", json!({ "targetId": target_id, "flatten": true }), None)
        .await
        .expect("Target.attachToTarget");
    *cdp.page_session.lock().unwrap() = Some(attached.get("sessionId").and_then(Value::as_str).expect("sessionId").to_string());
    Some((chrome, cdp))
}

/// Unique within the test run (tests in parallel can read the same clock).
pub fn rand_suffix() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u64;
    nanos ^ (NEXT.fetch_add(1, Ordering::Relaxed) << 32)
}

pub fn tab() -> TabInfo {
    TabInfo::simple(1)
}

/// Arguments in the live tab (`tab` 1).
pub fn in_tab(mut args: Value) -> Value {
    args["tab"] = json!(1);
    args
}

pub const PAGE: &str = r#"<!doctype html><html><head><title>t</title><style>body{margin:0;font:16px sans-serif} #box{position:absolute;left:100px;top:120px;width:200px;height:50px;background:#36c} @keyframes spin{to{transform:rotate(360deg)}} #spin{position:absolute;left:400px;top:300px;width:80px;height:80px;background:#c33;animation:spin 1s linear infinite}</style></head>
<body><h1>Capture test</h1><button id="go">Go</button> <input name="q" placeholder="Search">
<div id="box"></div><div id="spin"></div>
<iframe id="frame" srcdoc="<body style='margin:0'><button style='width:120px;height:40px;background:#0a0;border:0'>Inner</button></body>" style="position:absolute;left:100px;top:200px;width:200px;height:80px;border:0"></iframe>
<script>
window.go = () => fetch('/api?access_token=supersecretquery123&page=2', { method: 'POST', headers: { 'Authorization': 'Bearer abcdefghijklmnopqrstuvwxyz', 'Content-Type': 'application/json' }, body: JSON.stringify({ username: 'dax', password: 'hunter2hunter2' }) }).then(r => r.json())
</script></body></html>"#;

/// A short scroll box with rows scrolled out of it, above a block that shows where the hidden rows would paint.
pub const SCROLLBOX: &str = r#"<!doctype html><style>body{margin:0} #list{height:200px;overflow:auto} .row{height:50px;background:#9e9} #row9{background:red} #below{height:600px;background:blue}</style>
<div id="list"></div><div id="below"></div>
<script>for (let i = 0; i < 20; i++) list.insertAdjacentHTML("beforeend", `<div class="row" id="row${i}">Row ${i}</div>`)</script>"#;

pub async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let Ok(read) = socket.read(&mut chunk).await else { return };
                    if read == 0 {
                        return;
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
                    let Ok(read) = socket.read(&mut chunk).await else { return };
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (kind, extra, body): (&str, &str, String) = if path.starts_with("/api") {
                    (
                        "application/json",
                        "Set-Cookie: sid=cookievalue1234567890; Path=/; HttpOnly\r\n",
                        r#"{"session_token":"sessvalue1234567890","ok":true}"#.into(),
                    )
                } else if path.starts_with("/oopif") {
                    ("text/html", "", format!("<!doctype html><body><iframe src=\"http://localhost:{port}/frame\"></iframe></body>"))
                } else if path.starts_with("/frame") {
                    ("text/html", "", "<!doctype html><body><p>frame</p><script>console.log('from frame')</script></body>".into())
                } else if path.starts_with("/scrollbox") {
                    ("text/html", "", SCROLLBOX.into())
                } else if path.starts_with("/tall") {
                    ("text/html", "", "<!doctype html><body style=\"margin:0\"><div style=\"height:12000px;background:linear-gradient(red,blue)\"></div></body>".into())
                } else {
                    ("text/html", "", PAGE.into())
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

pub fn tool(name: &str) -> Arc<dyn Tool> {
    browse_capture::tools().into_iter().find(|tool| tool.spec().name == name).unwrap()
}

pub async fn call(ctx: &ToolContext, name: &str, args: Value) -> ToolOutput {
    let args = in_tab(args);
    let output = tool(name).call(ctx.clone(), args.clone()).await.unwrap();
    assert!(!output.is_error, "{name} {args} failed: {:?}", output.content);
    output
}

pub fn text(output: &ToolOutput) -> Value {
    output
        .content
        .iter()
        .find_map(|content| match content {
            Content::Text { text } => serde_json::from_str(text).ok(),
            _ => None,
        })
        .unwrap()
}

pub fn image(output: &ToolOutput) -> Vec<u8> {
    output
        .content
        .iter()
        .find_map(|content| match content {
            Content::Image { data, .. } => Some(base64::engine::general_purpose::STANDARD.decode(data).unwrap()),
            _ => None,
        })
        .unwrap()
}

pub fn png_size(bytes: &[u8]) -> (u32, u32) {
    (u32::from_be_bytes(bytes[16..20].try_into().unwrap()), u32::from_be_bytes(bytes[20..24].try_into().unwrap()))
}

pub async fn evaluate(cdp: &WsCdp, expression: &str) -> Value {
    let result = cdp
        .send("Runtime.evaluate", json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }), None)
        .await
        .unwrap();
    result.pointer("/result/value").cloned().unwrap_or(Value::Null)
}

pub fn ffprobe(path: &std::path::Path) -> Option<String> {
    let mut command = std::process::Command::new("ffprobe");
    command
        .args(["-v", "error", "-show_entries", "stream=codec_name,width,height,pix_fmt:format=duration", "-of", "compact"])
        .arg(path);
    let output = browse_core::sys::no_window(&mut command).output().ok()?;
    assert!(output.status.success(), "ffprobe rejected {}: {}", path.display(), String::from_utf8_lossy(&output.stderr));
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}


pub fn which(binary: &str) -> bool {
    let mut command = std::process::Command::new(binary);
    command.arg("-version");
    browse_core::sys::no_window(&mut command).output().is_ok_and(|output| output.status.success())
}

/// A tool context over the live tab, writing files into a fresh private root.
pub fn context(cdp: &Arc<WsCdp>) -> (ToolContext, PathBuf, Arc<Mutex<HashMap<String, bool>>>) {
    let root = std::env::temp_dir().join(format!("browse-capture-files-{}-{:x}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let root = std::fs::canonicalize(&root).unwrap();
    let busy: Arc<Mutex<HashMap<String, bool>>> = Arc::default();
    let driver: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(cdp.clone());
    let ctx = ToolContext {
        browser: Arc::new(browse_core::testing::SingleTabBrowser::new(driver).with_busy(busy.clone())),
        file_roots: vec![root.clone()],
    };
    (ctx, root, busy)
}

/// Navigates the tab and waits for its load event.
pub async fn goto(cdp: &WsCdp, url: &str) {
    let mut events = cdp.events();
    cdp.send("Page.enable", json!({}), None).await.unwrap();
    cdp.send("Page.navigate", json!({ "url": url }), None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(event) = events.recv().await {
            if event.method == "Page.loadEventFired" && event.session_id.is_none() {
                break;
            }
        }
    })
    .await
    .unwrap();
}

/// Evaluates in a fresh isolated world of the main frame (the page can't see it); returns its context id.
pub async fn isolated_world(cdp: &WsCdp) -> i64 {
    let tree = cdp.send("Page.getFrameTree", json!({}), None).await.unwrap();
    let frame = tree.pointer("/frameTree/frame/id").and_then(Value::as_str).unwrap().to_string();
    let world = cdp.send("Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": "test" }), None).await.unwrap();
    world["executionContextId"].as_i64().unwrap()
}

pub async fn evaluate_in(cdp: &WsCdp, context: i64, expression: &str) -> Value {
    let result = cdp
        .send("Runtime.evaluate", json!({ "expression": expression, "contextId": context, "awaitPromise": true, "returnByValue": true }), None)
        .await
        .unwrap();
    result.pointer("/result/value").cloned().unwrap_or(Value::Null)
}
