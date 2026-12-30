//! A wheel scroll over an element inside a scrollable list moves the list once, against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_over_a_row_moves_its_list_once() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/list",
        r#"<!doctype html><div id="list" style="height:200px;overflow:auto"></div><div style="height:3000px">More page</div>
<script>for (let i = 1; i <= 100; i++) list.insertAdjacentHTML("beforeend", `<p id="row${i}">Row ${i}</p>`)</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("scroll", json!({ "selector": "#row2", "deltaY": 300 })).await;
    let moved = h.ok("eval", json!({ "expression": "[document.getElementById('list').scrollTop, scrollY]" })).await;
    assert_eq!(moved, "[300,0]", "the list moves by deltaY, not twice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_to_edge_does_not_wheel_unwheelable_or_clipped_boxes() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/unwheelable",
        r#"<!doctype html><body style="margin:0">
<div id="hidden-box" style="width:200px;height:120px;overflow:hidden"><div style="height:800px">hidden</div></div>
<div id="clip-box" style="width:200px;height:120px;overflow:clip"><div style="height:800px">clip</div></div>
<div id="wrapper" style="width:200px;height:100px;overflow:auto">
  <div style="height:150px">spacer</div>
  <div id="clipped-box" style="width:150px;height:100px;overflow:auto"><div style="height:700px">clipped</div></div>
</div>
<div style="height:3000px">More page</div>
</body>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    h.ok("scroll", json!({ "selector": "#hidden-box", "to": "bottom" })).await;
    let after_hidden = h.ok("eval", json!({ "expression": "[document.getElementById('hidden-box').scrollTop, scrollY]" })).await;
    assert_eq!(after_hidden, "[680,0]", "overflow:hidden scrolls directly without moving the outer page");

    h.ok("scroll", json!({ "selector": "#clip-box", "to": "bottom" })).await;
    let after_clip = h.ok("eval", json!({ "expression": "scrollY" })).await;
    assert_eq!(after_clip, "0", "overflow:clip does not wheel the outer page");

    h.ok("scroll", json!({ "selector": "#clipped-box", "to": "bottom" })).await;
    let after_clipped = h
        .ok(
            "eval",
            json!({ "expression": "[document.getElementById('clipped-box').scrollTop, document.getElementById('wrapper').scrollTop, scrollY]" }),
        )
        .await;
    assert_eq!(after_clipped, "[600,0,0]", "fully clipped box scrolls directly without moving outer scrollers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_into_view_scrolls_clipped_child_inside_scaled_scroller() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/scaled",
        r#"<!doctype html><body style="margin:0">
<div id="box" style="width:200px;height:200px;overflow:auto;transform:scale(0.5);transform-origin:0 0">
  <div style="height:260px"></div>
  <div id="child" style="height:40px">target</div>
  <div style="height:200px"></div>
</div>
</body>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("scroll", json!({ "selector": "#child" })).await;
    let moved = h.ok("eval", json!({ "expression": "document.getElementById('box').scrollTop > 0" })).await;
    assert_eq!(moved, "true", "clipped child inside scale(0.5) overflow:auto box must be scrolled into view");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_into_view_does_not_wheel_scrollable_overlay_covering_nested_box() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/covered-nested",
        r#"<!doctype html><body style="margin:0">
<div id="box" style="width:200px;height:200px;overflow:auto">
  <div style="height:400px"></div>
  <div id="child" style="height:40px">target</div>
  <div style="height:200px"></div>
</div>
<div id="overlay" style="position:fixed;left:0;top:0;width:220px;height:220px;overflow:auto;z-index:10">
  <div style="height:1000px">overlay</div>
</div>
<div style="height:3000px">More page</div>
</body>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    // Park the pointer inside #box (over #overlay) so pointer reuse is also hit-tested.
    h.ok("hover", json!({ "x": 100, "y": 100 })).await;
    h.ok("scroll", json!({ "selector": "#child" })).await;
    let after = h
        .ok(
            "eval",
            json!({ "expression": "[document.getElementById('overlay').scrollTop, scrollY, document.getElementById('box').scrollTop > 0]" }),
        )
        .await;
    assert_eq!(after, "[0,0,true]", "covered nested box must defer to scrollIntoView without wheeling the overlay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scroll_to_bottom_skips_wheel_when_full_viewport_modal_rejects_all_candidates() {
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/modal-edge",
        r#"<!doctype html><body style="margin:0">
<div style="height:3000px">page</div>
<div id="modal" style="position:fixed;inset:0;overflow:auto;z-index:10">
  <div style="height:3000px">modal</div>
</div>
</body>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    h.ok("scroll", json!({ "to": "bottom" })).await;
    let after = h
        .ok(
            "eval",
            json!({ "expression": "[document.getElementById('modal').scrollTop, scrollY > 0, scrollY + document.documentElement.clientHeight >= document.documentElement.scrollHeight - 2]" }),
        )
        .await;
    assert_eq!(after, "[0,true,true]", "scroll({{ to: 'bottom' }}) must jump via scrollTo without wheeling the modal");
}
