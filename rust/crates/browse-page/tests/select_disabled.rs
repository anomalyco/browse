//! fill and select leave a disabled `<select>` alone, against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const READ: &str = "[document.querySelector('#plan').value, document.querySelector('#plan').dataset.changed ?? null]";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_select_keeps_its_value() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let own = h.server.page(
        "/own",
        r#"<!doctype html><select disabled id="plan" onchange="this.dataset.changed=1+Number(this.dataset.changed||0)">
<option value="free">Free</option><option value="pro">Pro</option></select>"#,
    );
    let fieldset = h.server.page(
        "/fieldset",
        r#"<!doctype html><fieldset disabled><select id="plan" onchange="this.dataset.changed=1+Number(this.dataset.changed||0)">
<option value="free">Free</option><option value="pro">Pro</option></select></fieldset>"#,
    );
    for url in [own, fieldset] {
        h.ok("navigate", json!({ "url": url })).await;
        let error = h.err("fill", json!({ "selector": "#plan", "value": "pro", "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
        let error = h.err("select", json!({ "selector": "#plan", "values": ["pro"], "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
        let error = h.err("select", json!({ "selector": "#plan", "values": [], "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
        let read = h.ok("eval", json!({ "expression": READ })).await;
        assert_eq!(read, r#"["free",null]"#, "the disabled select keeps its value and sees no change event");
    }

    // A label pointing at a disabled select (by `for`, wrapping, or a nested child) is also rejected.
    let labeled = h.server.page(
        "/labeled",
        r#"<!doctype html><label id="lbl" for="plan"><span id="inner">Plan</span></label>
<select disabled id="plan" onchange="this.dataset.changed=1+Number(this.dataset.changed||0)">
<option value="free">Free</option><option value="pro">Pro</option></select>"#,
    );
    let wrapped = h.server.page(
        "/wrapped",
        r#"<!doctype html><fieldset disabled><label id="lbl"><span id="inner">Plan</span>
<select id="plan" onchange="this.dataset.changed=1+Number(this.dataset.changed||0)">
<option value="free">Free</option><option value="pro">Pro</option></select></label></fieldset>"#,
    );
    for url in [labeled, wrapped] {
        h.ok("navigate", json!({ "url": url })).await;
        let error = h.err("fill", json!({ "selector": "#lbl", "value": "pro", "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
        let error = h.err("select", json!({ "selector": "#inner", "values": ["pro"], "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
        let read = h.ok("eval", json!({ "expression": READ })).await;
        assert_eq!(read, r#"["free",null]"#, "the disabled select keeps its value and sees no change event");
    }

    // An enabled select still changes.
    let enabled = h.server.page("/enabled", r#"<!doctype html><select id="plan"><option value="free">Free</option><option value="pro">Pro</option></select>"#);
    h.ok("navigate", json!({ "url": enabled })).await;
    h.ok("select", json!({ "selector": "#plan", "values": ["pro"] })).await;
    let read = h.ok("eval", json!({ "expression": "document.querySelector('#plan').value" })).await;
    assert_eq!(read, "\"pro\"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_fieldset_select_rejects_already_selected_with_human_input() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let fieldset = h.server.page(
        "/fieldset",
        r#"<!doctype html><fieldset disabled><select id="plan" onchange="this.dataset.changed=1+Number(this.dataset.changed||0)">
<option value="free">Free</option><option value="pro">Pro</option></select></fieldset>"#,
    );
    h.ok("navigate", json!({ "url": fieldset })).await;
    for value in ["free", "pro"] {
        let error = h.err("select", json!({ "selector": "#plan", "values": [value], "timeout": 300 })).await;
        assert!(error.contains("disabled"), "{error}");
    }
    let read = h.ok("eval", json!({ "expression": READ })).await;
    assert_eq!(read, r#"["free",null]"#);
}
