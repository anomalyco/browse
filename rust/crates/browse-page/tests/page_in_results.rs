//! The Labs feature "Page with action results" against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use serde_json::{Value, json};
use support::Harness;

const PAGE: &str = r#"<!doctype html><title>Form</title><main>
<h1>Sign up</h1>
<input aria-label="Code" readonly value="secret-123">
<button onclick="document.querySelector('main').insertAdjacentHTML('beforeend', '<p>Saved</p><button>Undo</button>')">Save</button>
<button onclick="void 0">Nothing</button>
</main>"#;

fn ref_of(text: &str, needle: &str) -> String {
    let line = text.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

fn page_of(result: &Value) -> &str {
    result["page"].as_str().unwrap_or_else(|| panic!("no page in {result}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn results_carry_no_page_with_the_lab_off() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/page-off", PAGE);
    let opened = h.json("navigate", json!({ "url": url })).await;
    assert!(opened.get("page").is_none(), "{opened}");
    let error = h.err("click", json!({ "selector": "#nope", "timeout": 300 })).await;
    assert!(!error.contains("The page now"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn navigate_and_actions_return_the_page_and_misses_end_with_it() {
    let Some(h) = Harness::start_labs(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/page-on", PAGE);
    // A new document: the whole outline, with refs that work, and no field values.
    let opened = h.json("navigate", json!({ "url": url })).await;
    let outline = page_of(&opened);
    assert!(outline.contains("heading \"Sign up\"") && !outline.contains("secret-123"), "{outline}");
    let save = ref_of(outline, "button \"Save\"");

    // A snapshot sets the diff/delta baseline; the page reads that follow must leave it alone.
    let snapshot = h.ok("snapshot", json!({})).await;
    assert_eq!(ref_of(&snapshot, "button \"Save\""), save, "refs keep their element:\n{snapshot}");

    // Only what changed, with new refs for new elements.
    let clicked = h.json("click", json!({ "ref": save })).await;
    let changes = page_of(&clicked);
    assert!(changes.contains("+ ") && changes.contains("Undo") && !changes.contains("Sign up"), "{changes}");
    let undo = ref_of(changes, "Undo");
    assert_ne!(undo, save);

    // Nothing changed: no page.
    let nothing = ref_of(&snapshot, "button \"Nothing\"");
    let quiet = h.json("click", json!({ "ref": nothing })).await;
    assert!(quiet.get("page").is_none(), "{quiet}");

    // delta still compares with the snapshot, not with the page reads.
    let delta = h.ok("snapshot", json!({ "delta": true })).await;
    assert!(delta.contains("Undo"), "{delta}");
    assert_eq!(ref_of(&delta, "Undo"), undo, "{delta}");

    // A guessed selector fails, and the error ends with the outline.
    let error = h.err("click", json!({ "selector": "#nope", "timeout": 300 })).await;
    assert!(error.contains("No element matches") && error.contains("The page now"), "{error}");
    assert_eq!(ref_of(&error, "button \"Save\""), save, "{error}");
}
