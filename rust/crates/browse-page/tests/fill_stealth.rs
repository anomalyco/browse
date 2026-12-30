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

    // Short single-line textareas are clicked and typed; date and range use real keys/clicks, color is set directly.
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

    assert_eq!(report["notes"]["value"], "hello", "notes: {report}");
    assert_eq!(report["notes"]["keys"], 5, "textarea typed char-by-char: {report}");
    assert_eq!(report["notes"]["clicks"], 1, "textarea clicked to focus: {report}");

    assert_eq!(report["color"]["value"], "#ff0000", "color: {report}");
    assert_eq!(report["color"]["keys"], 0, "color must not be typed key-by-key: {report}");
    assert_eq!(report["color"]["clicks"], 0, "color must not be clicked: {report}");

    assert_eq!(report["date"]["value"], "2026-12-23", "date: {report}");
    assert!(report["date"]["keys"].as_u64().unwrap() >= 8, "date typed via spinbutton keys: {report}");
    assert_eq!(report["date"]["clicks"], 0, "date is focused without clicking its picker: {report}");

    assert_eq!(report["range"]["value"], "75", "range: {report}");
    assert_eq!(report["range"]["clicks"], 1, "range clicked on its track: {report}");

    // Mixed ASCII/non-ASCII replaces via Ctrl/Meta+a (2 keydowns) and types mapped ASCII keys (6), inserting only ä/ö.
    h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys = '0'" })).await;
    h.ok("fill", json!({ "selector": "#plain", "value": "pässwörd" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').value" })).await, r#""pässwörd""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys" })).await, r#""8""#);

    // >64-char values still select existing text with Ctrl/Meta+a (2 keydowns), then insert the body via insertText.
    h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys = '0'" })).await;
    let long = "a".repeat(80);
    h.ok("fill", json!({ "selector": "#plain", "value": long })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').value.length" })).await, "80");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('plain').dataset.keys" })).await, r#""2""#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_clicks_selects_all_clears_with_backspace_and_types_mixed_text() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/fill-events",
        r#"<!doctype html>
<input id="replace" type="text" value="initial">
<input id="clear" type="text" value="remove">
<input id="accent" type="text">
<textarea id="area"></textarea>
<input id="long" type="text">
<div id="ce" contenteditable="true" style="min-width:120px;min-height:24px;border:1px solid"></div>
<script>
  window.events = {};
  for (const el of document.querySelectorAll('input, textarea, [contenteditable]')) {
    const rec = { clicks: 0, keys: [] };
    window.events[el.id] = rec;
    el.addEventListener('click', (e) => { if (e.isTrusted) rec.clicks += 1; });
    el.addEventListener('keydown', (e) => {
      if (e.isTrusted) rec.keys.push({ key: e.key, mod: e.ctrlKey || e.metaKey });
    });
  }
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("fill", json!({ "selector": "#replace", "value": "hi" })).await;
    h.ok("fill", json!({ "selector": "#clear", "value": "" })).await;
    h.ok("fill", json!({ "selector": "#accent", "value": "José" })).await;
    h.ok("fill", json!({ "selector": "#area", "value": "hello" })).await;
    h.ok("fill", json!({ "selector": "#long", "value": "x".repeat(80) })).await;
    h.ok("fill", json!({ "selector": "#ce", "value": "ok" })).await;

    let report: serde_json::Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "({ values: { replace: document.getElementById('replace').value, clear: document.getElementById('clear').value, accent: document.getElementById('accent').value, area: document.getElementById('area').value, longLen: document.getElementById('long').value.length, ce: document.getElementById('ce').textContent }, events: window.events })",
                "world": "main"
            }),
        )
        .await,
    )
    .unwrap();

    // Replace: click + Ctrl/Meta+a (lowercase) before typing h, i.
    assert_eq!(report["values"]["replace"], "hi", "{report}");
    assert_eq!(report["events"]["replace"]["clicks"], 1, "{report}");
    let replace_keys = report["events"]["replace"]["keys"].as_array().unwrap();
    let select_all_pos = replace_keys.iter().position(|k| k["key"] == "a" && k["mod"] == true);
    let h_pos = replace_keys.iter().position(|k| k["key"] == "h" && k["mod"] == false);
    let i_pos = replace_keys.iter().position(|k| k["key"] == "i" && k["mod"] == false);
    assert!(select_all_pos.is_some() && select_all_pos < h_pos && h_pos < i_pos, "replace keys: {replace_keys:?}");

    // Clear: click + Ctrl/Meta+a + Backspace (never forward Delete).
    assert_eq!(report["values"]["clear"], "", "{report}");
    assert_eq!(report["events"]["clear"]["clicks"], 1, "{report}");
    let clear_keys = report["events"]["clear"]["keys"].as_array().unwrap();
    assert!(clear_keys.iter().any(|k| k["key"] == "a" && k["mod"] == true), "clear keys: {clear_keys:?}");
    assert!(clear_keys.iter().any(|k| k["key"] == "Backspace" && k["mod"] == false), "clear keys: {clear_keys:?}");
    assert!(!clear_keys.iter().any(|k| k["key"] == "Delete"), "clear keys: {clear_keys:?}");

    // Mixed ASCII/non-ASCII: click + real keydowns for J, o, s + full value "José".
    assert_eq!(report["values"]["accent"], "José", "{report}");
    assert_eq!(report["events"]["accent"]["clicks"], 1, "{report}");
    let accent_chars: Vec<&str> = report["events"]["accent"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|k| k["key"].as_str())
        .filter(|k| *k != "Shift")
        .collect();
    assert_eq!(accent_chars, vec!["J", "o", "s"], "{report}");

    // Textarea: click + keydowns for h, e, l, l, o.
    assert_eq!(report["values"]["area"], "hello", "{report}");
    assert_eq!(report["events"]["area"]["clicks"], 1, "{report}");
    let area_keys: Vec<&str> = report["events"]["area"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|k| k["key"].as_str())
        .collect();
    assert_eq!(area_keys, vec!["h", "e", "l", "l", "o"], "{report}");

    // Empty >64-char input: still clicked to focus, inserted without per-character keydowns.
    assert_eq!(report["values"]["longLen"], 80, "{report}");
    assert_eq!(report["events"]["long"]["clicks"], 1, "{report}");
    assert_eq!(report["events"]["long"]["keys"], json!([]), "{report}");

    // Short single-line contenteditable: click + keydowns for o, k.
    assert_eq!(report["values"]["ce"], "ok", "{report}");
    assert_eq!(report["events"]["ce"]["clicks"], 1, "{report}");
    let ce_keys: Vec<&str> = report["events"]["ce"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|k| k["key"].as_str())
        .collect();
    assert_eq!(ce_keys, vec!["o", "k"], "{report}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_replaces_when_select_all_shortcut_is_prevented() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/prevent-select-all",
        r#"<!doctype html>
<input id="email" type="email" value="old@example.com">
<input id="num" type="number" value="999">
<input id="text" type="text" value="stale">
<div id="ce" contenteditable="true" style="min-width:120px;min-height:24px;border:1px solid">a<br>bc</div>
<script>
  window.blocked = { email: 0, num: 0, text: 0, ce: 0 };
  for (const el of document.querySelectorAll('input')) {
    el.addEventListener('keydown', (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
        e.preventDefault();
        window.blocked[el.id] += 1;
      }
    });
  }
  const ce = document.getElementById('ce');
  ce.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
      e.preventDefault();
      window.blocked.ce += 1;
      // Select "a" through "b": toString() is "a\nb" (same length as textContent "abc"), leaving "c" unselected.
      const range = document.createRange();
      range.setStart(ce.firstChild, 0);
      range.setEnd(ce.lastChild, 1);
      const sel = window.getSelection();
      sel.removeAllRanges();
      sel.addRange(range);
    }
  });
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("fill", json!({ "selector": "#email", "value": "new@b.co" })).await;
    h.ok("fill", json!({ "selector": "#num", "value": "42" })).await;
    h.ok("fill", json!({ "selector": "#text", "value": "fresh" })).await;
    h.ok("fill", json!({ "selector": "#ce", "value": "done" })).await;

    let report: serde_json::Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "({ email: document.getElementById('email').value, num: document.getElementById('num').value, text: document.getElementById('text').value, ce: document.getElementById('ce').textContent, blocked: window.blocked })",
                "world": "main"
            }),
        )
        .await,
    )
    .unwrap();

    assert_eq!(report["email"], "new@b.co", "{report}");
    assert_eq!(report["num"], "42", "{report}");
    assert_eq!(report["text"], "fresh", "{report}");
    assert_eq!(report["ce"], "done", "{report}");
    assert_eq!(report["blocked"], json!({ "email": 1, "num": 1, "text": 1, "ce": 1 }), "{report}");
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
