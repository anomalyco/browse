//! `snapshot` with `interactive: true` against a real headless Chromium (skipped when none is installed; set
//! BROWSE_TEST_CHROME): only controls (including focusable headings), alerts/status/alertdialogs and frames are
//! emitted, never non-interactive headings or structural wrappers.

mod support;

use serde_json::json;
use support::Harness;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_omits_headings_and_keeps_first_80_controls() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let items: String = (1..=90).map(|i| format!("<h2>Member {i}</h2><button>Remove {i}</button>")).collect();
    let html = format!("<!doctype html><title>Members</title><h1>Members</h1>{items}");
    let url = h.server.page("/members", &html);
    h.ok("navigate", json!({ "url": url })).await;

    let snapshot = h.ok("snapshot", json!({ "interactive": true })).await;
    assert!(snapshot.lines().all(|l| !l.trim_start().starts_with("- heading")), "{snapshot}");
    let buttons: Vec<&str> = snapshot.lines().filter(|l| l.starts_with("- button ")).collect();
    assert_eq!(buttons.len(), 80, "{snapshot}");
    assert!(buttons.iter().all(|l| l.contains("[ref=e")), "{snapshot}");
    assert!(ref_of(&snapshot, r#"button "Remove 1""#).starts_with('e'), "{snapshot}");
    assert!(ref_of(&snapshot, r#"button "Remove 80""#).starts_with('e'), "{snapshot}");
    assert!(!snapshot.contains(r#"button "Remove 81""#), "{snapshot}");
    assert!(!snapshot.contains(r#"button "Remove 90""#), "{snapshot}");
    assert!(snapshot.contains("- ... truncated after 80 items"), "{snapshot}");

    let found = h.ok("snapshot", json!({ "interactive": true, "find": "Remove 90" })).await;
    assert!(found.contains(r#"button "Remove 90" [ref=e"#), "{found}");
    assert!(found.lines().all(|l| !l.trim_start().starts_with("- heading")), "{found}");
    let missed = h.ok("snapshot", json!({ "interactive": true, "find": "Member 1" })).await;
    assert_eq!(missed, r#"No snapshot lines matched "Member 1"."#, "{missed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_keeps_nested_controls_and_alerts_without_wrappers() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/inner", "<!doctype html><h2>Inner</h2><button>Inner action</button>");
    let url = h.server.page(
        "/orders",
        r#"<!doctype html><title>Orders</title>
<h1>Orders</h1>
<div role="alert">Payment failed</div>
<div role="status">2 pending</div>
<button>New order</button>
<h2><a href="/x">Featured order</a></h2>
<h2 tabindex="0">Focusable heading</h2>
<article><h2 tabindex="0">Order 42</h2><a href="/orders/42">Order 42</a></article>
<h2 tabindex="-1">Skip target</h2>
<h2 role="button">Toggle section</h2>
<h2>Open</h2>
<table>
  <tr><th>Id</th><th>City</th><th>Action</th></tr>
  <tr><td>1</td><td>Oslo</td><td><button>Remove</button></td></tr>
  <tr><td>2</td><td>Lima</td><td></td></tr>
</table>
<ul>
  <li>First note</li>
  <li><button>Edit note</button></li>
  <li><p role="button">Edit</p></li>
  <li><p>Plain paragraph note</p></li>
</ul>
<p>Footer text</p>
<iframe title="Embedded" src="/inner"></iframe>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let snapshot = h.ok("snapshot", json!({ "interactive": true })).await;
    assert!(snapshot.lines().any(|l| l == r#"- alert "Payment failed""#), "{snapshot}");
    assert!(snapshot.lines().any(|l| l == r#"- status "2 pending""#), "{snapshot}");
    for needle in [
        r#"- button "New order" [ref="#,
        r#"- link "Featured order" [ref="#,
        r#"- heading "Focusable heading" [ref="#,
        r#"- heading "Order 42" [ref="#,
        r#"- link "Order 42" [ref="#,
        r#"- button "Toggle section" [ref="#,
        r#"- button "Remove" [ref="#,
        r#"- button "Edit note" [ref="#,
        r#"- button "Edit" [ref="#,
    ] {
        assert!(snapshot.lines().any(|l| l.starts_with(needle)), "missing top-level {needle} in:\n{snapshot}");
        assert!(ref_of(&snapshot, needle).starts_with('e'), "{snapshot}");
    }
    let headings: Vec<&str> = snapshot.lines().filter(|l| l.trim_start().starts_with("- heading")).collect();
    assert_eq!(headings.len(), 2, "{snapshot}");
    assert!(headings.iter().all(|l| l.ends_with(" level=2]")), "{snapshot}");
    assert!(snapshot.lines().any(|l| l.starts_with(r#"- iframe "Embedded""#)), "{snapshot}");
    assert!(snapshot.lines().any(|l| l.starts_with(r#"  - button "Inner action" [ref="#)), "{snapshot}");

    for absent in ["- table", "- row", "- list", "Skip target", "First note", "Plain paragraph note", "Footer text", "Oslo", "Lima"] {
        assert!(!snapshot.contains(absent), "unexpected {absent:?} in:\n{snapshot}");
    }

    let diff = h.ok("snapshot", json!({ "interactive": true, "diff": true })).await;
    assert_eq!(diff, format!("0 additions, 0 removals, {} unchanged", snapshot.lines().count()), "{diff}");

    let scoped = h.ok("snapshot", json!({ "within": "table", "interactive": true })).await;
    assert!(ref_of(&scoped, r#"button "Remove""#).starts_with('e'), "{scoped}");
    assert!(!scoped.contains("- table") && !scoped.contains("- row") && !scoped.contains("New order"), "{scoped}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_preserves_alertdialog_name() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/confirm",
        r#"<!doctype html><title>Confirm</title>
<button>Background</button>
<div role="alertdialog" aria-modal="true" aria-labelledby="warn">
  <h2 id="warn">Delete order permanently?</h2>
  <p>This cannot be undone.</p>
  <button>Yes</button>
  <button>No</button>
</div>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let snapshot = h.ok("snapshot", json!({ "interactive": true })).await;
    assert!(snapshot.lines().any(|l| l == r#"- alertdialog "Delete order permanently?""#), "{snapshot}");
    assert!(snapshot.lines().any(|l| l.starts_with(r#"  - button "Yes" [ref="#)), "{snapshot}");
    assert!(snapshot.lines().any(|l| l.starts_with(r#"  - button "No" [ref="#)), "{snapshot}");
    assert!(ref_of(&snapshot, r#"button "Yes""#).starts_with('e'), "{snapshot}");
    assert!(ref_of(&snapshot, r#"button "No""#).starts_with('e'), "{snapshot}");
    for absent in ["Background", "This cannot be undone.", "- heading"] {
        assert!(!snapshot.contains(absent), "unexpected {absent:?} in:\n{snapshot}");
    }
}
