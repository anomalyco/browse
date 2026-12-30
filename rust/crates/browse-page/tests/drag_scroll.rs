//! drag to a target that has to be scrolled into view presses the source, not whatever scrolled under its old spot
//! (#773), against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

/// A 50px spacer, then 20 rows of 100px: row n spans 50 + (n - 1) * 100 to 50 + n * 100. The title names the row
/// pressed and the row released over.
const LIST: &str = r#"<!doctype html><title>idle</title><style>body{margin:0}.t{height:100px;box-sizing:border-box;border:1px solid;user-select:none}</style>
<div style="height:50px"></div><div id="list"></div><script>
for (let i = 1; i <= 20; i++) list.insertAdjacentHTML('beforeend', `<div class="t" id="t${i}">Task ${i}</div>`)
let from
list.onmousedown = (e) => { from = e.target }
document.onmouseup = (e) => { if (from) document.title = `moved ${from.id} onto ${e.target.id}`; from = null }
</script>"#;

async fn drags(human: bool) {
    let Some(h) = Harness::start(human).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/list", LIST);
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("emulate", json!({ "viewport": { "width": 800, "height": 600 } })).await;

    // Task 6 (550 to 650) is cut off at the bottom; centering it scrolls Task 2 out of view, but both fit on screen.
    let dragged = h.json("drag", json!({ "from": "#t2", "to": "#t6" })).await;
    assert!(dragged["from"].as_str().unwrap().contains("Task 2"), "{dragged}");
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"moved t2 onto t6\"");

    // Task 2 and Task 20 never fit on screen together: the drag fails and nothing is pressed.
    h.ok("navigate", json!({ "url": url })).await;
    let error = h.err("drag", json!({ "from": "#t2", "to": "#t20" })).await;
    assert!(error.contains("don't fit on screen together"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"idle\"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drag_presses_the_source_after_scrolling_to_the_target() {
    drags(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drag_presses_the_source_after_scrolling_to_the_target_with_human_input() {
    drags(true).await;
}
