//! fill and click reach an editor far taller than the scroll box around it (#776), against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fill_reaches_a_tall_editor_in_a_short_scroll_box() {
    for human in [false, true] {
        let Some(h) = Harness::start(human).await else {
            eprintln!("no Chromium found; skipping");
            return;
        };
        let url = h.server.page(
            "/editor",
            r#"<!doctype html><h1>Edit notes</h1>
<div style="height:200px;overflow:auto;border:1px solid"><div id=notes contenteditable role=textbox aria-label=Notes></div></div>
<script>notes.innerHTML = Array.from({ length: 100 }, (_, i) => `<div>line ${i + 1}</div>`).join('')</script>"#,
        );
        h.ok("navigate", json!({ "url": url })).await;
        h.ok("click", json!({ "selector": "#notes", "timeout": 2000 })).await;
        h.ok("fill", json!({ "selector": "#notes", "value": "new", "timeout": 2000 })).await;
        let read = h.ok("eval", json!({ "expression": "document.querySelector('#notes').textContent" })).await;
        assert_eq!(read, "\"new\"", "human input {human}");
    }
}
