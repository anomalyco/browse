//! Contenteditable snapshot refs and fills against a real headless Chromium (skipped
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

/// An unfocused editor can restore its old caret as soon as it sees the DOM selection (#696).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fill_replaces_an_unfocused_cross_origin_editor() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page(
        "/editor",
        r#"<!doctype html><div id="editor" contenteditable aria-label="Editor">old text</div>
<script>
  const editor = document.getElementById('editor');
  let clicks = 0, edits = 0;
  editor.onmousedown = e => { if (e.isTrusted) clicks++; };
  editor.oninput = () => edits++;
  document.onselectionchange = () => {
    const selection = getSelection();
    if (!document.hasFocus() && !selection.isCollapsed) selection.collapse(editor, 0);
  };
  window.result = () => [editor.textContent, clicks, edits];
</script>"#,
    );
    let cross = h.server.other_origin("/editor");
    let url = h.server.page("/outer", &format!(r#"<!doctype html><button>Outside</button><iframe src="{cross}"></iframe>"#));
    h.ok("navigate", json!({ "url": url, "waitUntil": "settle" })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let line = snapshot.lines().find(|line| line.contains("div \"Editor\" [ref=")).unwrap_or_else(|| panic!("{snapshot}"));
    let id = line.split_once("ref=").unwrap().1.split([']', ' ']).next().unwrap();
    let selector = "iframe >> frame >> #editor";
    let result = json!({ "frame": "iframe", "world": "main", "expression": "window.result()" });
    for (count, field) in [
        (1, json!({ "selector": selector, "value": "first" })),
        (2, json!({ "ref": id, "value": "second" })),
        (3, json!({ "ref": id, "value": "" })),
    ] {
        h.ok("click", json!({ "selector": "button" })).await;
        assert_eq!(h.ok("eval", json!({ "frame": "iframe", "expression": "document.hasFocus()" })).await, "false");
        h.ok("fill", field.clone()).await;
        assert_eq!(h.json("eval", result.clone()).await, json!([field["value"], count, count]));
    }
    // A focused editor needs no second click; force has no hit-tested point.
    h.ok("fill", json!({ "selector": selector, "value": "again" })).await;
    h.ok("fill", json!({ "selector": selector, "value": "forced", "force": true })).await;
    assert_eq!(h.json("eval", result).await, json!(["forced", 3, 5]));
}
