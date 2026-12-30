//! eval returns typed arrays and large arrays whole, or nothing with `truncated` saying why (#800), against a real
//! headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_values_are_whole_or_reported_cut() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/large", "<!doctype html><title>Large</title>");
    h.ok("navigate", json!({ "url": url })).await;

    let bytes = h.json("eval", json!({ "expression": "new Uint8Array(3000).fill(7)" })).await;
    assert_eq!((bytes.as_array().unwrap().len(), &bytes[2999]), (3000, &json!(7)));
    let rows = h.json("eval", json!({ "expression": "Array.from({ length: 3000 }, (_, i) => [i, 1, 2, 3, 4, 5, 6, 7])" })).await;
    assert_eq!(rows[2999], json!([2999, 1, 2, 3, 4, 5, 6, 7]));

    for expression in ["new Uint8Array(100001)", "Array.from({ length: 60000 }, () => [1])"] {
        let cut = h.call("eval", json!({ "expression": expression })).await;
        let structured = cut.structured_content.unwrap();
        assert!(structured["value"].is_null() && structured["truncated"].as_str().unwrap().contains("values"), "{structured}");
    }
}
