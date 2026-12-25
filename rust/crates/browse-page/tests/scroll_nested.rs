//! A wheel scroll over an element inside a scrollable list moves the list once, against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_over_a_row_moves_its_list_once() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/list",
        r#"<!doctype html><div id="list" style="height:200px;overflow:auto"></div><div style="height:3000px">More page</div>
<script>for (let i = 1; i <= 100; i++) list.insertAdjacentHTML("beforeend", `<p id="row${i}">Row ${i}</p>`)</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("scroll", json!({ "selector": "#row2", "deltaY": 300 })).await;
    let moved = h.ok("eval", json!({ "expression": "[document.getElementById('list').scrollTop, scrollY]" })).await;
    assert_eq!(moved, "[300,0]", "the list moves by deltaY, not twice");
}
