//! Typed fill() on short single-line text inputs vs insertText/value-set fallbacks, against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const FORM_HTML: &str = r#"<!doctype html>
<form>
  <input id="plain" type="text">
  <input id="tel" type="tel">
  <input id="masked" type="tel" autocomplete="tel-national">
  <input id="search" type="search">
  <input id="email" type="email" value="old@example.com">
  <input id="pw" type="password" value="oldpw">
  <input id="otp" type="text" autocomplete="one-time-code">
  <input id="num" type="number">
  <input id="date" type="date">
  <input id="color" type="color">
  <input id="range" type="range" min="0" max="100" value="10">
  <textarea id="notes"></textarea>
</form>
<script>
  for (const el of document.querySelectorAll('input, textarea')) {
    el.dataset.keys = '0';
    el.dataset.clicks = '0';
    el.dataset.beforeInputs = '0';
    el.addEventListener('keydown', (e) => { if (e.isTrusted) el.dataset.keys = String(Number(el.dataset.keys) + 1); });
    el.addEventListener('beforeinput', () => { el.dataset.beforeInputs = String(Number(el.dataset.beforeInputs) + 1); });
    el.addEventListener('click', (e) => { if (e.isTrusted) el.dataset.clicks = String(Number(el.dataset.clicks) + 1); });
  }
  const masked = document.getElementById('masked');
  let sawKeyDown = false;
  masked.addEventListener('keydown', (e) => { if (e.isTrusted && /^\d$/.test(e.key)) sawKeyDown = true; });
  masked.addEventListener('input', () => {
    if (!sawKeyDown) return;
    sawKeyDown = false;
    const d = masked.value.replace(/\D/g, '').slice(0, 10);
    masked.value = d.length > 6 ? `(${d.slice(0, 3)}) ${d.slice(3, 6)}-${d.slice(6)}` : d.length > 3 ? `(${d.slice(0, 3)}) ${d.slice(3)}` : d;
  });
</script>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_types_short_text_inputs_and_skips_non_text_and_fallbacks() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/form", FORM_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    // All short single-line text inputs are clicked and typed key-by-key, regardless of type or autocomplete.
    let email_out = h.json("fill", json!({ "selector": "#email", "value": "a@b.co" })).await;
    assert_eq!(email_out["filled"][0]["value"], "a@b.co", "email is not redacted");

    let pw_out = h.json("fill", json!({ "selector": "#pw", "value": "S3cr3t!" })).await;
    assert_eq!(pw_out["filled"][0]["value"], "[hidden: 7 characters]", "password stays redacted");

    let otp_out = h.json("fill", json!({ "selector": "#otp", "value": "482910" })).await;
    assert_eq!(otp_out["filled"][0]["value"], "[hidden: 6 characters]", "OTP stays redacted");

    h.ok("fill", json!({ "selector": "#plain", "value": "hi there" })).await;
    h.ok("fill", json!({ "selector": "#tel", "value": "+1 (555) 123-4567" })).await;
    h.ok("fill", json!({ "selector": "#masked", "value": "5551234567" })).await;
    h.ok("fill", json!({ "selector": "#search", "value": "rust" })).await;
    h.ok("fill", json!({ "selector": "#num", "value": "12.5" })).await;

    // Textareas use insertText and value-set inputs (date, color, range) are set directly without clicking or typing.
    h.ok("fill", json!({ "selector": "#notes", "value": "hello" })).await;
    h.ok("fill", json!({ "selector": "#date", "value": "2026-12-23" })).await;
    h.ok("fill", json!({ "selector": "#color", "value": "#ff0000" })).await;
    h.ok("fill", json!({ "selector": "#range", "value": "75" })).await;

    let report: serde_json::Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "Object.fromEntries(Array.from(document.querySelectorAll('input, textarea'), (el) => [el.id, { value: el.value, keys: Number(el.dataset.keys), clicks: Number(el.dataset.clicks), beforeInputs: Number(el.dataset.beforeInputs) }]))"
            }),
        )
        .await,
    )
    .unwrap();

    assert_eq!(report["email"]["value"], "a@b.co");
    assert!(report["email"]["keys"].as_u64().unwrap() >= 6, "email typed char-by-char: {report}");
    assert_eq!(report["email"]["beforeInputs"], 6);
    assert_eq!(report["email"]["clicks"], 1);

    assert_eq!(report["pw"]["value"], "S3cr3t!");
    assert!(report["pw"]["keys"].as_u64().unwrap() >= 7);
    assert_eq!(report["pw"]["beforeInputs"], 7);
    assert_eq!(report["pw"]["clicks"], 1);

    assert_eq!(report["otp"]["value"], "482910");
    assert_eq!(report["otp"]["keys"], 6);
    assert_eq!(report["otp"]["clicks"], 1);

    assert_eq!(report["plain"]["value"], "hi there");
    assert_eq!(report["plain"]["keys"], 8, "plain text input typed char-by-char: {report}");
    assert_eq!(report["plain"]["clicks"], 1);

    assert_eq!(report["tel"]["value"], "+1 (555) 123-4567");
    assert!(report["tel"]["keys"].as_u64().unwrap() >= 17, "tel typed char-by-char: {report}");
    assert_eq!(report["tel"]["beforeInputs"], 17);
    assert_eq!(report["tel"]["clicks"], 1);

    assert_eq!(report["masked"]["value"], "(555) 123-4567", "phone mask received per-digit keydowns: {report}");
    assert_eq!(report["masked"]["keys"], 10);
    assert_eq!(report["masked"]["clicks"], 1);

    assert_eq!(report["search"]["value"], "rust");
    assert_eq!(report["search"]["keys"], 4);
    assert_eq!(report["search"]["clicks"], 1);

    assert_eq!(report["num"]["value"], "12.5");
    assert_eq!(report["num"]["keys"], 4);
    assert_eq!(report["num"]["clicks"], 1);

    for (id, expected) in [("notes", "hello"), ("date", "2026-12-23"), ("color", "#ff0000"), ("range", "75")] {
        assert_eq!(report[id]["value"], expected, "{id}: {report}");
        assert_eq!(report[id]["keys"], 0, "{id} must not be typed key-by-key: {report}");
        assert_eq!(report[id]["clicks"], 0, "{id} must not be clicked: {report}");
    }

    // Non-ASCII and >64-char values fall back cleanly to insertText.
    h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys = '0'" })).await;
    h.ok("fill", json!({ "selector": "#plain", "value": "pässwörd" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').value" })).await, r#""pässwörd""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys" })).await, r#""0""#);

    let long = "a".repeat(80);
    h.ok("fill", json!({ "selector": "#plain", "value": long })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').value.length" })).await, "80");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys" })).await, r#""0""#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_human_fill_keeps_inputs_instant() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/form-fast", FORM_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    for (selector, value) in [("#pw", "S3cr3t!"), ("#email", "ada@example.com"), ("#tel", "+1 (555) 123-4567"), ("#plain", "hi there")] {
        h.ok("fill", json!({ "selector": selector, "value": value })).await;
        let id = &selector[1..];
        assert_eq!(h.ok("eval", json!({ "expression": format!("document.getElementById('{id}').value") })).await, serde_json::to_string(value).unwrap());
        assert_eq!(h.ok("eval", json!({ "expression": format!("document.getElementById('{id}').dataset.keys") })).await, r#""0""#);
        assert_eq!(h.ok("eval", json!({ "expression": format!("document.getElementById('{id}').dataset.clicks") })).await, r#""0""#);
    }
}
