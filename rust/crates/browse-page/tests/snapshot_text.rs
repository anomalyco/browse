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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_notes_visible_text_inside_open_shadow_roots() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let note = "2 visible text blocks are not shown: plain text outside headings, paragraphs and controls (read it with eval and innerText, or a screenshot)";
    // The amount and the slotted note count once each; the button label, slotted text in a heading, a slot's unused
    // fallback, unslotted light DOM and hidden shadow content don't.
    let page = h.server.page(
        "/text-shadow",
        r#"<!doctype html><x-cart></x-cart>
<x-card><span slot="note">Ships tomorrow</span><b>unslotted</b></x-card>
<x-title>Order summary</x-title>
<script>
  document.querySelector('x-cart').attachShadow({mode: 'open'}).innerHTML =
    '<div>Total due: $42</div><button>Pay</button><div hidden>Hidden fee</div>'
  document.querySelector('x-card').attachShadow({mode: 'open'}).innerHTML =
    '<div><slot name="note">Fallback note</slot></div>'
  document.querySelector('x-title').attachShadow({mode: 'open'}).innerHTML = '<h2><slot></slot></h2>'
</script>"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.starts_with(&format!("{note}\n")), "{snapshot}");
    assert!(snapshot.contains("button \"Pay\""), "{snapshot}");
    assert!(snapshot.contains("heading \"Order summary\""), "{snapshot}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_groups_slotted_text_where_it_renders() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let note = "2 visible text blocks are not shown: plain text outside headings, paragraphs and controls (read it with eval and innerText, or a screenshot)";
    // Each host renders its slotted text in its own block, as the same markup in the light DOM would. Slotted text under
    // an invisible or aria-hidden shadow ancestor isn't counted.
    let page = h.server.page(
        "/text-slotted",
        r#"<!doctype html><x-a><span>First block</span></x-a><x-a><span>Second block</span></x-a>
<x-faded><span>Faded text</span></x-faded><x-muted><span>Muted text</span></x-muted>
<button>Go</button>
<script>
  for (const host of document.querySelectorAll('x-a')) host.attachShadow({mode: 'open'}).innerHTML = '<div><slot></slot></div>'
  document.querySelector('x-faded').attachShadow({mode: 'open'}).innerHTML = '<div style="opacity:0"><slot></slot></div>'
  document.querySelector('x-muted').attachShadow({mode: 'open'}).innerHTML = '<div aria-hidden="true"><slot></slot></div>'
</script>"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.starts_with(&format!("{note}\n")), "{snapshot}");
    assert!(snapshot.contains("button \"Go\""), "{snapshot}");
}

/// An iframe holding only plain text gets the text note under its line instead of looking empty; one with lines of
/// its own doesn't (#708).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_notes_text_in_an_iframe_with_no_lines() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/status", r#"<!doctype html><div>Order 4711 has shipped</div>"#);
    h.server.page("/details", r#"<!doctype html><h2>Details</h2><div>Packed in Berlin</div>"#);
    let url = h.server.page("/order", r#"<!doctype html><title>Order</title><h1>Order</h1><iframe src="/status"></iframe><iframe src="/details"></iframe>"#);
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("wait_for", json!({ "text": "Details" })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let lines: Vec<&str> = snapshot.lines().collect();
    // The first iframe is the plain-text one.
    let frame = lines.iter().position(|l| l.contains("- iframe")).expect("iframe line");
    let note = lines.get(frame + 1).copied().unwrap_or_default();
    assert!(note.trim_start().starts_with("- ... 1 visible text block is not shown"), "{snapshot}");
    assert_eq!(snapshot.matches("visible text block").count(), 1, "{snapshot}");
    assert!(snapshot.contains("heading \"Details\""), "{snapshot}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_depth_skips_layout_tables_and_says_what_it_cuts() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    // Layout tables get no line, so five of them don't push a control past the default depth.
    let open = "<table><tr><td>".repeat(5);
    let close = "</td></tr></table>".repeat(5);
    let tables = h.server.page("/depth-tables", &format!("<!doctype html><h1>Invoice</h1>{open}<button>Approve invoice</button>{close}"));
    h.ok("navigate", json!({ "url": tables })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert_eq!(snapshot, "- heading \"Invoice\" [level=1]\n  - button \"Approve invoice\" [ref=e1]", "{snapshot}");

    // Real nesting past depth is cut, and the snapshot says so instead of calling the cut links plain text.
    let open = "<ul><li>".repeat(7);
    let close = "</li></ul>".repeat(7);
    let lists = h.server.page("/depth-lists", &format!("<!doctype html><h1>Docs</h1>{open}<a href=\"/deep\">Deep link</a>{close}"));
    h.ok("navigate", json!({ "url": lists })).await;
    let snapshot = h.ok("snapshot", json!({ "depth": 4 })).await;
    assert!(snapshot.contains("nested deeper than depth 4 and not shown"), "{snapshot}");
    assert!(!snapshot.contains("visible text"), "{snapshot}");
    assert!(!snapshot.contains("Deep link"), "{snapshot}");
    let deep = h.ok("snapshot", json!({ "depth": 16 })).await;
    assert!(deep.contains("link \"Deep link\""), "{deep}");
    assert!(!deep.contains("nested deeper"), "{deep}");
}
