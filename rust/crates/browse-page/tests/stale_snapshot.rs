//! The Labs feature "Fresh snapshot on stale refs" against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const PAGE: &str = r#"<!doctype html><main>
<button onclick="this.remove(); document.querySelector('main').insertAdjacentHTML('beforeend', '<button>Continue</button>')">Start</button>
</main>"#;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

/// Snapshots the page, clicks Start (which replaces itself with Continue), then clicks Start's ref again.
async fn stale_click(h: &Harness) -> String {
    let url = h.server.page("/stale-snapshot", PAGE);
    h.ok("navigate", json!({ "url": url })).await;
    let start = ref_of(&h.ok("snapshot", json!({})).await, "button \"Start\"");
    h.ok("click", json!({ "ref": start })).await;
    h.err("click", json!({ "ref": start })).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_ref_fails_alone_with_the_lab_off() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let error = stale_click(&h).await;
    assert!(error.contains("stale"), "{error}");
    assert!(!error.contains("Fresh snapshot"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_ref_comes_back_with_a_fresh_snapshot_with_the_lab_on() {
    let Some(h) = Harness::start_labs(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    // Still a failure, and nothing was clicked, but the new button's ref works straight away.
    let error = stale_click(&h).await;
    assert!(error.contains("stale") && error.contains("Fresh snapshot"), "{error}");
    let next = ref_of(&error, "button \"Continue\"");
    let clicked = h.json("click", json!({ "ref": next })).await;
    assert!(clicked["clicked"].as_str().unwrap().contains("Continue"), "{clicked}");
}
