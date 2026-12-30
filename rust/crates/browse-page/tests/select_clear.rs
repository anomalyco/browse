//! select clears a multiple select without picking an option whose value is "undefined", against a real headless
//! Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn select_leaves_an_undefined_valued_option_alone() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/form",
        r#"<!doctype html><form><select id="states" name="state" multiple>
<option value="undefined">Undefined</option><option value="a">Approved</option><option value="r">Rejected</option>
</select></form>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let form = json!({ "expression": "JSON.stringify(new FormData(document.querySelector('form')).getAll('state'))" });

    let selected = h.json("select", json!({ "selector": "#states", "values": ["a", "r"], "by": "value" })).await;
    assert_eq!(selected["selected"], json!(["a", "r"]), "{selected}");
    assert_eq!(h.ok("eval", form.clone()).await, r#""[\"a\",\"r\"]""#);

    let cleared = h.json("select", json!({ "selector": "#states", "values": [] })).await;
    assert_eq!(cleared["selected"], json!([]), "{cleared}");
    assert_eq!(h.ok("eval", form).await, r#""[]""#);
}
