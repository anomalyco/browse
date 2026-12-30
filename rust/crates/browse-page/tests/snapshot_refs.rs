//! Snapshot refs against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME): a full
//! snapshot after a within or maxItems one gives the elements that one left out the refs they had (issue #778).

mod support;

use serde_json::json;
use support::Harness;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_snapshot_after_a_partial_one_keeps_refs() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/orders",
        r#"<!doctype html><title>Orders</title><form id="filter"><button type="button">Apply</button></form><button onclick="document.title = 'archived'">Archive</button><button>Delete</button>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let first = h.ok("snapshot", json!({})).await;
    let (apply, archive, delete) = (ref_of(&first, "\"Apply\""), ref_of(&first, "\"Archive\""), ref_of(&first, "\"Delete\""));
    for partial in [json!({ "within": "#filter" }), json!({ "maxItems": 1 })] {
        h.ok("snapshot", partial.clone()).await;
        let full = h.ok("snapshot", json!({})).await;
        assert_eq!(ref_of(&full, "\"Apply\""), apply, "after {partial}:\n{full}");
        assert_eq!(ref_of(&full, "\"Archive\""), archive, "after {partial}:\n{full}");
        assert_eq!(ref_of(&full, "\"Delete\""), delete, "after {partial}:\n{full}");
    }
    h.json("click", json!({ "ref": archive })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"archived\"");
}

/// A ref a complete snapshot no longer showed stays gone: a lookalike added later gets a new ref, even after a
/// partial snapshot in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lookalike_does_not_get_a_ref_a_complete_snapshot_dropped() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/rows", r#"<!doctype html><title>Rows</title><main><div id="filter"><button>Apply</button></div><div id="row"><button>Delete</button></div></main>"#);
    h.ok("navigate", json!({ "url": url })).await;
    let first = h.ok("snapshot", json!({})).await;
    let delete = ref_of(&first, "\"Delete\"");
    h.ok("eval", json!({ "expression": "document.getElementById('row').remove(); 1" })).await;
    let without = h.ok("snapshot", json!({})).await;
    assert!(!without.contains("Delete"), "{without}");
    h.ok("snapshot", json!({ "within": "#filter" })).await;
    h.ok("eval", json!({ "expression": "document.querySelector('main').insertAdjacentHTML('beforeend', '<div id=\"row\"><button>Delete</button></div>'); 1" })).await;
    let again = h.ok("snapshot", json!({})).await;
    assert_ne!(ref_of(&again, "\"Delete\""), delete, "{again}");
    assert!(h.err("click", json!({ "ref": delete })).await.contains(&delete));
}
