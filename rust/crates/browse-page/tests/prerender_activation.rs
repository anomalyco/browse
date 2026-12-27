//! Clicking a link whose target was already prerendered via speculation rules before browse attached to the tab:
//! Chrome swaps the main frame without `Page.frameNavigated`, and the click, snapshot, eval, and next click must all
//! follow the new main frame promptly (skipped when no Chromium is installed).

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{TabDriver, TabState, ToolContext};
use serde_json::json;
use support::{Connection, Harness, Server, TabCdp, TempDir};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn click_follows_a_page_prerendered_before_attach() {
    if support::chrome_binary().is_none() {
        eprintln!("no Chromium found; skipping");
        return;
    }
    let chrome = support::launch_with_args(&["--disable-features=Prerender2MemoryControls"])
        .await
        .expect("launch Chromium");
    let server = Server::start().await;
    let done_url = server.page("/done", "<!doctype html><title>Done</title><h1>Done</h1>");
    server.page("/prerender-ready", "ok");
    let target_url = server.page(
        "/target",
        r#"<!doctype html><title>Target</title><h1>Prerendered target</h1><a id="next" href="/done">Next</a>
<script>if (document.prerendering) window.addEventListener("load", () => fetch("/prerender-ready"));</script>"#,
    );
    let start_url = server.page(
        "/start",
        r#"<!doctype html><title>Start</title>
<script type="speculationrules">{"prerender":[{"urls":["/target"],"eagerness":"immediate"}]}</script>
<a id="go" href="/target">Go</a>"#,
    );

    // Open /start without attaching a CDP session to the page target: Chromium rejects prerendering with
    // PrerenderingDisabledByDevTools while a non-tab-target session is attached, and auto-attaching through a tab
    // target creates a separate agent host for the prerendered page. Leaving the tab unattached mirrors a user tab
    // before browse lends it.
    let connection = Connection::connect(&chrome.ws).await;
    let created = connection
        .send("Target.createTarget", json!({ "url": start_url }), None)
        .await
        .expect("Target.createTarget");
    let target_id = created["targetId"].as_str().expect("targetId").to_string();
    connection
        .send("Target.activateTarget", json!({ "targetId": target_id }), None)
        .await
        .expect("Target.activateTarget");

    tokio::time::timeout(Duration::from_secs(8), server.wait_for("/prerender-ready"))
        .await
        .expect("timed out waiting for Chromium to prerender /target");

    let tab = TabCdp::attach(&connection, target_id).await;
    let files = TempDir::new("files");
    let state = Arc::new(TabState::default());
    let driver: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(tab.clone());
    let browser = browse_core::testing::SingleTabBrowser::new(driver).with_state(state.clone());
    let ctx = ToolContext { browser: Arc::new(browser), file_roots: vec![files.0.clone()] };
    let h = Harness { chrome, tab, ctx, tools: browse_page::tools(), state, server, files };

    let started = Instant::now();
    let clicked = h.json("click", json!({ "selector": "#go" })).await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "click took {elapsed:?}: {clicked}");
    assert_eq!(clicked["url"], json!(target_url), "{clicked}");
    assert_eq!(clicked["navigated"], json!(true), "{clicked}");
    assert!(clicked.get("pending").is_none(), "unexpected pending navigation: {clicked}");

    let snap = h.ok("snapshot", json!({})).await;
    assert!(snap.contains("Prerendered target"), "{snap}");
    assert!(snap.contains("Next"), "{snap}");

    let path = h.ok("eval", json!({ "expression": "location.pathname" })).await;
    assert_eq!(path, r#""/target""#);
    let activated = h.ok("eval", json!({ "expression": "performance.getEntriesByType('navigation')[0].activationStart > 0" })).await;
    assert_eq!(activated, "true", "expected prerender activation rather than a fresh navigation");

    let second = h.json("click", json!({ "selector": "#next" })).await;
    assert_eq!(second["url"], json!(done_url), "{second}");
    assert_eq!(second["navigated"], json!(true), "{second}");
}
