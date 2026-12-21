//! The browse Labs feature "clickables": elements a page makes clickable with a script get refs in the compact
//! snapshot, against a real headless Chromium (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const PAGE: &str = r#"<!doctype html>
<main>
  <div id="pick" onclick="this.textContent='Selected'">Pick me</div>
  <ul id="colors" style="cursor:pointer" onclick="event.target.textContent='Chosen'">
    <li>Blue</li><li>Green</li>
  </ul>
  <div style="cursor:pointer" onclick="0"><span>Inner span</span> of a card</div>
  <div style="cursor:pointer" onclick="0"><h3>Card title</h3><p>Card body</p></div>
  <div style="cursor:pointer">Has a <button>Real button</button></div>
  <div style="cursor:pointer" onclick="0"></div>
  <x-card></x-card>
</main>
<script>
  customElements.define("x-card", class extends HTMLElement {
    constructor() {
      super()
      this.attachShadow({ mode: "open" }).innerHTML = '<div style="cursor:pointer" onclick="this.textContent=\'Opened\'">Shadow card</div>'
    }
  })
</script>"#;

fn ref_for(snapshot: &str, line: &str) -> String {
    let at = snapshot.find(line).unwrap_or_else(|| panic!("no {line} in:\n{snapshot}"));
    let rest = &snapshot[at + line.len()..];
    let start = rest.find("ref=").unwrap_or_else(|| panic!("{line} has no ref in:\n{snapshot}")) + 4;
    rest[start..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_leaves_script_made_controls_alone_while_the_lab_is_off() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page("/clickables-off", PAGE);
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(!snapshot.contains("clickable"), "{snapshot}");
    assert!(snapshot.contains("button \"Real button\""), "{snapshot}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_offers_refs_for_script_made_controls_with_the_lab_on() {
    let Some(h) = Harness::start_with_labs().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page("/clickables-on", PAGE);
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let pick = ref_for(&snapshot, "clickable \"Pick me\"");
    let blue = ref_for(&snapshot, "clickable \"Blue\"");
    let green = ref_for(&snapshot, "clickable \"Green\"");
    let shadow = ref_for(&snapshot, "clickable \"Shadow card\"");
    assert!(pick != blue && blue != green, "{snapshot}");
    // The card is one target: the span inside it and its heading are part of its name, not lines of their own.
    assert!(snapshot.contains("clickable \"Inner span of a card\""), "{snapshot}");
    assert!(!snapshot.contains("\"Inner span\""), "{snapshot}");
    assert!(snapshot.contains("clickable \"Card title Card body\""), "{snapshot}");
    assert!(!snapshot.contains("heading \"Card title\"") && !snapshot.contains("p \"Card body\""), "{snapshot}");
    // A wrapper holding a real control leaves the control as the target; a nameless box gets nothing.
    assert!(snapshot.contains("button \"Real button\""), "{snapshot}");
    assert!(!snapshot.contains("clickable \"Has a Real button\""), "{snapshot}");
    assert_eq!(snapshot.matches("clickable").count(), 6, "{snapshot}");

    h.ok("click", json!({ "ref": green })).await;
    let rows = h.ok("snapshot", json!({})).await;
    assert!(rows.contains("clickable \"Blue\"") && rows.contains("clickable \"Chosen\"") && !rows.contains("\"Green\""), "{rows}");
    h.ok("click", json!({ "ref": pick })).await;
    h.ok("click", json!({ "ref": shadow })).await;
    let after = h.ok("snapshot", json!({})).await;
    assert!(after.contains("clickable \"Selected\"") && after.contains("clickable \"Opened\""), "{after}");

    // Rows of a table that takes clicks for them, through a slot too; the header row is not a target.
    let table = h.server.page(
        "/clickables-table",
        r#"<!doctype html><table style="cursor:pointer" onclick="event.target.closest('tr').dataset.picked = 1">
  <thead><tr><th>Name</th></tr></thead><tbody><tr><td>Ada</td></tr><tr><td>Grace</td></tr></tbody>
</table>
<x-list><div>Slotted row</div></x-list>
<script>
  customElements.define("x-list", class extends HTMLElement {
    constructor() {
      super()
      this.attachShadow({ mode: "open" }).innerHTML = '<div role="list" style="cursor:pointer"><slot></slot></div>'
    }
  })
</script>"#,
    );
    h.ok("navigate", json!({ "url": table })).await;
    let rows = h.ok("snapshot", json!({})).await;
    ref_for(&rows, "clickable \"Ada\"");
    ref_for(&rows, "clickable \"Grace\"");
    ref_for(&rows, "clickable \"Slotted row\"");
    assert!(!rows.contains("clickable \"Name\""), "{rows}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clickable_ref_refuses_a_row_that_is_no_longer_the_one_it_named() {
    let Some(h) = Harness::start_with_labs().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page(
        "/clickables-stale",
        r#"<!doctype html><ul id="rows" style="cursor:pointer" onclick="event.target.textContent = 'Chosen ' + event.target.textContent"><li>Blue</li><li>Green</li></ul>"#,
    );
    let rows = "Array.from(document.querySelectorAll('#rows li'), (li) => li.textContent).join(',')";
    h.ok("navigate", json!({ "url": page })).await;

    // The list re-renders: another row now sits where Green was.
    let green = ref_for(&h.ok("snapshot", json!({})).await, "clickable \"Green\"");
    h.ok("eval", json!({ "expression": "document.getElementById('rows').innerHTML = '<li>Red</li><li>Blue</li>'" })).await;
    let refused = h.err("click", json!({ "ref": green })).await;
    assert!(refused.contains("stale"), "{refused}");
    assert_eq!(h.ok("eval", json!({ "expression": rows })).await.trim_matches('"'), "Red,Blue");

    // The same row element now reads something else.
    let blue = ref_for(&h.ok("snapshot", json!({})).await, "clickable \"Blue\"");
    h.ok("eval", json!({ "expression": "document.querySelectorAll('#rows li')[1].textContent = 'Yellow'" })).await;
    let refused = h.err("click", json!({ "ref": blue })).await;
    assert!(refused.contains("stale"), "{refused}");
    assert_eq!(h.ok("eval", json!({ "expression": rows })).await.trim_matches('"'), "Red,Yellow");

    // A row that only moved is still the one the ref named.
    let red = ref_for(&h.ok("snapshot", json!({})).await, "clickable \"Red\"");
    h.ok("eval", json!({ "expression": "const list = document.getElementById('rows'); list.append(list.firstElementChild)" })).await;
    h.ok("click", json!({ "ref": red })).await;
    assert_eq!(h.ok("eval", json!({ "expression": rows })).await.trim_matches('"'), "Yellow,Chosen Red");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_count_outside_main_takes_only_clickables_the_snapshot_would_show() {
    let Some(h) = Harness::start_with_labs().await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let page = h.server.page(
        "/clickables-outside",
        r#"<!doctype html><div style="cursor:pointer" onclick="0">Outside card</div><div style="cursor:pointer;width:40px;height:40px" onclick="0"></div><main><h1>Inside</h1><p>Body</p></main>"#,
    );
    h.ok("navigate", json!({ "url": page })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.contains("1 control outside it is not shown"), "{snapshot}");
    let everything = h.ok("snapshot", json!({ "within": "body" })).await;
    assert_eq!(everything.matches("clickable").count(), 1, "{everything}");
}
