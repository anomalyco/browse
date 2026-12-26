//! wait_for text and textGone look inside iframes (same- and cross-origin) and open shadow roots, as snapshot does,
//! against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_for_text_inside_iframes() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/inner", "<!doctype html><p>Número de la tarjeta</p><p>MODO DE PRUEBAS</p>");
    let cross = h.server.other_origin("/inner");
    let url = h.server.page(
        "/frames",
        &format!(
            r#"<!doctype html><h1>Checkout</h1>
<iframe title="Same" srcdoc="<p>Same frame text</p>"></iframe>
<iframe title="Cross" src="{cross}"></iframe>"#
        ),
    );
    h.json("navigate", json!({ "url": url, "waitUntil": "settle" })).await;
    let snapshot = h.ok("snapshot", json!({ "within": "body" })).await;
    assert!(snapshot.contains("MODO DE PRUEBAS"), "{snapshot}");

    h.json("wait_for", json!({ "text": "same frame text", "timeout": 3000 })).await;
    h.json("wait_for", json!({ "text": "MODO DE PRUEBAS", "timeout": 3000 })).await;
    h.json("wait_for", json!({ "text": "Número de la tarjeta", "exact": true, "timeout": 3000 })).await;
    let error = h.err("wait_for", json!({ "textGone": "modo de pruebas", "timeout": 300 })).await;
    assert!(error.contains("Timed out"), "{error}");
    h.json("wait_for", json!({ "textGone": "Not on the page", "timeout": 3000 })).await;
    let error = h.err("wait_for", json!({ "text": "Not on the page", "timeout": 300 })).await;
    assert!(error.contains("Timed out"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wait_for_text_inside_open_shadow_roots() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/shadow",
        r#"<!doctype html><order-status></order-status><hidden-status hidden></hidden-status>
<script>
  const outer = document.querySelector('order-status').attachShadow({ mode: 'open' })
  outer.innerHTML = '<p>Saving order</p><inner-note></inner-note><p hidden>Hidden note</p><div style="display:contents"><span>Wrapped text</span></div>'
  outer.querySelector('inner-note').attachShadow({ mode: 'open' }).innerHTML = '<span>Nested text</span>'
  document.querySelector('hidden-status').attachShadow({ mode: 'open' }).innerHTML = '<p>Host is hidden</p>'
</script>"#,
    );
    h.json("navigate", json!({ "url": url, "waitUntil": "settle" })).await;

    h.json("wait_for", json!({ "text": "saving order", "timeout": 3000 })).await;
    h.json("wait_for", json!({ "text": "Nested text", "exact": true, "timeout": 3000 })).await;
    h.json("wait_for", json!({ "text": "Wrapped text", "timeout": 3000 })).await;
    let error = h.err("wait_for", json!({ "textGone": "Saving order", "timeout": 300 })).await;
    assert!(error.contains("Timed out"), "{error}");
    h.json("wait_for", json!({ "textGone": "Hidden note", "timeout": 3000 })).await;
    h.json("wait_for", json!({ "textGone": "Host is hidden", "timeout": 3000 })).await;

    h.ok("eval", json!({ "expression": "document.querySelector('order-status').shadowRoot.querySelector('p').remove()" })).await;
    h.json("wait_for", json!({ "textGone": "Saving order", "timeout": 3000 })).await;
}
