//! eval's round trips against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME):
//! a warm eval is one command, and only the isolated world's skips shipping the result serializer.

mod support;

use serde_json::{Value, json};
use support::Harness;

/// The commands a warm eval sends, with the bytes of their parameters.
async fn warm_eval(h: &Harness, args: Value, expect: &str) -> (Vec<String>, usize) {
    assert_eq!(h.ok("eval", args.clone()).await, expect);
    let before = h.tab.calls().len();
    assert_eq!(h.ok("eval", args).await, expect);
    let calls = h.tab.calls().split_off(before);
    let bytes = calls.iter().map(|(method, _, params)| method.len() + params.to_string().len()).sum();
    (calls.into_iter().map(|(method, _, _)| method).collect(), bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_eval_is_one_round_trip() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/rtt", "<!doctype html><title>Rtt</title><body><p id=p>x</p></body>");
    h.json("navigate", json!({ "url": url })).await;

    let (isolated, bytes) = warm_eval(&h, json!({ "expression": "1+1" }), "2").await;
    assert_eq!(isolated, ["Runtime.callFunctionOn"]);
    assert!(bytes <= 600, "the isolated world's eval ships no serializer: {bytes} B");
    // With a selector, the eval itself is one call besides resolving the element, and nothing is parsed first.
    let before = h.tab.calls().len();
    assert_eq!(h.ok("eval", json!({ "expression": "(el) => el.id", "selector": "#p" })).await, "\"p\"");
    let element: Vec<String> = h.tab.calls().split_off(before).into_iter().map(|(_, _, params)| params.to_string()).collect();
    assert_eq!(element.iter().filter(|params| params.contains("__argJson")).count(), 1, "{element:?}");
    assert!(!element.iter().any(|params| params.contains("this.parses")), "{element:?}");
    let (main, _) = warm_eval(&h, json!({ "expression": "1+1", "world": "main" }), "2").await;
    assert_eq!(main, ["Runtime.callFunctionOn"], "the main world's document is cached");

    // The cached document follows navigations.
    h.json("navigate", json!({ "url": h.server.page("/rtt2", "<!doctype html><title>Two</title>") })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title", "world": "main" })).await, "\"Two\"");

    // Statements still run once, and an error thrown at run time is never retried as statements.
    assert_eq!(h.ok("eval", json!({ "expression": "const a = 3; a" })).await, "3");
    let error = h.err("eval", json!({ "expression": "window.runs = (window.runs || 0) + 1, JSON.parse('{')" })).await;
    assert!(error.starts_with("SyntaxError"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "window.runs" })).await, "1");
    // Nor is a SyntaxError thrown at run time without any stack frames.
    let error = h.err("eval", json!({ "expression": "window.runs2 = (window.runs2 || 0) + 1, (() => { const e = new SyntaxError('boom'); e.stack = 'SyntaxError: boom'; throw e })()" })).await;
    assert!(error.starts_with("SyntaxError: boom"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "window.runs2" })).await, "1");
    let error = h.err("eval", json!({ "expression": "1 +* 2" })).await;
    assert_eq!(error, "SyntaxError: Unexpected token '*' (at line 1:4 of the eval code)");
}
