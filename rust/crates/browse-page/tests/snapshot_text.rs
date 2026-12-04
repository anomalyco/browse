//! The compact snapshot's note on visible plain text it has no line for, against a real headless Chromium (skipped
//! when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_notes_visible_text_it_leaves_out() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let note = "2 visible text blocks are not shown: plain text outside headings, paragraphs and controls (read it with eval and innerText, or a screenshot)";
    let page = h.server.page(
        "/text-note",
        r#"<!doctype html><div id="tree">
  <div class="row">Conversaciones <span>escritorio</span></div>
  <div class="row">Cobros escritorio</div>
  <div hidden>Hidden row</div>
  <span style="position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0)">Screen reader only</span>
</div>
<button aria-label="caret">v</button>
<h2>Shown heading</h2><p>Shown paragraph</p>
<ul><li>Shown item</li></ul>
<label for="q">Search</label><input id="q">"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.starts_with(&format!("{note}\n")), "{snapshot}");
    assert!(snapshot.contains("button \"caret\""), "{snapshot}");
    // find keeps the note, so no match for text in a plain div doesn't read as the page not having it.
    let no_match = h.ok("snapshot", json!({ "find": "Cobros" })).await;
    assert_eq!(no_match, format!("{note}\nNo snapshot lines matched \"Cobros\"."), "{no_match}");
    // A controls-only snapshot isn't the page's text in the first place.
    let interactive = h.ok("snapshot", json!({ "interactive": true })).await;
    assert!(!interactive.contains("visible text"), "{interactive}");

    let covered = h.server.page("/text-covered", r#"<!doctype html><h1>Title</h1><p>Body text</p><a href="/x">A <span>link</span></a>"#);
    h.ok("navigate", json!({ "url": covered })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(!snapshot.contains("visible text"), "{snapshot}");
}
