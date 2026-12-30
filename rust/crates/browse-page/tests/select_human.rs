//! Human-input `select` and `fill` on `<select>` emit trusted keyboard and change events, including when options
//! share a leading letter, against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::{Value, json};
use support::Harness;

/// Whether the running Chromium supports `select:open` (Chromium 133+), asserting support on 133+ so the popup
/// keyboard assertions cannot silently pass on newer browsers.
async fn supports_select_open(h: &Harness) -> bool {
    let probe: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": r#"(() => { const m = navigator.userAgent.match(/(?:Headless)?Chrome\/(\d+)/); const major = m ? Number(m[1]) : 0; let supported = false; try { document.createElement('select').matches(':open'); supported = true; } catch {} return { major, supported }; })()"#
            }),
        )
        .await,
    )
    .unwrap();
    let major = probe["major"].as_u64().unwrap_or(0);
    let supported = probe["supported"].as_bool().expect("supported bool");
    if major >= 133 {
        assert!(supported, "expected Chromium {major} to support select:open: {probe}");
    }
    supported
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_and_colliding_prefix_select_emit_trusted_changes() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/selects",
        r#"<!doctype html>
<select id="letter">
  <option value="a">Alpha</option>
  <option value="b">Bravo</option>
</select>
<select id="country">
  <option value="us">United States</option>
  <option value="gb">United Kingdom</option>
  <option value="ua">Ukraine</option>
</select>
<select id="locked" disabled>
  <option value="a">Alpha</option>
  <option value="b">Bravo</option>
</select>
<script>
  window.log = {};
  for (const el of document.querySelectorAll('select')) {
    const rec = { inputs: [], changes: [], keys: [] };
    window.log[el.id] = rec;
    el.addEventListener('input', (e) => rec.inputs.push({ value: el.value, trusted: e.isTrusted }));
    el.addEventListener('change', (e) => rec.changes.push({ value: el.value, trusted: e.isTrusted }));
    el.addEventListener('keydown', (e) => { if (e.isTrusted) rec.keys.push(e.key); });
  }
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let filled = h.json("fill", json!({ "selector": "#letter", "value": "Bravo" })).await;
    assert_eq!(filled["filled"][0]["selected"], json!(["b"]), "{filled}");

    let selected = h.json("select", json!({ "selector": "#country", "values": ["Ukraine"] })).await;
    assert_eq!(selected["selected"], json!(["ua"]), "{selected}");

    let error = h.err("fill", json!({ "selector": "#locked", "value": "Bravo", "timeout": 300 })).await;
    assert!(error.contains("disabled"), "{error}");

    let report: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "({ letter: document.getElementById('letter').value, country: document.getElementById('country').value, locked: document.getElementById('locked').value, log: window.log })",
                "world": "main"
            }),
        )
        .await,
    )
    .unwrap();

    assert_eq!(report["letter"], "b", "{report}");
    assert_eq!(report["log"]["letter"]["changes"], json!([{ "value": "b", "trusted": true }]), "{report}");
    assert_eq!(report["log"]["letter"]["inputs"], json!([{ "value": "b", "trusted": true }]), "{report}");

    assert_eq!(report["country"], "ua", "{report}");
    let expect_popup = !cfg!(target_os = "macos") && supports_select_open(&h).await;
    let keys = report["log"]["country"]["keys"].as_array().expect("country keys array");
    if expect_popup {
        assert_eq!(report["log"]["country"]["changes"], json!([{ "value": "ua", "trusted": true }]), "{report}");
        assert!(keys.contains(&json!("ArrowDown")), "expected Alt+ArrowDown to open popup: {report}");
    } else {
        // macOS and browsers without `select:open` avoid opening the popup and fall back to selectOptions without
        // intermediate changes.
        assert_eq!(report["log"]["country"]["changes"], json!([{ "value": "ua", "trusted": false }]), "{report}");
        assert!(!keys.contains(&json!("ArrowDown")), "unexpected Alt+ArrowDown without popup support: {report}");
    }

    assert_eq!(report["locked"], "a", "{report}");
    assert_eq!(report["log"]["locked"]["changes"], json!([]), "{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn colliding_prefix_jump_menu_navigates_only_to_target() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/done", "<!doctype html><title>Done</title><h1>Done</h1>");
    let url = h.server.page(
        "/jump",
        r#"<!doctype html><title>Country</title>
<select id="country" onchange="location='/done?' + this.value + '&trusted=' + event.isTrusted">
  <option value="us">United States</option>
  <option value="gb">United Kingdom</option>
  <option value="ua">Ukraine</option>
</select>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let result = h.json("select", json!({ "selector": "#country", "values": ["Ukraine"] })).await;
    assert_eq!(result["selected"], json!(["ua"]), "{result}");
    assert_eq!(result["navigated"], json!(true), "{result}");
    let href = h.ok("eval", json!({ "expression": "location.pathname + location.search" })).await;
    let expect_popup = !cfg!(target_os = "macos") && supports_select_open(&h).await;
    let expected = if expect_popup {
        r#""/done?ua&trusted=true""#
    } else {
        r#""/done?ua&trusted=false""#
    };
    assert_eq!(href, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn colliding_prefix_jump_menu_falls_back_when_popup_open_is_prevented() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page(
        "/done-blocked",
        r#"<!doctype html><title>Done</title><h1>Done</h1>
<script>
  window.leaked = [];
  window.addEventListener('keydown', (e) => window.leaked.push(e.key));
</script>"#,
    );
    let url = h.server.page(
        "/jump-blocked",
        r#"<!doctype html><title>Country</title>
<select id="country">
  <option value="us">United States</option>
  <option value="gb">United Kingdom</option>
  <option value="ua">Ukraine</option>
</select>
<script>
  const keys = [];
  const el = document.getElementById('country');
  window.addEventListener('keydown', (e) => {
    keys.push(e.key);
    if (e.altKey && e.key === 'ArrowDown') e.preventDefault();
  });
  el.addEventListener('change', (e) => {
    location = '/done-blocked?v=' + el.value + '&trusted=' + e.isTrusted + '&keys=' + encodeURIComponent(keys.join(','));
  });
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let result = h.json("select", json!({ "selector": "#country", "values": ["Ukraine"] })).await;
    assert_eq!(result["selected"], json!(["ua"]), "{result}");
    assert_eq!(result["navigated"], json!(true), "{result}");

    let report: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "(() => { const p = new URLSearchParams(location.search); const k = p.get('keys'); return { path: location.pathname, v: p.get('v'), trusted: p.get('trusted'), keys: k ? k.split(',') : [], leaked: window.leaked || [] }; })()",
                "world": "main"
            }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(report["path"], "/done-blocked", "{report}");
    assert_eq!(report["v"], "ua", "{report}");
    assert_eq!(report["trusted"], "false", "{report}");
    let keys = report["keys"].as_array().expect("keys array");
    for forbidden in ["u", "k", "Enter", "Escape"] {
        assert!(!keys.contains(&json!(forbidden)), "unexpected key {forbidden}: {report}");
    }
    let expect_popup = !cfg!(target_os = "macos") && supports_select_open(&h).await;
    if expect_popup {
        assert!(keys.contains(&json!("ArrowDown")), "expected Alt+ArrowDown attempt: {report}");
    } else {
        assert!(!keys.contains(&json!("ArrowDown")), "unexpected Alt+ArrowDown without popup support: {report}");
    }
    assert_eq!(report["leaked"], json!([]), "keys leaked onto destination page: {report}");
}
