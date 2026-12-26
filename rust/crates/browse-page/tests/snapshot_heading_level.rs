//! The compact snapshot's heading levels for role=heading elements, against a real headless Chromium (skipped when
//! none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn role_heading_uses_its_own_aria_level() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page(
        "/headings",
        r#"<!doctype html><title>Pizza</title><h1>Pizza</h1>
<div role="heading" aria-level="3">Sauce</div><p>Tomato</p>
<div role="heading" aria-level="3">Crust</div><p>Thin</p>
<div role="heading">Toppings</div>"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let indent = |needle: &str| snapshot.lines().find(|l| l.contains(needle)).map(|l| l.len() - l.trim_start().len());
    assert!(snapshot.contains("- heading \"Sauce\" [level=3]"), "{snapshot}");
    assert!(snapshot.contains("- heading \"Crust\" [level=3]"), "{snapshot}");
    assert_eq!(indent("\"Sauce\""), indent("\"Crust\""), "sibling headings sit side by side: {snapshot}");
    // Without aria-level, a role=heading element is level 2, as in the aria snapshot.
    assert!(snapshot.contains("- heading \"Toppings\" [level=2]"), "{snapshot}");
}
