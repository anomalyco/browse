//! A select whose change opens a dialog still returns a result that matches select's output schema, with the open
//! dialog in it, against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dialog_opened_by_select_is_reported_within_its_schema() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/plan",
        r#"<!doctype html><title>Plan</title>
<select id="plan" onchange="alert('Plan: ' + this.value)"><option value="a">Annual</option><option value="m">Monthly</option></select>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let selected = h.json("select", json!({ "selector": "#plan", "values": "m" })).await;
    assert_eq!(selected["dialog"]["message"], "Plan: m", "{selected}");
    h.ok("dialog", json!({ "action": "accept" })).await;
    let value = h.ok("eval", json!({ "expression": "document.getElementById('plan').value" })).await;
    assert_eq!(value, "\"m\"");
}
