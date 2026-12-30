//! Cancelled clicks and failed drags release the mouse button outside the viewport without clicking the pressed
//! element or dropping onto the page (#958), against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent};
use browse_core::{TabDriver, TabState, ToolContext};
use serde_json::{Value, json};
use support::{Connection, Harness, Server, TabCdp, TempDir};
use tokio::sync::broadcast;

const CLICK_PAGE: &str = r#"<!doctype html>
<style>html, body { margin: 0; width: 100%; height: 100%; }</style>
<button id="btn" style="margin: 80px; width: 160px; height: 60px">Count</button>
<script>
window.state = { downs: 0, btnClicks: 0, bodyClicks: 0, docClicks: [], lastMoveButtons: null, lastClickButtons: null };
const btn = document.getElementById('btn');
btn.addEventListener('mousedown', () => { state.downs++; });
btn.addEventListener('click', (e) => { state.btnClicks++; state.lastClickButtons = e.buttons; });
document.body.addEventListener('click', () => { state.bodyClicks++; });
document.addEventListener('click', (e) => {
  state.docClicks.push({ target: e.target === document ? '#document' : e.target.tagName, x: e.clientX, y: e.clientY });
});
document.addEventListener('mousemove', (e) => { state.lastMoveButtons = e.buttons; });
</script>"#;

const DRAG_PAGE: &str = r#"<!doctype html>
<style>
html, body { margin: 0; width: 100%; height: 100%; }
#zone { position: fixed; inset: 0; }
#link { position: absolute; left: 80px; top: 80px; width: 160px; height: 60px; display: block; background: #ddd; }
#target { position: absolute; left: 400px; top: 300px; width: 160px; height: 100px; background: #eee; }
</style>
<div id="zone">
  <a id="link" href="/opened" draggable="true">Open</a>
  <div id="target">Drop</div>
</div>
<script>
window.state = { downs: 0, linkClicks: 0, bodyClicks: 0, drops: 0, zoneMouseUps: 0, lastMoveButtons: null };
const zone = document.getElementById('zone');
const link = document.getElementById('link');
zone.addEventListener('dragover', (e) => { e.preventDefault(); });
zone.addEventListener('drop', (e) => { e.preventDefault(); state.drops++; });
zone.addEventListener('mouseup', () => { state.zoneMouseUps++; });
link.addEventListener('mousedown', () => { state.downs++; });
link.addEventListener('click', () => { state.linkClicks++; });
document.body.addEventListener('click', () => { state.bodyClicks++; });
document.addEventListener('mousemove', (e) => { state.lastMoveButtons = e.buttons; });
</script>"#;

/// Simulates another extension's popup blocking mouse/drag commands right after `mousePressed` reaches Chromium.
struct PopupCdp {
    inner: Arc<TabCdp>,
    block_after_press: AtomicBool,
    blocked: AtomicBool,
}

impl PopupCdp {
    fn arm(&self) {
        self.blocked.store(false, Ordering::SeqCst);
        self.block_after_press.store(true, Ordering::SeqCst);
    }

    fn clear(&self) {
        self.block_after_press.store(false, Ordering::SeqCst);
        self.blocked.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl Cdp for PopupCdp {
    async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, CdpError> {
        let is_pointer = matches!(method, "Input.dispatchMouseEvent" | "Input.dispatchDragEvent");
        if is_pointer && self.blocked.load(Ordering::SeqCst) {
            return Err(CdpError::Protocol("popup covering page".into()));
        }
        let is_press = method == "Input.dispatchMouseEvent" && params["type"] == "mousePressed";
        let result = self.inner.send(method, params, session_id).await;
        if is_press && result.is_ok() && self.block_after_press.load(Ordering::SeqCst) {
            self.blocked.store(true, Ordering::SeqCst);
        }
        result
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.inner.events()
    }
}

async fn start_with_popup() -> Option<(Harness, Arc<PopupCdp>)> {
    let chrome = support::launch().await?;
    let connection = Connection::connect(&chrome.ws).await;
    let tab = TabCdp::open(&connection).await;
    let popup = Arc::new(PopupCdp { inner: tab.clone(), block_after_press: false.into(), blocked: false.into() });
    let files = TempDir::new("files");
    let state = Arc::new(TabState::default());
    let driver: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(popup.clone());
    let browser = browse_core::testing::SingleTabBrowser::new(driver).with_state(state.clone());
    let ctx = ToolContext { browser: Arc::new(browser), file_roots: vec![files.0.clone()] };
    let server = Server::start().await;
    Some((Harness { chrome, tab, ctx, tools: browse_page::tools(), state, server, files }, popup))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_hold_click_does_not_click_on_next_action() {
    let Some(h) = Harness::start_labs(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/click", CLICK_PAGE);
    h.ok("navigate", json!({ "url": url })).await;

    // Drop the click mid-hold once Chromium has delivered mousedown.
    {
        let hold = h.call("click", json!({ "selector": "#btn", "hold": 9000 }));
        tokio::pin!(hold);
        let wait_down = async {
            for _ in 0..200 {
                if h.ok("eval", json!({ "expression": "window.state.downs", "world": "main" })).await == "1" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let state = h.ok("eval", json!({ "expression": "window.state", "world": "main" })).await;
            let sent = h.tab.methods();
            let tail = &sent[sent.len().saturating_sub(30)..];
            panic!("mousedown never arrived; state={state} sent_total={} sent_tail={tail:?}", sent.len());
        };
        tokio::select! {
            _ = wait_down => {}
            out = &mut hold => panic!("hold finished before cancellation: {}", support::text_of(&out)),
        }
    }

    h.ok("press", json!({ "key": "Escape" })).await;
    let after_escape = h.json("eval", json!({ "expression": "window.state", "world": "main" })).await;
    assert_eq!(after_escape["btnClicks"], 0, "{after_escape}");
    assert_eq!(after_escape["bodyClicks"], 0, "{after_escape}");
    // Blink ignores clickCount on mouseReleased and hit-tests (-1, -1) to <html>, dispatching click on the common
    // ancestor (<html>) at (-1, -1) which bubbles to document; verify nothing inside <body> or the viewport clicked.
    let doc_clicks = after_escape["docClicks"].as_array().expect("docClicks array");
    assert!(
        doc_clicks.len() <= 1
            && doc_clicks.iter().all(|c| {
                c["target"] == "HTML" && c["x"].as_f64() == Some(-1.0) && c["y"].as_f64() == Some(-1.0)
            }),
        "{after_escape}"
    );

    h.ok("hover", json!({ "x": 350, "y": 350 })).await;
    let after_hover = h.json("eval", json!({ "expression": "window.state", "world": "main" })).await;
    assert_eq!(after_hover["lastMoveButtons"], 0, "{after_hover}");

    h.ok("click", json!({ "selector": "#btn" })).await;
    let after_retry = h.json("eval", json!({ "expression": "window.state", "world": "main" })).await;
    assert_eq!(after_retry["btnClicks"], 1, "{after_retry}");
    assert_eq!(after_retry["lastClickButtons"], 0, "{after_retry}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_drag_on_link_does_not_click_or_drop_on_next_action() {
    let Some((h, popup)) = start_with_popup().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/opened", "<!doctype html><title>opened</title>opened");
    let url = h.server.page("/drag", DRAG_PAGE);
    h.ok("navigate", json!({ "url": url })).await;

    popup.arm();
    h.err("drag", json!({ "from": "#link", "to": "#target" })).await;
    popup.clear();

    h.ok("press", json!({ "key": "Escape" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "location.pathname" })).await, "\"/drag\"");
    let after_escape = h.json("eval", json!({ "expression": "window.state", "world": "main" })).await;
    assert_eq!(after_escape["downs"], 1, "{after_escape}");
    assert_eq!(after_escape["linkClicks"], 0, "{after_escape}");
    assert_eq!(after_escape["bodyClicks"], 0, "{after_escape}");
    assert_eq!(after_escape["drops"], 0, "{after_escape}");
    assert_eq!(after_escape["zoneMouseUps"], 0, "{after_escape}");

    h.ok("hover", json!({ "x": 350, "y": 200 })).await;
    let after_hover = h.json("eval", json!({ "expression": "window.state", "world": "main" })).await;
    assert_eq!(after_hover["lastMoveButtons"], 0, "{after_hover}");
}
