//! The controls-only snapshot (`interactive: true`) against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interactive_snapshot_lists_controls_not_headings_or_structure() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    // More headings than maxItems used to fill the whole budget, leaving no control to act on (#792).
    let cards: String = (1..=90).map(|i| format!("<h2>Member {i}</h2><button>Remove {i}</button>")).collect();
    let page = h.server.page("/interactive-headings", &format!("<!doctype html><h1>Members</h1>{cards}"));
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({ "interactive": true })).await;
    assert!(!snapshot.contains("heading"), "{snapshot}");
    assert!(snapshot.contains("- button \"Remove 1\" [ref="), "{snapshot}");
    assert_eq!(snapshot.lines().filter(|line| line.contains("- button \"Remove ")).count(), 80, "{snapshot}");
    // The default snapshot still has its headings.
    let full = h.ok("snapshot", json!({})).await;
    assert!(full.contains("heading \"Member 1\" [level=2]"), "{full}");

    let orders = h.server.page(
        "/interactive-structure",
        r#"<!doctype html><h1>Orders</h1><button>New order</button><h2>Open</h2>
<table><tr><th>Id<th>City</tr><tr><td>1<td>Oslo</tr></table>
<ul><li>First note</li><li>Second note</li></ul><p>Footer text</p>
<fieldset><legend>Shipping</legend><label><input type="radio" name="s">Fast</label></fieldset>
<div role="alert">Payment failed</div>"#,
    );
    h.ok("navigate", json!({ "url": orders })).await;
    let snapshot = h.ok("snapshot", json!({ "interactive": true })).await;
    for left_out in ["heading", "table", "row", "list", "Footer text"] {
        assert!(!snapshot.contains(left_out), "{left_out}:\n{snapshot}");
    }
    // Controls start at the left edge, groups keep their controls nested, and alerts stay.
    assert!(snapshot.starts_with("- button \"New order\" [ref="), "{snapshot}");
    assert!(snapshot.contains("\n- group \"Shipping\" [1 controls]\n  - radio \"Fast\" [ref="), "{snapshot}");
    assert!(snapshot.contains("alert \"Payment failed\""), "{snapshot}");
}
