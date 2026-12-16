//! Regression test for #592: `eval` targeting a cross-origin iframe (real OOPIF) must fail promptly with a clear
//! frame-navigated error instead of hanging until timeout when that iframe navigates (both same-origin inside the
//! OOPIF and cross-origin/cross-site process swap). Runs against real headless Chromium (skipped when none is
//! installed; set BROWSE_TEST_CHROME).

mod support;

use std::time::{Duration, Instant};

use serde_json::json;
use support::{Harness, Server};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eval_in_cross_origin_iframe_aborts_promptly_when_iframe_navigates() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };

    // Three distinct origins across two sites:
    // - parent: http://127.0.0.1:<portA>/parent
    // - iframe step 1 & step 2 (real OOPIF, different site): http://localhost:<portB>/step1 -> /step2
    // - iframe step 3 (cross-origin process swap out of OOPIF): http://127.0.0.1:<portC>/step3
    let server_b = Server::start().await;
    let server_c = Server::start().await;

    let step3_url = server_c.page("/step3", "<!doctype html><body><p id=\"final\">Step 3 landed</p></body>");
    server_b.page(
        "/step1",
        r#"<!doctype html><body>
<form action="/step2" method="get">
  <button id="submit-step1" type="submit">Continue to step 2</button>
</form>
</body>"#,
    );
    server_b.page(
        "/step2",
        &format!(
            r#"<!doctype html><body>
<p id="step2-marker">Step 2</p>
<a id="go-step3" href="{step3_url}">Continue to step 3</a>
</body>"#
        ),
    );

    let step1_cross = server_b.other_origin("/step1");
    let parent_url = h.server.page(
        "/parent",
        &format!(
            r#"<!doctype html><body><h1>Checkout</h1>
<iframe class="waybox-iframe" src="{step1_cross}" style="width:600px;height:400px"></iframe>
</body>"#
        ),
    );

    h.json("navigate", json!({ "url": parent_url, "waitUntil": "settle" })).await;
    assert_eq!(
        h.ok("eval", json!({ "expression": "document.getElementById('submit-step1').textContent", "frame": "iframe.waybox-iframe" })).await,
        "\"Continue to step 2\""
    );
    // Confirm the iframe really is an out-of-process iframe on a child CDP session.
    assert!(
        h.tab.calls().iter().any(|(_, session, _)| session != &h.tab.session),
        "expected cross-origin iframe to run on a child OOPIF CDP session"
    );

    // 1. Same-origin navigation inside the OOPIF while a polling Promise eval is pending (15 s timeout).
    let eval_args = json!({
        "frame": "iframe.waybox-iframe",
        "expression": "new Promise((r) => setInterval(() => { if (document.getElementById('never-present')) r('done'); }, 50))",
        "timeout": 15000
    });
    let started = Instant::now();
    let (eval_err, _) = tokio::join!(
        h.err("eval", eval_args.clone()),
        async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            h.ok("click", json!({ "selector": "iframe.waybox-iframe >> frame >> #submit-step1" })).await;
        }
    );
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(3), "same-origin OOPIF nav eval took {elapsed:?}: {eval_err}");
    assert!(
        eval_err.contains("iframe") && eval_err.contains("navigated") && eval_err.contains("/step2"),
        "expected iframe-navigated error naming /step2, got: {eval_err}"
    );

    // Wait for step 2 to be ready inside the iframe before starting the cross-origin swap case.
    h.json("wait_for", json!({ "text": "Step 2", "timeout": 3000 })).await;

    // 2. Cross-origin OOPIF process swap (localhost:B -> 127.0.0.1:C) while a polling Promise eval is pending.
    let started = Instant::now();
    let (eval_err, _) = tokio::join!(
        h.err("eval", eval_args),
        async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            h.ok("click", json!({ "selector": "iframe.waybox-iframe >> frame >> #go-step3" })).await;
        }
    );
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(3), "cross-origin OOPIF swap eval took {elapsed:?}: {eval_err}");
    assert!(
        eval_err.contains("iframe") && eval_err.contains("navigated"),
        "expected iframe-navigated error on cross-origin swap, got: {eval_err}"
    );
    assert!(!eval_err.contains("tab closed"), "child OOPIF detach must not report tab closed: {eval_err}");

    // Tab and new iframe document remain healthy after the swap.
    h.json("wait_for", json!({ "text": "Step 3 landed", "timeout": 3000 })).await;
    assert_eq!(
        h.ok("eval", json!({ "expression": "document.getElementById('final').textContent", "frame": "iframe.waybox-iframe" })).await,
        "\"Step 3 landed\""
    );
}