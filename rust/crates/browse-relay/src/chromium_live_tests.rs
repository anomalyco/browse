//! #693 against a real headless Chromium: the relay and `execute` drive a background tab through a small bridge that
//! speaks the extension's protocol to the relay and CDP to Chromium (tabs open in the background, as the extension
//! opens them). Input a script sends after waiting longer than the idle delay must reach the page, with the page
//! visible the whole time. Skipped when no Chromium is found: BROWSE_TEST_CHROME names one, otherwise the newest full
//! Chromium in Playwright's cache is used (its headless shell shows every tab as visible, so it can't tell).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;

fn chromium() -> Option<browse_core::testing::ChromiumBinary> {
    let explicit = std::env::var_os("BROWSE_TEST_CHROME").is_some();
    browse_core::testing::chromium_binary().filter(|binary| explicit || !binary.headless_shell)
}

struct Chromium {
    child: tokio::process::Child,
    profile: PathBuf,
    ws: String,
}

impl Drop for Chromium {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

async fn launch(binary: browse_core::testing::ChromiumBinary, required: bool) -> Option<Chromium> {
    let profile = std::env::temp_dir().join(format!("browse-relay-chromium-{}", browse_core::rand::random_hex(6)));
    std::fs::create_dir_all(&profile).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut command = tokio::process::Command::new(&binary.path);
    command.arg(if binary.headless_shell { "--headless" } else { "--headless=new" }).args([
        "--no-sandbox",
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-gpu",
    ]);
    command.args(browse_core::testing::CHROMIUM_EXTRA_ARGS);
    #[cfg(target_os = "linux")]
    command.arg("--disable-dev-shm-usage");
    #[cfg(target_os = "macos")]
    command.arg("--use-mock-keychain");
    command
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if required => panic!("Chromium at {} did not start: {error}", binary.path.display()),
        Err(_) => return None,
    };
    let mut lines = BufReader::new(child.stderr.take().expect("piped stderr")).lines();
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
    let Some(ws) = waited.ok().flatten() else {
        let reason = browse_core::testing::launch_failure_reason(timed_out, timeout, child.try_wait());
        assert!(
            !required,
            "Chromium at {} never printed a DevTools WebSocket URL ({reason}); stderr:\n{}",
            binary.path.display(),
            seen.join("\n")
        );
        return None;
    };
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    Some(Chromium { child, profile, ws })
}

type Pending = Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>;

/// Chromium's browser-level DevTools connection; tabs are flattened target sessions on it.
struct Devtools {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicI64,
}

impl Devtools {
    async fn connect(url: &str) -> (Arc<Devtools>, mpsc::UnboundedReceiver<(String, String, Value)>) {
        let (socket, _) = tokio_tungstenite::connect_async(url).await.expect("Chromium's DevTools socket");
        let (mut write, mut read) = socket.split();
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let (events_tx, events) = mpsc::unbounded_channel();
        let devtools = Arc::new(Devtools { out, pending: Mutex::new(HashMap::new()), next: AtomicI64::new(1) });
        tokio::spawn(async move {
            while let Some(text) = outgoing.recv().await {
                if write.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });
        let reader = devtools.clone();
        tokio::spawn(async move {
            while let Some(Ok(message)) = read.next().await {
                let Message::Text(text) = message else { continue };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = value["id"].as_i64() {
                    if let Some(tx) = reader.pending.lock().unwrap().remove(&id) {
                        let _ = tx.send(match value.get("error") {
                            Some(error) => Err(error["message"].as_str().unwrap_or("error").to_string()),
                            None => Ok(value["result"].clone()),
                        });
                    }
                } else if let (Some(method), Some(session)) = (value["method"].as_str(), value["sessionId"].as_str()) {
                    let _ = events_tx.send((session.to_string(), method.to_string(), value["params"].clone()));
                }
            }
        });
        (devtools, events)
    }

    async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            message["sessionId"] = session.into();
        }
        self.out.send(message.to_string()).map_err(|_| "closed".to_string())?;
        rx.await.map_err(|_| "closed".to_string())?
    }
}

#[derive(Default)]
struct Tabs {
    next: i64,
    /// tab → (target id, root session)
    roots: HashMap<i64, (String, String)>,
    /// session (root or child) → tab
    sessions: HashMap<String, i64>,
}

/// Answers the relay as the extension would, over Chromium's DevTools connection.
fn bridge(socket: Socket, devtools: Arc<Devtools>, mut events: mpsc::UnboundedReceiver<(String, String, Value)>) -> mpsc::UnboundedSender<Value> {
    let (mut sink, mut stream) = socket.split();
    let (to_relay, mut outgoing) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if sink.send(Message::Text(message.to_string().into())).await.is_err() {
                break;
            }
        }
    });
    let tabs = Arc::new(Mutex::new(Tabs { next: 1, ..Tabs::default() }));
    let (events_tabs, events_out) = (tabs.clone(), to_relay.clone());
    tokio::spawn(async move {
        while let Some((session, method, params)) = events.recv().await {
            let (tab, root) = {
                let mut tabs = events_tabs.lock().unwrap();
                let Some(tab) = tabs.sessions.get(&session).copied() else { continue };
                if method == "Target.attachedToTarget"
                    && let Some(child) = params["sessionId"].as_str()
                {
                    tabs.sessions.insert(child.to_string(), tab);
                }
                (tab, tabs.roots.get(&tab).is_some_and(|(_, s)| *s == session))
            };
            let mut event = json!({ "tabId": tab, "method": method, "params": params });
            if !root {
                event["sessionId"] = session.into();
            }
            let _ = events_out.send(json!({ "method": "debugger.event", "params": event }));
        }
    });
    let commands_out = to_relay.clone();
    let settings = json!({ "window": "current", "grouping": "shared", "groupCollapse": "auto", "idleMinutes": 10, "humanInput": "on", "muteTabs": "off", "handoffNotifications": "recording" });
    tokio::spawn(async move {
        while let Some(Ok(message)) = stream.next().await {
            let Message::Text(text) = message else { continue };
            let command: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = command["id"].as_u64() else { continue };
            let (devtools, tabs, to_relay, settings) = (devtools.clone(), tabs.clone(), commands_out.clone(), settings.clone());
            tokio::spawn(async move {
                let params = &command["params"];
                let root = |tab: &Value| tab.as_i64().and_then(|tab| tabs.lock().unwrap().roots.get(&tab).cloned());
                let result: Result<Value, String> = match command["method"].as_str().unwrap_or("") {
                    "tabs.create" => async {
                        let created = devtools.send("Target.createTarget", json!({ "url": "about:blank", "background": true }), None).await?;
                        let target = created["targetId"].as_str().unwrap_or_default().to_string();
                        let attached = devtools.send("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None).await?;
                        let session = attached["sessionId"].as_str().unwrap_or_default().to_string();
                        let mut tabs = tabs.lock().unwrap();
                        let tab = tabs.next;
                        tabs.next += 1;
                        tabs.sessions.insert(session.clone(), tab);
                        tabs.roots.insert(tab, (target, session));
                        Ok(json!({ "tabId": tab, "windowId": 1, "rule": "last-focused" }))
                    }
                    .await,
                    "debugger.sendCommand" => match root(&params["tabId"]) {
                        Some((_, session)) => {
                            let session = params["sessionId"].as_str().map(str::to_string).unwrap_or(session);
                            let method = params["method"].as_str().unwrap_or_default();
                            devtools.send(method, params.get("params").cloned().unwrap_or_else(|| json!({})), Some(&session)).await
                        }
                        None => Err(format!("No tab with given id {}.", params["tabId"])),
                    },
                    "tabs.remove" => match root(&params["tabId"]) {
                        Some((target, _)) => devtools.send("Target.closeTarget", json!({ "targetId": target }), None).await.map(|_| json!({})),
                        None => Ok(json!({})),
                    },
                    "settings.get" | "settings.set" => Ok(json!({ "settings": settings })),
                    "tabs.windows" | "tabs.pages" => {
                        let tabs = params["tabIds"].as_array().cloned().unwrap_or_default();
                        let windows: serde_json::Map<String, Value> = tabs.iter().map(|tab| (tab.to_string(), json!(1))).collect();
                        Ok(json!({ "windows": windows, "pages": {} }))
                    }
                    _ => Ok(json!({})),
                };
                let _ = to_relay.send(match result {
                    Ok(result) => json!({ "id": id, "result": result }),
                    Err(error) => json!({ "id": id, "error": error }),
                });
            });
        }
    });
    to_relay
}

/// Serves `html` at every path on 127.0.0.1.
async fn serve_page(html: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    url
}

/// Counts clicks and key presses, and notes whether the page was ever hidden since `data-hid` was last cleared, on
/// the document element (scripts' `page.evaluate` runs in an isolated world, which shares the DOM).
const PAGE: &str = r#"<!doctype html><title>Input</title><p style="margin:0;padding:60px">Click me</p>
<script>const root = document.documentElement; root.dataset.log = ""; root.dataset.hid = document.hidden;
for (const t of ["click", "keydown"]) document.addEventListener(t, () => { root.dataset.log += t + " " });
document.addEventListener("visibilitychange", () => { if (document.hidden) root.dataset.hid = "true" });</script>"#;

/// Clears what the page noted so far.
const RESET: &str = r#"await page.evaluate(() => { document.documentElement.dataset.hid = "false"; document.documentElement.dataset.log = "" });"#;

/// After the script's wait: whether the page is visible, whether it was hidden during the wait, then a click and a
/// key press, and the input the page got.
const CHECK: &str = r#"const seen = await page.evaluate(() => [document.visibilityState, document.documentElement.dataset.hid === "true"]);
await page.locator("p").first().click({ timeout: 5000 });
await page.keyboard.press("a");
const log = await page.evaluate(() => document.documentElement.dataset.log.trim().split(" ").filter(Boolean));
return { visibility: seen[0], hid: seen[1], log };"#;

async fn run(relay: &Arc<crate::relay::Relay>, arguments: Value) -> Value {
    let output = tool(relay, "execute", arguments).await;
    let text = tool_text(&output);
    assert!(!output.is_error, "{text}");
    let body = text.split_once("\n\n").map(|(head, rest)| if head.starts_with("tab: ") { rest } else { text.as_str() }).unwrap_or(&text);
    serde_json::from_str(body.split("\n\n").next().unwrap()).unwrap_or_else(|_| panic!("{text}"))
}

fn assert_delivered(result: &Value, setup: &str) {
    assert_eq!(result["visibility"], "visible", "{setup}: {result}");
    assert_eq!(result["hid"], false, "{setup}: the page went hidden while the script waited: {result}");
    assert_eq!(result["log"], json!(["click", "keydown"]), "{setup}: {result}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn execute_input_reaches_an_idle_background_tab_in_chromium() {
    let required = browse_core::testing::browser_required("BROWSE_TEST_CHROME");
    let Some(binary) = chromium() else {
        assert!(!required, "no full Chromium found (set BROWSE_TEST_CHROME)");
        eprintln!("no Chromium found; skipping");
        return;
    };
    let Some(chromium) = launch(binary, required).await else {
        eprintln!("Chromium didn't start; skipping");
        return;
    };
    let (devtools, events) = Devtools::connect(&chromium.ws).await;
    let h = execute_harness().await;
    let socket = pair_with_token(h.handle.port(), &h.paths, "profile-chromium-live").await;
    let to_relay = bridge(socket, devtools, events);
    to_relay.send(json!({ "method": "ready" })).unwrap();
    let relay = h.handle.relay.clone();
    eventually("the browser to connect", || relay.st().connected()).await;
    let url = serve_page(PAGE).await;

    // The script opens its own tab, then waits past the idle delay before its input.
    let code = format!("await page.goto({url:?});\nawait page.waitForTimeout(2500);\n{CHECK}");
    assert_delivered(&run(&relay, json!({ "code": code, "timeoutMs": 40000 })).await, "the script's own tab");

    // A tab an earlier interactive call just worked in (focused, the page's notes cleared), used right after: execute
    // waits before its first command, past the moment the earlier call's status goes idle.
    let opened = tool(&relay, "tabs", json!({ "action": "new" })).await;
    let tab = text(&serde_json::to_value(&opened).unwrap())["tab"].as_i64().unwrap();
    let navigated = tool(&relay, "navigate", json!({ "tab": tab, "url": url })).await;
    assert!(!navigated.is_error, "{}", tool_text(&navigated));
    let reset = r#"document.documentElement.dataset.hid = "false"; document.documentElement.dataset.log = """#;
    let output = tool(&relay, "eval", json!({ "tab": tab, "expression": reset })).await;
    assert!(!output.is_error, "{}", tool_text(&output));
    let code = format!("await page.waitForTimeout(2500);\n{CHECK}");
    assert_delivered(&run(&relay, json!({ "code": code, "tab": tab, "timeoutMs": 40000 })).await, "an open tab used right away");

    // The same tab after more than 2 s idle: an agent-owned tab keeps focus emulation across short pauses.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let code = format!("{RESET}\nawait page.waitForTimeout(2500);\n{CHECK}");
    assert_delivered(&run(&relay, json!({ "code": code, "tab": tab, "timeoutMs": 40000 })).await, "an open tab after 2 s idle");
}
