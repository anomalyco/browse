//! Regression test for #592: `eval` targeting a cross-origin iframe (real OOPIF) must fail in under 1 s with a clear
//! frame-navigated/removed error without replaying when that iframe navigates (same-origin inside the OOPIF,
//! cross-origin process swap, or removal from the parent DOM), while preserving synchronous return values from
//! self-navigating evals in both isolated and main worlds. Runs against real headless Chromium (skipped when none is
//! installed; set BROWSE_TEST_CHROME).

mod support;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use support::{Harness, Server};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// Lightweight HTTP beacon server used to prove an in-iframe eval actually started executing before navigation is
/// triggered, and to detect any accidental replay into a replacement document directly.
struct SignalServer {
    url: String,
    hits: Arc<Mutex<Vec<String>>>,
    rx: mpsc::UnboundedReceiver<String>,
}

impl SignalServer {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::unbounded_channel();
        let hits_bg = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let hits = hits_bg.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if let Some(target) = req.split_whitespace().nth(1) {
                        let target = target.to_string();
                        hits.lock().unwrap().push(target.clone());
                        let _ = tx.send(target);
                    }
                    let resp = "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { url: format!("http://127.0.0.1:{port}"), hits, rx }
    }

    async fn wait_case(&mut self, case: &str) -> String {
        let needle = format!("case={case}&");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let hit = self.rx.recv().await.expect("signal server closed");
                if hit.contains(&needle) {
                    return hit;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for eval start beacon for case={case}"))
    }

    fn hits_for(&self, case: &str) -> Vec<String> {
        let needle = format!("case={case}&");
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.contains(&needle))
            .cloned()
            .collect()
    }
}

fn pending_eval_expr(signal_url: &str, case: &str) -> String {
    format!(
        "(() => {{ new Image().src = '{signal_url}/started?case={case}&path=' + encodeURIComponent(location.pathname); return new Promise((r) => setInterval(() => {{ if (document.getElementById('never-present')) r('done'); }}, 50)); }})()"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eval_in_cross_origin_iframe_aborts_promptly_when_iframe_navigates() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };

    // Three distinct origins across two sites:
    // - parent: http://127.0.0.1:<portA>/parent
    // - iframe step 1, step 2, self-nav & removable (real OOPIF, different site): http://localhost:<portB>/...
    // - iframe step 3 (cross-origin process swap out of OOPIF): http://127.0.0.1:<portC>/step3
    let server_b = Server::start().await;
    let server_c = Server::start().await;
    let mut signal = SignalServer::start().await;
    let signal_url = signal.url.clone();

    let step3_url = server_c.page("/step3", r#"<!doctype html><body><p id="final">Step 3 landed</p></body>"#);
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
    server_b.page("/self-iso", r#"<!doctype html><body><p id="self-iso-marker">Self Iso Ready</p></body>"#);
    server_b.page("/self-main", r#"<!doctype html><body><p id="self-main-marker">Self Main Ready</p></body>"#);
    server_b.page("/removable", r#"<!doctype html><body><p id="removable-marker">Removable Ready</p></body>"#);

    let step1_cross = server_b.other_origin("/step1");
    let self_iso_cross = server_b.other_origin("/self-iso");
    let self_main_cross = server_b.other_origin("/self-main");
    let removable_cross = server_b.other_origin("/removable");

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
    let (nav_tx, nav_rx) = tokio::sync::oneshot::channel::<Instant>();
    let ((eval_err, eval_finished), _) = tokio::join!(
        async {
            let err = h
                .err(
                    "eval",
                    json!({
                        "frame": "iframe.waybox-iframe",
                        "expression": pending_eval_expr(&signal_url, "same_origin"),
                        "timeout": 15000
                    }),
                )
                .await;
            (err, Instant::now())
        },
        async {
            let hit = signal.wait_case("same_origin").await;
            assert!(hit.contains("path=%2Fstep1"), "expected start in /step1, got: {hit}");
            let _ = nav_tx.send(Instant::now());
            h.ok("click", json!({ "selector": "iframe.waybox-iframe >> frame >> #submit-step1" })).await;
        }
    );
    let triggered = nav_rx.await.unwrap();
    let reject_elapsed = eval_finished.saturating_duration_since(triggered);
    assert!(
        reject_elapsed < Duration::from_secs(1),
        "same-origin OOPIF nav eval took {reject_elapsed:?} after trigger (expected < 1 s): {eval_err}"
    );
    assert!(
        eval_err.contains("iframe") && eval_err.contains("navigated") && eval_err.contains("/step2"),
        "expected iframe-navigated error naming /step2, got: {eval_err}"
    );
    h.json("wait_for", json!({ "text": "Step 2", "timeout": 3000 })).await;
    assert_eq!(
        signal.hits_for("same_origin").len(),
        1,
        "same-origin nav eval must never replay into /step2: {:?}",
        signal.hits_for("same_origin")
    );

    // 2. Cross-origin OOPIF process swap (localhost:B -> 127.0.0.1:C) while a polling Promise eval is pending.
    let (nav_tx, nav_rx) = tokio::sync::oneshot::channel::<Instant>();
    let ((eval_err, eval_finished), _) = tokio::join!(
        async {
            let err = h
                .err(
                    "eval",
                    json!({
                        "frame": "iframe.waybox-iframe",
                        "expression": pending_eval_expr(&signal_url, "cross_origin"),
                        "timeout": 15000
                    }),
                )
                .await;
            (err, Instant::now())
        },
        async {
            let hit = signal.wait_case("cross_origin").await;
            assert!(hit.contains("path=%2Fstep2"), "expected start in /step2, got: {hit}");
            let _ = nav_tx.send(Instant::now());
            h.ok("click", json!({ "selector": "iframe.waybox-iframe >> frame >> #go-step3" })).await;
        }
    );
    let triggered = nav_rx.await.unwrap();
    let reject_elapsed = eval_finished.saturating_duration_since(triggered);
    assert!(
        reject_elapsed < Duration::from_secs(1),
        "cross-origin OOPIF swap eval took {reject_elapsed:?} after trigger (expected < 1 s): {eval_err}"
    );
    assert!(
        eval_err.contains("iframe") && eval_err.contains("navigated"),
        "expected iframe-navigated error on cross-origin swap, got: {eval_err}"
    );
    assert!(!eval_err.contains("tab closed"), "child OOPIF detach must not report tab closed: {eval_err}");
    h.json("wait_for", json!({ "text": "Step 3 landed", "timeout": 3000 })).await;
    assert_eq!(
        signal.hits_for("cross_origin").len(),
        1,
        "cross-origin swap eval must never replay into /step3: {:?}",
        signal.hits_for("cross_origin")
    );
    assert_eq!(
        h.ok("eval", json!({ "expression": "document.getElementById('final').textContent", "frame": "iframe.waybox-iframe" })).await,
        "\"Step 3 landed\""
    );

    // 3. Synchronous self-navigation inside the OOPIF preserves the return value (isolated world and main world).
    h.ok(
        "eval",
        json!({ "expression": format!("document.querySelector('iframe.waybox-iframe').src = '{self_iso_cross}'") }),
    )
    .await;
    h.json("wait_for", json!({ "text": "Self Iso Ready", "timeout": 3000 })).await;
    let iso_val = h
        .ok(
            "eval",
            json!({
                "frame": "iframe.waybox-iframe",
                "expression": format!("location.href = '{self_main_cross}'; return 'sync-iso'")
            }),
        )
        .await;
    assert_eq!(iso_val, "\"sync-iso\"");
    h.json("wait_for", json!({ "text": "Self Main Ready", "timeout": 3000 })).await;

    let main_val = h
        .ok(
            "eval",
            json!({
                "frame": "iframe.waybox-iframe",
                "world": "main",
                "expression": format!("location.href = '{removable_cross}'; return 'sync-main'")
            }),
        )
        .await;
    assert_eq!(main_val, "\"sync-main\"");
    h.json("wait_for", json!({ "text": "Removable Ready", "timeout": 3000 })).await;

    // 4. Removing the OOPIF from the parent DOM while a polling Promise eval is pending fails in < 1 s.
    let (nav_tx, nav_rx) = tokio::sync::oneshot::channel::<Instant>();
    let ((eval_err, eval_finished), _) = tokio::join!(
        async {
            let err = h
                .err(
                    "eval",
                    json!({
                        "frame": "iframe.waybox-iframe",
                        "expression": pending_eval_expr(&signal_url, "removed"),
                        "timeout": 15000
                    }),
                )
                .await;
            (err, Instant::now())
        },
        async {
            let hit = signal.wait_case("removed").await;
            assert!(hit.contains("path=%2Fremovable"), "expected start in /removable, got: {hit}");
            let _ = nav_tx.send(Instant::now());
            h.ok("eval", json!({ "expression": "document.querySelector('iframe.waybox-iframe').remove()" })).await;
        }
    );
    let triggered = nav_rx.await.unwrap();
    let reject_elapsed = eval_finished.saturating_duration_since(triggered);
    assert!(
        reject_elapsed < Duration::from_secs(1),
        "iframe removal eval took {reject_elapsed:?} after trigger (expected < 1 s): {eval_err}"
    );
    assert!(
        eval_err.contains("iframe") && eval_err.contains("removed"),
        "expected iframe-removed error, got: {eval_err}"
    );
    assert!(!eval_err.contains("tab closed"), "iframe removal must not report tab closed: {eval_err}");
    assert_eq!(
        signal.hits_for("removed").len(),
        1,
        "iframe removal eval must never replay: {:?}",
        signal.hits_for("removed")
    );
    assert_eq!(
        h.ok("eval", json!({ "expression": "document.querySelector('h1').textContent" })).await,
        "\"Checkout\""
    );
}