//! Reaching into iframes and the page's own world, against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME): a within snapshot keeps earlier refs, and misses say where the target is (issue #697).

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

/// A snapshot scoped to an iframe leaves the earlier full snapshot's refs working, and a selector that only matches
/// inside the iframe fails naming it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_within_snapshot_leaves_earlier_refs_working() {
    let h = harness!(false);
    h.server.page("/cells", r#"<!doctype html><label>Code <input id="code"></label>"#);
    let url = h.server.page(
        "/notebook",
        r#"<!doctype html><title>Notebook</title><h1>Notebook</h1><button onclick="document.title='saved'">Save</button><iframe title="Notebook editor cells" src="/cells"></iframe>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let full = h.ok("snapshot", json!({ "interactive": true })).await;
    let save = ref_of(&full, "button \"Save\"");
    let scoped = h.ok("snapshot", json!({ "within": "iframe[title=\"Notebook editor cells\"]", "interactive": true })).await;
    assert!(!scoped.contains("Save"), "{scoped}");
    h.json("fill", json!({ "ref": ref_of(&scoped, "textbox \"Code\""), "value": "print(1)" })).await;
    h.json("click", json!({ "ref": save })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"saved\"");

    let missed = h.err("click", json!({ "selector": "#code", "timeout": 300 })).await;
    assert!(missed.contains("It matches inside iframe[title=\"Notebook editor cells\"]"), "{missed}");
}

/// In a frameset, an unnamed <frame> is suggested as css=frame, never a bare `frame` that reads as entering a frame;
/// the suggested chain works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_frameset_miss_suggests_a_working_chain() {
    let h = harness!(false);
    h.server.page("/left", r#"<!doctype html><p>Menu</p>"#);
    h.server.page("/right", r#"<!doctype html><button onclick="top.document.title='go'">Go</button>"#);
    let url = h.server.page("/frames", r#"<html><head><title>Frames</title></head><frameset cols="50%,50%"><frame src="/left"><frame src="/right"></frameset></html>"#);
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("wait_for", json!({ "text": "Go" })).await;
    let missed = h.err("click", json!({ "selector": "role=button[name=\"Go\"]", "timeout": 300 })).await;
    assert!(missed.contains("It matches inside css=frame >> nth=1"), "{missed}");
    h.json("click", json!({ "selector": "css=frame >> nth=1 >> frame >> role=button[name=\"Go\"]" })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"go\"");
}

/// An isolated-world eval that fails on a missing global suggests world "main" without probing whether the page's
/// main world defines it, so present and absent names get the same hint.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eval_suggests_the_main_world_for_page_globals() {
    let h = harness!(false);
    let url = h.server.page("/widget", r#"<!doctype html><title>Widget</title><script>window.turnstile = { render: () => "rendered" }</script>"#);
    h.ok("navigate", json!({ "url": url })).await;
    let missing = h.err("eval", json!({ "expression": "window.turnstile.render()" })).await;
    assert!(missing.contains("If `turnstile` is a page global") && missing.contains("world: \"main\""), "{missing}");
    let undefined = h.err("eval", json!({ "expression": "turnstile.render()" })).await;
    assert!(undefined.contains("If `turnstile` is a page global") && undefined.contains("world: \"main\""), "{undefined}");
    let absent = h.err("eval", json!({ "expression": "nothingHere.render()" })).await;
    assert!(absent.contains("If `nothingHere` is a page global") && absent.contains("world: \"main\""), "{absent}");
    assert_eq!(h.ok("eval", json!({ "expression": "window.turnstile.render()", "world": "main" })).await, "\"rendered\"");
}

/// With the Labs feature on, input tools take eval's frame; off, they refuse it naming the toggle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn input_tools_take_frame_with_its_lab_on() {
    let Some(h) = Harness::start_labs(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    h.server.page("/cells", r#"<!doctype html><label>Code <input id="code"></label><button onclick="document.title='ran'">Run</button>"#);
    let url = h.server.page("/notebook", r#"<!doctype html><title>Notebook</title><iframe title="Cells" src="/cells"></iframe>"#);
    h.ok("navigate", json!({ "url": url })).await;
    h.json("fill", json!({ "frame": "iframe[title=Cells]", "selector": "#code", "value": "print(1)" })).await;
    h.json("click", json!({ "frame": "iframe[title=Cells]", "selector": "role=button[name=\"Run\"]" })).await;
    let inside = h.ok("eval", json!({ "frame": "iframe[title=Cells]", "expression": "[document.title, document.getElementById('code').value]" })).await;
    assert_eq!(inside, r#"["ran","print(1)"]"#);
    drop(h);

    let off = harness!(false);
    let url = off.server.page("/notebook", r#"<!doctype html><iframe title="Cells" srcdoc="<input id=code>"></iframe>"#);
    off.ok("navigate", json!({ "url": url })).await;
    let refused = off.err("fill", json!({ "frame": "iframe[title=Cells]", "selector": "#code", "value": "x" })).await;
    assert!(refused.contains("\"Iframe option for input tools\" under labs"), "{refused}");
}
