//! Clicking inside a cross-origin iframe (OOPIF) scrolled into view in a hidden background tab lands on that iframe,
//! not the iframe that sat at the same viewport coordinates before the scroll, and is not dropped when the parent
//! page does work on `scroll` (#775). Against a real headless Chromium (skipped when none is installed; set
//! BROWSE_TEST_CHROME).

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{TabDriver, TabState, Tool, ToolContext};
use serde_json::{Value, json};
use support::{Connection, Server, TabCdp, TempDir, text_of};

const ITEM_HTML: &str = r#"<!doctype html><style>
html, body { margin: 0; padding: 0; }
button { display: block; width: 280px; height: 480px; }
</style>
<button onclick="parent.postMessage('bought item ' + location.search.slice(1), '*')">Buy</button>"#;

const PAY_HTML: &str = r#"<!doctype html><style>
html, body { margin: 0; padding: 0; }
button { display: block; width: 280px; height: 280px; }
</style>
<button onclick="parent.postMessage('paid', '*')">Pay now</button>"#;

const SCROLL_WORK: &str = "addEventListener('scroll', () => { const t = performance.now(); while (performance.now() - t < 30); });";

fn shop_html(item_url: &str, busy_scroll: bool) -> String {
    let extra = if busy_scroll { SCROLL_WORK } else { "" };
    format!(
        r#"<!doctype html><title>shop</title><style>
html, body {{ margin: 0; padding: 0; }}
h2 {{ margin: 0; height: 20px; font-size: 14px; line-height: 20px; }}
iframe {{ display: block; border: 0; }}
</style><script>
for (let i = 1; i <= 20; i++) {{
  document.write(`<h2>Item ${{i}}</h2><iframe id=item${{i}} src="{item_url}?${{i}}" width=300 height=500></iframe>`);
}}
addEventListener('message', e => {{ document.title = e.data; }});
{extra}
</script>"#
    )
}

fn checkout_html(pay_url: &str) -> String {
    format!(
        r#"<!doctype html><title>checkout</title><style>
html, body {{ margin: 0; padding: 0; }}
iframe {{ display: block; border: 0; }}
</style>
<div style="height:4000px"></div>
<iframe id=pay src="{pay_url}" width=300 height=300></iframe>
<script>
addEventListener('message', e => {{ document.title = e.data; }});
{SCROLL_WORK}
</script>"#
    )
}

struct BgTab {
    connection: Arc<Connection>,
    tab: Arc<TabCdp>,
    ctx: ToolContext,
    tools: Vec<Arc<dyn Tool>>,
    _files: TempDir,
}

impl BgTab {
    async fn open(connection: &Arc<Connection>, front_target: &str, human: bool) -> Self {
        let tab = TabCdp::open(connection).await;
        // Keep a separate tab in front so this tab stays hidden (`document.hidden === true`).
        connection
            .send("Target.activateTarget", json!({ "targetId": front_target }), None)
            .await
            .expect("activate foreground tab");
        let files = TempDir::new("oopif-files");
        let state = Arc::new(TabState::default());
        let driver: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(tab.clone());
        let browser = browse_core::testing::SingleTabBrowser::new(driver)
            .with_human(human)
            .with_state(state);
        let ctx = ToolContext { browser: Arc::new(browser), file_roots: vec![files.0.clone()] };
        BgTab { connection: connection.clone(), tab, ctx, tools: browse_page::tools(), _files: files }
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

    async fn wait_hidden(&self, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let hidden = self.ok("eval", json!({ "expression": "document.hidden" })).await;
            if hidden == "true" {
                return;
            }
            assert!(Instant::now() < deadline, "{label}: expected background tab to have document.hidden === true, got {hidden}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_title_change(&self, initial: &str) -> String {
        let initial_json = format!("\"{initial}\"");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let title = self.ok("eval", json!({ "expression": "document.title" })).await;
            if title != initial_json || Instant::now() >= deadline {
                return title;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn used_child_session(&self) -> bool {
        self.tab.calls().iter().any(|(_, session, _)| session != &self.tab.session)
    }

    async fn close(self) {
        let _ = self.connection.send("Target.closeTarget", json!({ "targetId": self.tab.target }), None).await;
    }
}

async fn run_case(url: &str, selector: &str, initial_title: &str, expected_title: &str, human: bool, runs: usize) {
    let Some(chrome) = support::launch().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let connection = Connection::connect(&chrome.ws).await;
    let front = connection
        .send("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await
        .expect("create foreground tab");
    let front_target = front["targetId"].as_str().unwrap().to_string();
    let expected_json = format!("\"{expected_title}\"");

    for i in 0..runs {
        let label = format!("run {}/{runs} (human={human})", i + 1);
        let bg = BgTab::open(&connection, &front_target, human).await;
        bg.ok("navigate", json!({ "url": url, "waitUntil": "settle" })).await;
        connection
            .send("Target.activateTarget", json!({ "targetId": front_target }), None)
            .await
            .expect("keep foreground tab active");
        bg.wait_hidden(&label).await;

        bg.ok("click", json!({ "selector": selector })).await;
        assert!(bg.used_child_session(), "{label}: iframe did not run in a separate OOPIF CDP session");

        let title = bg.wait_title_change(initial_title).await;
        let still_hidden = bg.ok("eval", json!({ "expression": "document.hidden" })).await;
        bg.close().await;

        assert_eq!(title, expected_json, "{label}: wrong click target or dropped click");
        assert_eq!(still_hidden, "true", "{label}: click must not bring the background tab to the front");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_oopif_click_human_off_hits_scrolled_item() {
    let shop_server = Server::start().await;
    let item_server = Server::start().await;
    item_server.page("/item.html", ITEM_HTML);
    let url = shop_server.page("/shop.html", &shop_html(&item_server.other_origin("/item.html"), false));

    run_case(&url, "#item15 >> frame >> text=Buy", "shop", "bought item 15", false, 8).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_oopif_click_human_on_with_scroll_work_hits_scrolled_item() {
    let shop_server = Server::start().await;
    let item_server = Server::start().await;
    item_server.page("/item.html", ITEM_HTML);
    let url = shop_server.page("/shop.html", &shop_html(&item_server.other_origin("/item.html"), true));

    run_case(&url, "#item15 >> frame >> text=Buy", "shop", "bought item 15", true, 6).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_single_oopif_checkout_with_scroll_work_fires_pay_now() {
    let shop_server = Server::start().await;
    let pay_server = Server::start().await;
    pay_server.page("/pay.html", PAY_HTML);
    let url = shop_server.page("/checkout.html", &checkout_html(&pay_server.other_origin("/pay.html")));

    run_case(&url, "#pay >> frame >> text=Pay now", "checkout", "paid", false, 6).await;
}
