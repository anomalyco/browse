//! Which contenteditable elements the compact snapshot gives action refs, against a real headless Chromium (skipped
//! when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_editing_hosts_get_contenteditable_refs() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page(
        "/contenteditable",
        r#"<!doctype html><title>Editors</title>
<div contenteditable="true" aria-label="Editor">Hello <span contenteditable="false">@Sam</span></div>
<div contenteditable="false">Read only</div>
<div contenteditable="PLAINTEXT-ONLY" aria-label="Plain">x</div>
<div contenteditable aria-label="Bare">y</div>
<button contenteditable="false">Real</button>"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    for line in ["div \"Editor\" [ref=", "div \"Plain\" [ref=", "div \"Bare\" [ref=", "button \"Real\" [ref="] {
        assert!(snapshot.contains(line), "missing {line:?}: {snapshot}");
    }
    // contenteditable="false" marks read-only text (a mention inside an editor, a locked block), not a control.
    assert!(!snapshot.contains("\"@Sam\" [ref=") && !snapshot.contains("\"Read only\" [ref="), "{snapshot}");
}
