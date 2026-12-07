//! Snapshot refs bound to the elements a capture saw: a warm compact snapshot is one page call with small arguments,
//! and refs keep their element through lookalikes, re-renders, iframes and `within`. Needs a headless Chromium (set
//! BROWSE_TEST_CHROME); skipped when none is installed.

mod support;

use std::time::Instant;

use serde_json::json;
use support::Harness;

macro_rules! harness {
    () => {
        match Harness::start(false).await {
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

/// The perf bench's /complex fixture: about 2,000 elements (200 table rows with a field, a button and a link each).
fn complex_page() -> String {
    let rows: String = (0..200)
        .map(|i| format!("<tr><td>{i}</td><td><span class=n>Item number {i}</span></td><td><input aria-label=\"qty {i}\" value=\"{}\"></td><td><button onclick=\"this.textContent='ok {i}'\">Buy {i}</button> <a href=\"#r{i}\">link {i}</a></td></tr>", i % 7))
        .collect();
    let nav: String = (0..50).map(|i| format!("<li><a href=\"#s{i}\">Section {i}</a></li>")).collect();
    format!(
        "<!doctype html><html><head><title>complex</title></head><body><header><nav><ul>{nav}</ul></nav></header><main><h1>Complex</h1><label for=q>Search</label><input id=q><button id=go onclick=\"document.getElementById('out').textContent='clicked '+document.getElementById('q').value\">Go</button><div id=out></div><table><tbody>{rows}</tbody></table></main></body></html>"
    )
}

fn p50(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values[(values.len() - 1) / 2]
}

/// A warm compact snapshot of the complex page sends one command (the capture) and no ref list back to the page.
/// BROWSE_REF_BINDING_REPORT=1 only prints the numbers, so the same test can measure a build without the binding.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn warm_snapshot_is_one_small_call() {
    let h = harness!();
    let report_only = std::env::var("BROWSE_REF_BINDING_REPORT").is_ok();
    let url = h.server.page("/complex", &complex_page());
    h.json("navigate", json!({ "url": url })).await;
    h.ok("snapshot", json!({})).await;
    let (mut commands, mut calls, mut bytes, mut times) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..15 {
        let before = h.tab.calls().len();
        let started = Instant::now();
        let snapshot = h.ok("snapshot", json!({})).await;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        assert!(snapshot.contains("heading \"Complex\""), "{snapshot}");
        let sent: Vec<_> = h.tab.calls()[before..].to_vec();
        commands.push(sent.len());
        calls.push(sent.iter().filter(|(method, ..)| method == "Runtime.callFunctionOn").count());
        bytes.push(sent.iter().map(|(method, _, params)| method.len() + params.to_string().len()).sum::<usize>());
    }
    eprintln!(
        "warm compact snapshot, complex: commands {commands:?}, callFunctionOn {calls:?}, command bytes {bytes:?}, wall p50 {:.1} ms (min {:.1})",
        p50(times.clone()),
        times.iter().cloned().fold(f64::MAX, f64::min)
    );
    if report_only {
        return;
    }
    assert!(commands.iter().all(|&n| n == 1), "{commands:?}");
    assert!(bytes.iter().all(|&n| n <= 1_500), "{bytes:?}");
}

const REFS: &str = r#"<!doctype html><html><head><title>Refs</title></head><body><main>
<section id="list"><h2>Orders</h2><div class="row"><button onclick="this.dataset.clicked = 'yes'">Open</button></div></section>
<button id="keep" onclick="this.dataset.clicked = 'yes'">Keep</button>
<iframe title="Inner" srcdoc="<div><button onclick=&quot;this.dataset.clicked = 'yes'&quot;>Pay</button></div>" style="width:300px;height:80px"></iframe>
</main></body></html>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_follow_the_captured_element() {
    let h = harness!();
    let url = h.server.page("/bound", REFS);
    h.json("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let open = ref_of(&snapshot, "button \"Open\"");
    let pay = ref_of(&snapshot, "button \"Pay\"");
    let keep = ref_of(&snapshot, "button \"Keep\"");

    // A lookalike row inserted before the ref's row takes over its nth-of-type selector, not the ref.
    h.ok("eval", json!({ "expression": "const row = document.querySelector('.row'); const twin = row.cloneNode(true); twin.id = 'twin'; row.before(twin); return 1" })).await;
    h.ok("click", json!({ "ref": open })).await;
    let clicked = h.ok("eval", json!({ "expression": "Array.from(document.querySelectorAll('.row button')).map((b) => b.dataset.clicked ?? null)" })).await;
    assert_eq!(clicked, "[null,\"yes\"]");

    // The same inside an iframe.
    h.ok("eval", json!({ "expression": "const doc = document.querySelector('iframe').contentDocument; const box = doc.querySelector('div'); box.before(box.cloneNode(true)); return 1" })).await;
    h.ok("click", json!({ "ref": pay })).await;
    let clicked = h.ok("eval", json!({ "expression": "Array.from(document.querySelector('iframe').contentDocument.querySelectorAll('button')).map((b) => b.dataset.clicked ?? null)" })).await;
    assert_eq!(clicked, "[null,\"yes\"]");

    // A re-render replaces the element: the ref falls back to its selector, role and name.
    h.ok("eval", json!({ "expression": "const b = document.getElementById('keep'); b.replaceWith(b.cloneNode(true)); return 1" })).await;
    h.ok("click", json!({ "ref": keep })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('keep').dataset.clicked" })).await, "\"yes\"");

    // A fresh snapshot binds to the current elements; within a ref captures from the bound element, and binds its own.
    let snapshot = h.ok("snapshot", json!({})).await;
    let open = snapshot.lines().rfind(|l| l.contains("button \"Open\"")).map(|l| ref_of(l, "Open")).unwrap();
    h.ok("eval", json!({ "expression": "const row = document.querySelectorAll('.row')[1]; const twin = row.cloneNode(true); delete twin.querySelector('button').dataset.clicked; row.before(twin); return 1" })).await;
    let within = h.ok("snapshot", json!({ "within": open })).await;
    h.ok("click", json!({ "ref": ref_of(&within, "button \"Open\"") })).await;
    let clicked = h.ok("eval", json!({ "expression": "Array.from(document.querySelectorAll('.row button')).map((b) => b.dataset.clicked ?? null)" })).await;
    assert_eq!(clicked, "[null,null,\"yes\"]", "the ref keeps the row it was captured from");
}