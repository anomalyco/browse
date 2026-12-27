//! Human-input clicks and checkbox fills that scroll a background tab into view hit the requested row, not a row
//! shifted under the pointer by a late queued `mouseWheel` (#771). Enables `Emulation.setFocusEmulationEnabled(true)`
//! to match the relay's per-call focus emulation (`document.hidden === false` while Chromium still throttles wheel
//! delivery). Against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use std::sync::Arc;

use browse_cdp::Cdp;
use browse_core::{TabDriver, TabState, Tool, ToolContext};
use serde_json::{Value, json};
use support::{Connection, Server, TabCdp, TempDir, text_of};

const ROWS_HTML: &str = r#"<!doctype html><title>rows</title><div id=list></div><script>
window.clicked = [];
for (let i = 0; i < 300; i++) {
  list.insertAdjacentHTML('beforeend', '<div style="height:24px"><button id=b'+i+' style="height:22px" onclick="clicked.push('+i+')">Delete '+i+'</button></div>');
}
</script>"#;

const CHECKS_HTML: &str = r#"<!doctype html><title>checks</title><div id=list></div><script>
window.changed = [];
for (let i = 0; i < 300; i++) {
  list.insertAdjacentHTML('beforeend', '<div style="height:24px"><label><input type=checkbox id=c'+i+' style="height:18px;width:18px" onchange="changed.push('+i+')">Item '+i+'</label></div>');
}
</script>"#;

const TARGETS: [i64; 7] = [35, 60, 150, 95, 210, 33, 250];

struct BgTab {
    connection: Arc<Connection>,
    tab: Arc<TabCdp>,
    ctx: ToolContext,
    tools: Vec<Arc<dyn Tool>>,
    _files: TempDir,
}

impl BgTab {
    async fn open(connection: &Arc<Connection>, front_target: &str, url: &str) -> Self {
        let tab = TabCdp::open(connection).await;
        connection
            .send("Target.activateTarget", json!({ "targetId": front_target }), None)
            .await
            .expect("activate foreground tab");
        let files = TempDir::new("bg-scroll-files");
        let state = Arc::new(TabState::default());
        let driver: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(tab.clone());
        let browser = browse_core::testing::SingleTabBrowser::new(driver).with_human(true).with_state(state);
        let ctx = ToolContext { browser: Arc::new(browser), file_roots: vec![files.0.clone()] };
        let bg = BgTab { connection: connection.clone(), tab, ctx, tools: browse_page::tools(), _files: files };
        bg.ok("navigate", json!({ "url": url })).await;
        connection
            .send("Target.activateTarget", json!({ "targetId": front_target }), None)
            .await
            .expect("keep foreground tab active");
        bg.tab
            .send("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }), None)
            .await
            .expect("enable focus emulation");
        assert_eq!(bg.ok("eval", json!({ "expression": "document.hidden" })).await, "false");
        bg
    }

    async fn ok(&self, name: &str, mut args: Value) -> String {
        let tool = self.tools.iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}"));
        if let Some(map) = args.as_object_mut() {
            map.entry("tab").or_insert_with(|| json!(1));
        }
        let output = tool.call(self.ctx.clone(), args.clone()).await.unwrap();
        let text = text_of(&output);
        assert!(!output.is_error, "{name} {args} failed: {text}");
        text
    }

    async fn close(self) {
        let _ = self.connection.send("Target.closeTarget", json!({ "targetId": self.tab.target }), None).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_human_click_and_fill_hit_exact_rows_with_focus_emulation() {
    let Some(chrome) = support::launch().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let server = Server::start().await;
    let rows_url = server.page("/rows", ROWS_HTML);
    let checks_url = server.page("/checks", CHECKS_HTML);
    let connection = Connection::connect(&chrome.ws).await;
    let front = connection
        .send("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await
        .expect("create foreground tab");
    let front_target = front["targetId"].as_str().unwrap().to_string();

    for run in 0..2 {
        let bg = BgTab::open(&connection, &front_target, &rows_url).await;
        for id in TARGETS {
            bg.ok("click", json!({ "selector": format!("#b{id}") })).await;
        }
        let clicked = bg.ok("eval", json!({ "expression": "window.clicked", "world": "main" })).await;
        bg.close().await;
        assert_eq!(clicked, "[35,60,150,95,210,33,250]", "run {run} clicked wrong rows");
    }

    let bg = BgTab::open(&connection, &front_target, &checks_url).await;
    for id in TARGETS {
        bg.ok("fill", json!({ "selector": format!("#c{id}"), "checked": true })).await;
    }
    let changed = bg.ok("eval", json!({ "expression": "window.changed", "world": "main" })).await;
    bg.close().await;
    assert_eq!(changed, "[35,60,150,95,210,33,250]", "checkbox fill toggled wrong rows");
}