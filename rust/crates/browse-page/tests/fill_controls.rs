//! Human-input `fill` on `<input type="range">` and temporal inputs (`date`, `time`) emits trusted `input` and
//! `change` events against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::{Value, json};
use support::Harness;

const CONTROLS_HTML: &str = r##"<!doctype html>
<style>
  body { margin: 16px; }
  label { display: block; margin: 8px 0; }
  input[type="range"] { width: 200px; }
</style>
<form>
  <label>Range <input id="range-basic" type="range" min="0" max="100" value="10"></label>
  <label>Step <input id="range-step" type="range" min="0" max="100" step="5" value="20"></label>
  <label>Signed <input id="range-signed" type="range" min="-10" max="10" value="0"></label>
  <label>Same <input id="range-same" type="range" min="0" max="100" value="40"></label>
  <label>Bad range <input id="range-bad" type="range" min="0" max="100" value="25"></label>
  <label>Date <input id="date-in" type="date"></label>
  <label>Date clear <input id="date-clear" type="date" value="2025-07-04"></label>
  <label>Date disabled <input id="date-disabled" type="date" value="2025-01-01" disabled></label>
  <label>Date readonly <input id="date-readonly" type="date" value="2025-01-02" readonly></label>
  <label>Time PM <input id="time-pm" type="time"></label>
  <label>Time AM <input id="time-am" type="time"></label>
  <label>Color <input id="color-in" type="color" value="#000000"></label>
  <button id="blur-sink" type="button">Done</button>
</form>
<script>
  window.events = {};
  for (const el of document.querySelectorAll('input')) {
    const rec = { inputs: [], changes: [] };
    window.events[el.id] = rec;
    el.addEventListener('input', (e) => rec.inputs.push({ value: el.value, trusted: e.isTrusted }));
    el.addEventListener('change', (e) => rec.changes.push({ value: el.value, trusted: e.isTrusted }));
  }
</script>"##;

async fn read_report(h: &Harness) -> Value {
    serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "({ values: Object.fromEntries(Array.from(document.querySelectorAll('input'), (el) => [el.id, el.value])), events: window.events })",
                "world": "main"
            }),
        )
        .await,
    )
    .unwrap()
}

fn assert_all_trusted(report: &Value, id: &str, expected: &str, require_events: bool) {
    assert_eq!(report["values"][id], expected, "{id} value: {report}");
    let inputs = report["events"][id]["inputs"].as_array().expect("inputs array");
    let changes = report["events"][id]["changes"].as_array().expect("changes array");
    if require_events {
        assert!(!inputs.is_empty(), "{id} expected at least one input event: {report}");
        assert!(!changes.is_empty(), "{id} expected at least one change event: {report}");
    } else {
        assert!(inputs.is_empty(), "{id} expected no input events: {report}");
        assert!(changes.is_empty(), "{id} expected no change events: {report}");
    }
    let untrusted_inputs = inputs.iter().filter(|e| e["trusted"] != true).count();
    let untrusted_changes = changes.iter().filter(|e| e["trusted"] != true).count();
    assert_eq!(untrusted_inputs, 0, "{id} saw untrusted input events: {inputs:?}");
    assert_eq!(untrusted_changes, 0, "{id} saw untrusted change events: {changes:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_range_and_temporal_emit_only_trusted_events() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/controls", CONTROLS_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    // Range inputs: basic, stepped, signed min/max, already-at-value, and invalid value error.
    h.ok("fill", json!({ "selector": "#range-basic", "value": "73" })).await;
    h.ok("fill", json!({ "selector": "#range-step", "value": "65" })).await;
    h.ok("fill", json!({ "selector": "#range-signed", "value": "-7" })).await;
    h.ok("fill", json!({ "selector": "#range-same", "value": "40" })).await;
    let bad_range = h.err("fill", json!({ "selector": "#range-bad", "value": "not-a-number" })).await;
    assert!(bad_range.contains("Malformed value"), "unexpected range error: {bad_range}");

    // Date inputs: initial fill, overwrite while already focused on the last segment, clear, invalid, disabled, readonly.
    h.ok("fill", json!({ "selector": "#date-in", "value": "2026-05-15" })).await;
    let mid = read_report(&h).await;
    assert_eq!(mid["values"]["date-in"], "2026-05-15", "{mid}");
    h.ok("fill", json!({ "selector": "#date-in", "value": "2026-12-03" })).await;
    h.ok("fill", json!({ "selector": "#date-clear", "value": "" })).await;

    let bad_date = h.err("fill", json!({ "selector": "#date-clear", "value": "2026-02-30" })).await;
    assert!(bad_date.contains("Malformed value"), "unexpected date error: {bad_date}");
    let disabled = h.err("fill", json!({ "selector": "#date-disabled", "value": "2026-05-15", "timeout": 300 })).await;
    assert!(disabled.contains("disabled"), "unexpected disabled error: {disabled}");
    let readonly = h.err("fill", json!({ "selector": "#date-readonly", "value": "2026-05-15", "timeout": 300 })).await;
    assert!(readonly.contains("read-only"), "unexpected readonly error: {readonly}");

    // Time inputs: afternoon and morning values (covers both 12h AM/PM and 24h locales).
    h.ok("fill", json!({ "selector": "#time-pm", "value": "14:30" })).await;
    h.ok("fill", json!({ "selector": "#time-am", "value": "09:05" })).await;

    // Move focus off the last temporal control so any blur-committed change event has fired.
    h.ok("click", json!({ "selector": "#blur-sink" })).await;

    let report = read_report(&h).await;
    assert_all_trusted(&report, "range-basic", "73", true);
    assert_all_trusted(&report, "range-step", "65", true);
    assert_all_trusted(&report, "range-signed", "-7", true);
    assert_all_trusted(&report, "range-same", "40", false);
    assert_all_trusted(&report, "date-in", "2026-12-03", true);
    assert_all_trusted(&report, "date-clear", "", true);
    assert_all_trusted(&report, "date-disabled", "2025-01-01", false);
    assert_all_trusted(&report, "date-readonly", "2025-01-02", false);
    assert_all_trusted(&report, "time-pm", "14:30", true);
    assert_all_trusted(&report, "time-am", "09:05", true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_human_fill_and_color_keep_direct_value_set() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/controls-fast", CONTROLS_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("fill", json!({ "selector": "#range-basic", "value": "73" })).await;
    h.ok("fill", json!({ "selector": "#date-in", "value": "2026-05-15" })).await;
    h.ok("fill", json!({ "selector": "#time-pm", "value": "14:30" })).await;
    h.ok("fill", json!({ "selector": "#color-in", "value": "#ff0000" })).await;

    let report = read_report(&h).await;
    for (id, expected) in [
        ("range-basic", "73"),
        ("date-in", "2026-05-15"),
        ("time-pm", "14:30"),
        ("color-in", "#ff0000"),
    ] {
        assert_eq!(report["values"][id], expected, "{id}: {report}");
        assert_eq!(report["events"][id]["inputs"], json!([{ "value": expected, "trusted": false }]), "{id}: {report}");
        assert_eq!(report["events"][id]["changes"], json!([{ "value": expected, "trusted": false }]), "{id}: {report}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_focuses_unchanged_clears_bad_input_and_rejects_nel() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    const HTML: &str = r#"<!doctype html>
<button id="other-btn" type="button">Other</button>
<form id="f">
  <label>Range <input id="range-same" type="range" min="0" max="100" value="40"></label>
  <label>Range onfocus <input id="range-onfocus" type="range" min="0" max="100" value="40" style="width:200px" onfocus="this.value=''"></label>
  <label>Date <input id="date-same" type="date" value="2025-07-04"></label>
  <label>Date onfocus <input id="date-onfocus" type="date" value="2025-07-04" onfocus="this.value=''"></label>
  <label>Partial <input id="date-partial" type="date"></label>
  <button type="submit">Go</button>
</form>
<script>
  window.otherClicks = 0;
  window.enterTargets = [];
  window.events = {};
  document.getElementById('other-btn').addEventListener('click', () => { window.otherClicks++; });
  document.getElementById('f').addEventListener('submit', (e) => e.preventDefault());
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') window.enterTargets.push(document.activeElement ? document.activeElement.id : '');
  });
  for (const el of document.querySelectorAll('input')) {
    const rec = { inputs: [], changes: [] };
    window.events[el.id] = rec;
    el.addEventListener('input', (e) => rec.inputs.push({ value: el.value, trusted: e.isTrusted }));
    el.addEventListener('change', (e) => rec.changes.push({ value: el.value, trusted: e.isTrusted }));
  }
</script>"#;
    let url = h.server.page("/controls-edge", HTML);
    h.ok("navigate", json!({ "url": url })).await;

    // Already-equal values still move focus off an unrelated button before submit presses Enter, without firing events.
    for (id, value) in [("range-same", "40"), ("date-same", "2025-07-04")] {
        h.ok("eval", json!({ "expression": "document.getElementById('other-btn').focus(); true", "world": "main" })).await;
        h.ok("fill", json!({ "selector": format!("#{id}"), "value": value, "submit": true })).await;
        let active: Value = serde_json::from_str(
            &h.ok("eval", json!({ "expression": "({ id: document.activeElement ? document.activeElement.id : '' })", "world": "main" })).await,
        )
        .unwrap();
        assert_eq!(active["id"], id);
    }
    let state: Value = serde_json::from_str(
        &h.ok("eval", json!({ "expression": "({ otherClicks: window.otherClicks, enterTargets: window.enterTargets })", "world": "main" })).await,
    )
    .unwrap();
    assert_eq!(state["otherClicks"], 0, "{state}");
    assert_eq!(state["enterTargets"], json!(["range-same", "date-same"]), "{state}");
    let report = read_report(&h).await;
    assert_all_trusted(&report, "range-same", "40", false);
    assert_all_trusted(&report, "date-same", "2025-07-04", false);

    // An onfocus handler that clears the value must bypass the unchanged-value shortcut and still fill it.
    h.ok("fill", json!({ "selector": "#range-onfocus", "value": "40" })).await;
    h.ok("fill", json!({ "selector": "#date-onfocus", "value": "2025-07-04" })).await;
    h.ok("click", json!({ "selector": "#other-btn" })).await;
    let onfocus_report = read_report(&h).await;
    assert_all_trusted(&onfocus_report, "range-onfocus", "40", true);
    assert_all_trusted(&onfocus_report, "date-onfocus", "2025-07-04", true);

    // Partially filled date has value === "" and validity.badInput === true; clearing with "" must clear the segment.
    h.ok("eval", json!({ "expression": "document.getElementById('date-partial').focus(); true", "world": "main" })).await;
    h.ok("type", json!({ "text": "05" })).await;
    let before: Value = serde_json::from_str(
        &h.ok("eval", json!({ "expression": "(() => { const el = document.getElementById('date-partial'); return { value: el.value, badInput: el.validity.badInput }; })()", "world": "main" })).await,
    )
    .unwrap();
    assert_eq!(before, json!({ "value": "", "badInput": true }));
    h.ok("fill", json!({ "selector": "#date-partial", "value": "" })).await;
    let after: Value = serde_json::from_str(
        &h.ok("eval", json!({ "expression": "(() => { const el = document.getElementById('date-partial'); return { value: el.value, badInput: el.validity.badInput }; })()", "world": "main" })).await,
    )
    .unwrap();
    assert_eq!(after, json!({ "value": "", "badInput": false }));

    // U+0085 (NEL) is not trimmed by JS String.prototype.trim(), so both fall through and raise Malformed value.
    let nel_date = h.err("fill", json!({ "selector": "#date-partial", "value": "\u{0085}2026-05-15" })).await;
    assert!(nel_date.contains("Malformed value"), "unexpected NEL date error: {nel_date}");
    let nel_range = h.err("fill", json!({ "selector": "#range-same", "value": "\u{0085}50" })).await;
    assert!(nel_range.contains("Malformed value"), "unexpected NEL range error: {nel_range}");
}
