//! Human-input press/type on a target that isn't focused: text fields get a click first, buttons and other controls
//! only take focus, so a key doesn't activate them twice. Against a real headless Chromium (skipped when none is
//! installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const PAGE_HTML: &str = r#"<!doctype html>
<input id="other">
<button id="submit" type="button">Submit</button>
<input id="agree" type="checkbox">
<input id="name" type="text">
<script>
  const count = (el, key) => { el.dataset[key] = String(Number(el.dataset[key] || 0) + 1); };
  const submit = document.getElementById('submit');
  const name = document.getElementById('name');
  submit.addEventListener('click', () => count(submit, 'activations'));
  name.addEventListener('click', (e) => { if (e.isTrusted) count(name, 'clicks'); });
</script>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_press_on_an_unfocused_button_activates_it_once() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/press-button", PAGE_HTML);
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("eval", json!({ "expression": "document.getElementById('other').focus()" })).await;
    h.ok("press", json!({ "selector": "#submit", "key": "Enter" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('submit').dataset.activations" })).await, r#""1""#);

    // Space on an unfocused checkbox toggles it once, not on and back off.
    h.ok("press", json!({ "selector": "#agree", "key": "Space" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('agree').checked" })).await, "true");

    // A text field still gets a click into it before the keys.
    h.ok("type", json!({ "selector": "#name", "text": "Ada" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('name').value" })).await, "\"Ada\"");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('name').dataset.clicks" })).await, r#""1""#);
}
