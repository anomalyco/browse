//! find on long pages, against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME):
//! a match far past the first maxItems lines is found, keeps its context and table header, and gets working refs.

mod support;

use serde_json::json;
use support::Harness;

macro_rules! harness {
    ($human:expr) => {
        match Harness::start($human).await {
            Some(h) => h,
            None => {
                eprintln!("no Chromium found; skipping");
                return;
            }
        }
    };
}

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

const CHECKPOINT: &str = r#"<form id="checkpoint"><label><input type="checkbox" id="continueCheck"><span>I am human</span></label><button type="button" disabled>Continue shopping</button></form>"#;

/// A storefront: a header nav, hundreds of product cards, and `tail` at the end of the body.
fn shop(main: bool, tail: &str) -> String {
    let nav: String = (0..12).map(|i| format!(r#"<a href="/section/{i}">Section {i}</a>"#)).collect();
    let cards: String = (0..300).map(|i| format!(r#"<article><h2>Product {i}</h2><a href="/product/{i}">View product {i}</a></article>"#)).collect();
    let cards = if main { format!("<main>{cards}</main>") } else { format!("<div>{cards}</div>") };
    format!(r#"<!doctype html><html><head><title>Shop</title></head><body><header><nav aria-label="Sections">{nav}</nav></header>{cards}{tail}</body></html>"#)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn find_reaches_controls_past_max_items() {
    let h = harness!(false);
    let url = h.server.page("/shop", &shop(false, CHECKPOINT));
    h.ok("navigate", json!({ "url": url })).await;

    let full = h.ok("snapshot", json!({ "maxItems": 20 })).await;
    assert!(!full.contains("I am human"), "maxItems cuts the page before the form:\n{full}");
    let earlier = h.ok("snapshot", json!({ "find": "View product 5\"", "maxItems": 20 })).await;
    let product = ref_of(&earlier, "link \"View product 5\"");

    let found = h.ok("snapshot", json!({ "within": "body", "find": "/human|continue shopping/i", "maxItems": 20 })).await;
    assert!(found.starts_with("2 matching snapshot lines:"), "{found}");
    assert!(found.contains("checkbox \"I am human\" [ref=") && found.contains("unchecked]"), "{found}");
    assert!(found.contains("button \"Continue shopping\" [ref=") && found.contains("disabled]"), "{found}");
    assert!(found.contains("roduct 299"), "context comes from the page around the match:\n{found}");

    let human = ref_of(&found, "checkbox \"I am human\"");
    h.json("click", json!({ "ref": human })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('continueCheck').checked" })).await, "true");

    let interactive = h.ok("snapshot", json!({ "interactive": true, "find": "/continue shopping/i", "maxItems": 30 })).await;
    assert!(interactive.contains("button \"Continue shopping\""), "{interactive}");

    // A find snapshot leaves the refs of an earlier snapshot of this page usable.
    h.json("click", json!({ "ref": product })).await;
    assert!(h.ok("eval", json!({ "expression": "location.pathname" })).await.contains("/product/5"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn find_outside_main_says_main_is_scoped() {
    let h = harness!(false);
    let url = h.server.page("/scoped-shop", &shop(true, CHECKPOINT));
    h.ok("navigate", json!({ "url": url })).await;
    let found = h.ok("snapshot", json!({ "interactive": true, "find": "/continue shopping/i", "maxItems": 30 })).await;
    assert!(found.starts_with("scoped to <main>;"), "{found}");
    assert!(found.contains("No snapshot lines matched /continue shopping/i."), "{found}");
    let whole = h.ok("snapshot", json!({ "within": "body", "interactive": true, "find": "/continue shopping/i", "maxItems": 30 })).await;
    assert!(whole.contains("button \"Continue shopping\""), "{whole}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn find_in_a_long_table_keeps_its_header_row() {
    let h = harness!(false);
    let rows: String = (0..2500).map(|i| format!("<tr><td>Row {i}</td><td>{}</td></tr>", i % 10)).collect();
    let page = format!("<!doctype html><title>Data</title><table><thead><tr><th>Name</th><th>Value</th></tr></thead><tbody>{rows}</tbody></table>");
    let url = h.server.page("/data", &page);
    h.ok("navigate", json!({ "url": url })).await;
    let found = h.ok("snapshot", json!({ "find": "Row 2400", "context": 0, "maxItems": 20 })).await;
    assert_eq!(found.lines().next(), Some("1 matching snapshot line:"), "{found}");
    assert!(found.contains("row \"Name | Value\""), "{found}");
    assert!(found.contains("row \"Row 2400 | 0\""), "{found}");
    assert!(!found.contains("Row 2399"), "{found}");
}
