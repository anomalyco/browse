//! Typed fill() on sensitive/login fields vs fast insertText on ordinary fields, against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const FORM_HTML: &str = r#"<!doctype html>
<form>
  <input id="plain" type="text">
  <input id="email" type="email" value="old@example.com">
  <input id="pw" type="password" value="oldpw">
  <input id="otp" type="text" autocomplete="one-time-code">
  <input id="user" type="text" autocomplete="username">
</form>
<script>
  for (const el of document.querySelectorAll('input')) {
    el.dataset.keys = '0';
    el.dataset.clicks = '0';
    el.dataset.beforeInputs = '0';
    el.addEventListener('keydown', (e) => { if (e.isTrusted) el.dataset.keys = String(Number(el.dataset.keys) + 1); });
    el.addEventListener('beforeinput', () => { el.dataset.beforeInputs = String(Number(el.dataset.beforeInputs) + 1); });
    el.addEventListener('click', (e) => { if (e.isTrusted) el.dataset.clicks = String(Number(el.dataset.clicks) + 1); });
  }
</script>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_fill_types_login_fields_and_keeps_ordinary_fills_instant() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/login", FORM_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    // Login/sensitive fields (email, password, OTP, username) are clicked and typed key-by-key.
    let email_out = h.json("fill", json!({ "selector": "#email", "value": "ada@example.com" })).await;
    assert_eq!(email_out["filled"][0]["value"], "ada@example.com", "email is not redacted");

    let pw_out = h.json("fill", json!({ "selector": "#pw", "value": "S3cr3t!" })).await;
    assert_eq!(pw_out["filled"][0]["value"], "[hidden: 7 characters]", "password stays redacted");

    h.ok("fill", json!({ "selector": "#otp", "value": "482910" })).await;
    h.ok("fill", json!({ "selector": "#user", "value": "ada" })).await;

    // Ordinary text inputs stay on the fast insertText path (zero keydowns).
    h.ok("fill", json!({ "selector": "#plain", "value": "ordinary text" })).await;

    let report: serde_json::Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "Object.fromEntries(Array.from(document.querySelectorAll('input'), (el) => [el.id, { value: el.value, keys: Number(el.dataset.keys), clicks: Number(el.dataset.clicks), beforeInputs: Number(el.dataset.beforeInputs) }]))"
            }),
        )
        .await,
    )
    .unwrap();

    assert_eq!(report["email"]["value"], "ada@example.com");
    assert_eq!(report["pw"]["value"], "S3cr3t!");
    assert_eq!(report["otp"]["value"], "482910");
    assert_eq!(report["user"]["value"], "ada");
    assert_eq!(report["plain"]["value"], "ordinary text");

    // '@' requires Shift + Digit2, so 15 chars = 16 keydowns (15 chars + 1 Shift).
    assert!(report["email"]["keys"].as_u64().unwrap() >= 15, "email typed char-by-char: {report}");
    assert_eq!(report["email"]["beforeInputs"], 15, "email fired beforeinput per char: {report}");
    assert_eq!(report["email"]["clicks"], 1);
    assert!(report["pw"]["keys"].as_u64().unwrap() >= 7, "password typed with shift+chars: {report}");
    assert_eq!(report["pw"]["beforeInputs"], 7);
    assert_eq!(report["pw"]["clicks"], 1);
    assert_eq!(report["otp"]["keys"], 6);
    assert_eq!(report["user"]["keys"], 3);
    assert_eq!(report["plain"]["keys"], 0, "ordinary text stays instant insertText");
    assert_eq!(report["plain"]["clicks"], 0);

    // Non-ASCII and >64-char values on password fall back cleanly to insertText.
    h.ok("eval", json!({ "expression": "document.getElementById('pw').dataset.keys = '0'" })).await;
    h.ok("fill", json!({ "selector": "#pw", "value": "pässwörd" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').value" })).await, r#""pässwörd""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').dataset.keys" })).await, r#""0""#);

    let long_pw = "a".repeat(80);
    h.ok("fill", json!({ "selector": "#pw", "value": long_pw })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').value.length" })).await, "80");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').dataset.keys" })).await, r#""0""#);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_human_fill_keeps_login_fields_instant() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/login-fast", FORM_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("fill", json!({ "selector": "#pw", "value": "S3cr3t!" })).await;
    h.ok("fill", json!({ "selector": "#email", "value": "ada@example.com" })).await;

    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').value" })).await, r#""S3cr3t!""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('email').value" })).await, r#""ada@example.com""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('pw').dataset.keys" })).await, r#""0""#);
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('email').dataset.keys" })).await, r#""0""#);
}
