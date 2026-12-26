//! select with human-like input on a jump menu whose change handler navigates: the key press lands and the result
//! reports the navigation instead of an error, against a real headless Chromium (skipped when none is installed; set
//! BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn select_reports_navigation_from_a_jump_menu() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/done", "<!doctype html><title>Done</title><h1>Done</h1>");
    // Europe has a unique first letter (type-ahead); Asia minor is one ArrowDown away from Asia.
    let typeahead = h.server.page(
        "/typeahead",
        r#"<!doctype html><title>Pick a region</title><select id="region" onchange="location='/done?'+this.value">
<option value="a">Asia</option><option value="e">Europe</option><option value="o">Oceania</option></select>"#,
    );
    let arrow = h.server.page(
        "/arrow",
        r#"<!doctype html><title>Pick a region</title><select id="region" onchange="location='/done?'+this.value">
<option value="a">Asia</option><option value="e">Asia minor</option><option value="o">Asia major</option></select>"#,
    );
    for url in [typeahead, arrow] {
        h.ok("navigate", json!({ "url": url })).await;
        let result = h.json("select", json!({ "selector": "#region", "values": ["e"] })).await;
        assert_eq!(result["selected"], json!(["e"]), "{result}");
        assert_eq!(result["navigated"], json!(true), "{result}");
        let href = h.ok("eval", json!({ "expression": "location.pathname + location.search" })).await;
        assert_eq!(href, r#""/done?e""#);
    }
}
