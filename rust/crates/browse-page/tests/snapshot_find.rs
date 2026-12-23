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
    // find matches the line as it renders, its ref included.
    let by_ref = h.ok("snapshot", json!({ "within": "body", "find": format!("/ref={human}\\b/"), "context": 0 })).await;
    assert!(by_ref.starts_with("1 matching snapshot line:") && by_ref.contains("I am human"), "{by_ref}");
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
    // And its indentation: the row sits under the table.
    let indented = h.ok("snapshot", json!({ "find": "/^ +- row \"Row 2400 /", "context": 0, "maxItems": 20 })).await;
    assert!(indented.starts_with("1 matching snapshot line:"), "{indented}");
}

/// A pattern that backtracks exponentially in JavaScript is matched by browse's linear-time engine, never in the page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backtracking_find_pattern_never_freezes_the_page() {
    let h = harness!(false);
    let url = h.server.page("/aaa", &format!("<!doctype html><title>A</title><button>{}!</button>", "a".repeat(40)));
    h.ok("navigate", json!({ "url": url })).await;
    let found = tokio::time::timeout(std::time::Duration::from_secs(5), h.ok("snapshot", json!({ "find": "/(a+)+$/" }))).await.expect("find finishes");
    assert!(found.starts_with("No snapshot lines matched /(a+)+$/."), "{found}");
    assert_eq!(h.ok("eval", json!({ "expression": "1 + 1" })).await, "2");
}

/// However small maxItems is, a match in an iframe takes its place before the lines around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_match_in_an_iframe_survives_a_small_max_items() {
    let h = harness!(false);
    h.server.page("/pay", r#"<!doctype html><h2>Card details</h2><a href="/terms">Terms</a><button onclick="parent.document.title='paid'">Pay now</button>"#);
    let url = h.server.page("/checkout", r#"<!doctype html><title>Checkout</title><h1>Checkout</h1><iframe title="Payment" src="/pay"></iframe>"#);
    h.ok("navigate", json!({ "url": url })).await;
    for max_items in [1, 3] {
        let found = h.ok("snapshot", json!({ "find": "Pay now", "maxItems": max_items })).await;
        assert!(found.starts_with("1 matching snapshot line:"), "maxItems {max_items}: {found}");
        assert!(found.contains("button \"Pay now\" [ref="), "maxItems {max_items}: {found}");
    }
    let found = h.ok("snapshot", json!({ "find": "Pay now", "maxItems": 1 })).await;
    h.json("click", json!({ "ref": ref_of(&found, "button \"Pay now\"") })).await;
    assert!(h.ok("eval", json!({ "expression": "document.title" })).await.contains("paid"));
}

/// A find snapshot that doesn't show an element leaves its earlier ref on that element, even after a lookalike went
/// in before it and took over its positional selector.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_find_snapshot_leaves_earlier_refs_on_their_elements() {
    let h = harness!(false);
    let url = h.server.page("/lookalike", r#"<!doctype html><title>Store</title><h1>Store</h1><a href="/help">Help</a><div id="list"><button onclick="document.title='original'">Buy</button></div>"#);
    h.ok("navigate", json!({ "url": url })).await;
    let full = h.ok("snapshot", json!({})).await;
    let buy = ref_of(&full, "button \"Buy\"");
    h.ok("eval", json!({ "expression": "document.getElementById('list').insertAdjacentHTML('afterbegin', '<button onclick=\"document.title=\\'lookalike\\'\">Buy</button>'), 1" })).await;
    // It shows (and gives the page) a ref of its own, but not the button's.
    let found = h.ok("snapshot", json!({ "find": "Help", "context": 0 })).await;
    assert!(found.contains("link \"Help\" [ref=") && !found.contains("button"), "{found}");
    h.json("click", json!({ "ref": buy })).await;
    let title = h.ok("eval", json!({ "expression": "document.title" })).await;
    assert!(title.contains("original"), "{buy} now clicks {title}");
}

/// If an earlier ref's element was removed and two lookalikes exist, an unrelated find snapshot keeps the disconnected
/// WeakRef so refResolve still rejects the ambiguous replacement instead of clicking the first lookalike.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_find_snapshot_keeps_replacement_ambiguity_for_removed_refs() {
    let h = harness!(false);
    let url = h.server.page(
        "/replaced",
        r#"<!doctype html><title>Store</title><h1>Store</h1><a href="/help">Help</a><div id="list"><button>Buy</button></div><div id="other"></div>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let full = h.ok("snapshot", json!({})).await;
    let buy = ref_of(&full, r#"button "Buy""#);
    // Hold a page reference so GC cannot collect the removed node before the check.
    h.ok(
        "eval",
        json!({
            "expression": r#"(() => {
                window.__removed = document.querySelector('#list button');
                window.__removed.remove();
                for (const [id, tag] of [['list', 'wrong1'], ['other', 'wrong2']]) {
                    const b = document.createElement('button');
                    b.textContent = 'Buy';
                    b.onclick = () => { document.title = tag; };
                    document.getElementById(id).replaceChildren(b);
                }
                return 1;
            })()"#
        }),
    )
    .await;
    let found = h.ok("snapshot", json!({ "find": "Help", "context": 0 })).await;
    assert!(found.contains(r#"link "Help" [ref="#), "{found}");
    let err = h.err("click", json!({ "ref": buy })).await;
    assert!(err.contains("now matches 2 elements"), "expected ambiguity error: {err}");
    let title = h.ok("eval", json!({ "expression": "document.title" })).await;
    assert!(!title.contains("wrong"), "clicked a lookalike after find: title={title}");
}

/// A list drawn by index (no keys) keeps its row elements and writes the next item into them after a delete. A ref to
/// one of its lookalike "Delete" buttons then sits in another item's row: it goes stale instead of deleting that item.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_reused_for_another_item_makes_its_ref_stale() {
    let h = harness!(false);
    let url = h.server.page(
        "/rows",
        r#"<!doctype html><title>Rows</title><main></main>
<script>
  let rows = ['A', 'B', 'C']
  const main = document.querySelector('main')
  const draw = () => {
    while (main.children.length > rows.length) main.lastChild.remove()
    rows.forEach((row, index) => {
      if (!main.children[index]) {
        const item = document.createElement('div')
        item.innerHTML = '<span></span> <button>Delete</button>'
        item.querySelector('button').onclick = () => {
          rows = rows.filter((_, other) => other !== index)
          draw()
        }
        main.append(item)
      }
      main.children[index].querySelector('span').textContent = row
    })
    document.title = 'Rows ' + rows.join(' ')
  }
  draw()
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let deletes: Vec<String> = snapshot
        .lines()
        .filter(|line| line.contains(r#"button "Delete""#))
        .map(|line| line[line.find("ref=").expect("ref") + 4..].split([']', ' ']).next().unwrap().to_string())
        .collect();
    assert_eq!(deletes.len(), 3, "{snapshot}");
    h.json("click", json!({ "ref": deletes[0] })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"Rows B C\"");
    let err = h.err("click", json!({ "ref": deletes[1] })).await;
    assert!(err.contains("stale") && err.contains("reused its row"), "{err}");
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"Rows B C\"", "C was deleted through B's ref");
}

const REMOVED_ROWS: &str = r#"<!doctype html><title>Rows</title><main>
<div>A <button onclick="this.parentElement.remove()">Delete</button></div>
<div>B <button onclick="document.title = 'deleted B'">Delete</button></div>
</main>"#;

/// A ref to one of a list's lookalike "Delete" buttons goes stale when the page removes its row, instead of clicking
/// the one lookalike left, which is another item's. That holds for a full snapshot and for a snapshot that showed only
/// the ref's row (within), where the other row's button was never a ref.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_row_does_not_hand_its_ref_to_the_last_lookalike() {
    let h = harness!(false);
    let url = h.server.page("/removed-rows", REMOVED_ROWS);
    for args in [json!({}), json!({ "within": "main > div:first-child" })] {
        h.ok("navigate", json!({ "url": url })).await;
        let snapshot = h.ok("snapshot", args.clone()).await;
        let first = ref_of(&snapshot, r#"button "Delete""#);
        h.json("click", json!({ "ref": first })).await;
        assert_eq!(h.ok("eval", json!({ "expression": "document.querySelectorAll('button').length" })).await, "1", "{args}: {snapshot}");
        let err = h.err("click", json!({ "ref": first })).await;
        assert!(err.contains("stale") && err.contains("is gone"), "{args}: {err}");
        assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"Rows\"", "{args}: B was deleted through A's ref");
    }
}
