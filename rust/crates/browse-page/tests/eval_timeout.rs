//! `eval` stops a runaway synchronous script at its timeout even when `Runtime.terminateExecution` is refused (as
//! `chrome.debugger` does for extensions, #826), while keeping an unsettled promise and an open dialog clean. Runs
//! against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use std::time::{Duration, Instant};

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eval_stops_busy_loop_when_terminate_execution_is_refused() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    // Simulate `chrome.debugger`, which rejects `Runtime.terminateExecution` for untrusted extension clients.
    h.tab.refuse("Runtime.terminateExecution");

    h.server.page("/sub", "<!doctype html><title>Sub</title><script>window.subVal = 7;</script>");
    let url = h.server.page(
        "/done",
        r#"<!doctype html><title>Done</title><script>window.pageVal = 40;</script><iframe id="sub" src="/sub"></iframe>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    // Synchronous infinite loops in both isolated and main worlds stop via `Runtime.evaluate`'s `timeout`.
    for world in ["isolated", "main"] {
        let started = Instant::now();
        let error = h.err("eval", json!({ "expression": "while (true) {}", "timeout": 600, "world": world })).await;
        assert_eq!(error, "eval timed out after 600 ms; the script was still running, so browse stopped it", "{world}");
        assert!(started.elapsed() < Duration::from_secs(3), "{world}: {:?}", started.elapsed());
        assert_eq!(h.ok("eval", json!({ "expression": "1 + 1", "timeout": 3000 })).await, "2", "{world}");
    }

    // World isolation and `arg` forwarding remain intact on the `Runtime.evaluate` path.
    assert_eq!(h.ok("eval", json!({ "expression": "(_, n) => window.pageVal + n", "arg": 2, "world": "main" })).await, "42");
    assert_eq!(h.ok("eval", json!({ "expression": "typeof window.pageVal" })).await, "\"undefined\"");

    // A synchronous loop inside an async function before its first `await` is also stopped.
    let error = h.err("eval", json!({ "expression": "(async () => { while (true) {} })()", "timeout": 600 })).await;
    assert!(error.contains("stopped"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "1 + 1", "timeout": 3000 })).await, "2");

    // Same-process child iframe in the main world targets the iframe's own context and stops at its timeout.
    assert_eq!(h.ok("eval", json!({ "frame": "#sub", "world": "main", "expression": "window.subVal" })).await, "7");
    let error = h.err("eval", json!({ "frame": "#sub", "world": "main", "expression": "while (true) {}", "timeout": 600 })).await;
    assert!(error.contains("stopped"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "1 + 1", "timeout": 3000 })).await, "2");

    // Control: a never-settling promise leaves the main thread idle and is not reported as stopped or stuck.
    let error = h.err("eval", json!({ "expression": "new Promise(() => {})", "timeout": 500 })).await;
    assert_eq!(error, "eval timed out after 500 ms waiting for its result (the code may still finish in the page)");
    assert_eq!(h.ok("eval", json!({ "expression": "1 + 1", "timeout": 3000 })).await, "2");

    // Reload still works after stopping runaway scripts.
    let reloaded = h.json("navigate", json!({ "action": "reload", "timeout": 5000 })).await;
    assert!(reloaded.get("warning").is_none(), "{reloaded}");

    // A dialog opened during `eval` still pauses and reports the dialog cleanly.
    let dialog_err = h.err("eval", json!({ "expression": "alert('hi')", "timeout": 5000 })).await;
    assert!(dialog_err.contains("alert dialog is open"), "{dialog_err}");
    h.ok("dialog", json!({ "action": "accept" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "1 + 1", "timeout": 3000 })).await, "2");

    // Stealth invariant: never enable the Runtime domain, and never rely on Runtime.terminateExecution.
    let methods = h.tab.methods();
    assert!(!methods.iter().any(|m| m == "Runtime.enable"), "{methods:?}");
    assert!(!methods.iter().any(|m| m == "Runtime.terminateExecution"), "{methods:?}");
}
