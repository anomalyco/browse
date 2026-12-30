//! Auto-scoping snapshots to open modal dialogs inside open shadow roots against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME) (issue #782).

mod support;

use serde_json::json;
use support::Harness;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scopes_to_open_shadow_dialog_and_finds_and_clicks_its_controls() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/shadow-dialog",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<my-dialog></my-dialog>
<script>
  customElements.define("my-dialog", class extends HTMLElement {
    connectedCallback() {
      const root = this.attachShadow({ mode: "open" });
      root.innerHTML = '<dialog><h2>Delete 3 files?</h2><button id="del">Delete</button><button>Keep</button></dialog>';
      root.getElementById("del").onclick = () => { document.title = "deleted"; };
      root.querySelector("dialog").showModal();
    }
  });
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.contains(r#"dialog "Delete 3 files?" [open=true]"#), "{snapshot}");
    assert!(snapshot.contains(r#"heading "Delete 3 files?" [level=2]"#), "{snapshot}");
    assert!(snapshot.contains(r#"button "Delete" [ref="#), "{snapshot}");
    assert!(snapshot.contains(r#"button "Keep" [ref="#), "{snapshot}");
    assert!(!snapshot.contains("New file"), "{snapshot}");
    assert!(!snapshot.contains("scoped to <main>"), "{snapshot}");

    let found = h.ok("snapshot", json!({ "find": "Delete" })).await;
    assert!(found.contains("Delete 3 files?"), "{found}");
    assert!(found.contains(r#"button "Delete" [ref="#), "{found}");
    assert!(!found.contains("No snapshot lines matched"), "{found}");

    let delete_ref = ref_of(&found, r#"button "Delete""#);
    h.ok("click", json!({ "ref": delete_ref })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"deleted\"");

    // Closed and hidden shadow dialogs do not hijack scoping away from <main> or deepen following controls.
    let closed_url = h.server.page(
        "/shadow-dialog-closed",
        r#"<!doctype html>
<main><h1>Files</h1><closed-dialog></closed-dialog><button>New file</button></main>
<hidden-dialog hidden></hidden-dialog>
<script>
  document.querySelector("closed-dialog").attachShadow({ mode: "open" }).innerHTML =
    '<dialog><h6>Closed</h6><button>Ghost</button></dialog>';
  const hiddenRoot = document.querySelector("hidden-dialog").attachShadow({ mode: "open" });
  hiddenRoot.innerHTML = '<div role="dialog" aria-modal="true"><h6>Hidden</h6><button>Invisible</button></div>';
</script>"#,
    );
    h.ok("navigate", json!({ "url": closed_url })).await;
    let closed = h.ok("snapshot", json!({ "depth": 2 })).await;
    assert!(closed.contains(r#"button "New file" [ref="#), "{closed}");
    assert!(!closed.contains("Ghost") && !closed.contains("Invisible"), "{closed}");

    // Inert and aria-hidden dialogs are excluded from dialogs so scoping stays on <main>.
    let excluded_url = h.server.page(
        "/shadow-dialog-excluded",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<div role="dialog" aria-modal="true" inert><h2>Inert modal</h2><button>InertBtn</button></div>
<div role="dialog" aria-hidden="true"><h2>Aria hidden</h2><button>HiddenBtn</button></div>
<div inert><dialog open><h2>Inert non-modal</h2><button>NonModalBtn</button></dialog></div>
<dialog id="self-inert" inert><h2>Self inert</h2><button>SelfBtn</button></dialog>
<script>document.getElementById("self-inert").showModal();</script>"#,
    );
    h.ok("navigate", json!({ "url": excluded_url })).await;
    let excluded = h.ok("snapshot", json!({})).await;
    assert!(excluded.contains("scoped to <main>"), "{excluded}");
    assert!(excluded.contains(r#"button "New file" [ref="#), "{excluded}");
    assert!(
        !excluded.contains("InertBtn")
            && !excluded.contains("HiddenBtn")
            && !excluded.contains("NonModalBtn")
            && !excluded.contains("SelfBtn"),
        "{excluded}"
    );

    // A native showModal() dialog escapes ancestor [inert] (including an inert shadow host).
    let escaped_url = h.server.page(
        "/shadow-dialog-escapes-inert",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<div inert><escaped-dialog inert></escaped-dialog></div>
<script>
  const root = document.querySelector("escaped-dialog").attachShadow({ mode: "open" });
  root.innerHTML = '<dialog><h2>Escaped</h2><button id="ok">Confirm</button></dialog>';
  root.getElementById("ok").onclick = () => { document.title = "escaped-ok"; };
  root.querySelector("dialog").showModal();
</script>"#,
    );
    h.ok("navigate", json!({ "url": escaped_url })).await;
    let escaped = h.ok("snapshot", json!({})).await;
    assert!(escaped.contains(r#"dialog "Escaped" [open=true]"#), "{escaped}");
    assert!(!escaped.contains("New file"), "{escaped}");
    h.ok("click", json!({ "ref": ref_of(&escaped, r#"button "Confirm""#) })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"escaped-ok\"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scopes_to_shadow_aria_modal_and_keeps_non_modal_open_dialog_with_page() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let aria_url = h.server.page(
        "/shadow-aria-modal",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<aria-modal></aria-modal>
<script>
  const root = document.querySelector("aria-modal").attachShadow({ mode: "open" });
  root.innerHTML = '<div role="DIALOG" aria-modal="TRUE"><div role="HEADING" aria-level="2">Confirm move</div><button id="go">Proceed</button></div>';
  root.getElementById("go").onclick = () => { document.title = "moved"; };
</script>"#,
    );
    h.ok("navigate", json!({ "url": aria_url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.contains(r#"dialog "Confirm move""#), "{snapshot}");
    assert!(snapshot.contains(r#"button "Proceed" [ref="#), "{snapshot}");
    assert!(!snapshot.contains("New file"), "{snapshot}");
    h.ok("click", json!({ "ref": ref_of(&snapshot, r#"button "Proceed""#) })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"moved\"");

    let alert_url = h.server.page(
        "/shadow-alertdialog",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<alert-modal></alert-modal>
<script>
  document.querySelector("alert-modal").attachShadow({ mode: "open" }).innerHTML =
    '<div role="AlertDialog" aria-modal="True"><h2>Session expired</h2><button>Reload</button></div>';
</script>"#,
    );
    h.ok("navigate", json!({ "url": alert_url })).await;
    let alert_snap = h.ok("snapshot", json!({})).await;
    assert!(alert_snap.contains(r#"alertdialog "Session expired""#), "{alert_snap}");
    assert!(alert_snap.contains(r#"button "Reload" [ref="#), "{alert_snap}");
    assert!(!alert_snap.contains("New file"), "{alert_snap}");

    // A non-modal <dialog open> matches light-DOM behavior: show the whole page instead of scoping to <main>.
    let non_modal_url = h.server.page(
        "/shadow-non-modal",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<tip-dialog></tip-dialog>
<script>
  document.querySelector("tip-dialog").attachShadow({ mode: "open" }).innerHTML =
    '<dialog open><h2>Tip</h2><button>Dismiss</button></dialog>';
</script>"#,
    );
    h.ok("navigate", json!({ "url": non_modal_url })).await;
    let non_modal = h.ok("snapshot", json!({})).await;
    assert!(non_modal.contains(r#"button "New file" [ref="#), "{non_modal}");
    assert!(non_modal.contains(r#"button "Dismiss" [ref="#), "{non_modal}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn captures_and_clicks_slotted_content_in_shadow_dialog() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/shadow-slotted",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<slotted-dialog>
  <h2>Delete 3 files?</h2>
  <button onclick="document.title = 'slotted-deleted'">Delete</button>
  <button>Keep</button>
</slotted-dialog>
<script>
  customElements.define("slotted-dialog", class extends HTMLElement {
    connectedCallback() {
      const root = this.attachShadow({ mode: "open" });
      root.innerHTML = '<dialog><slot style="display:block"><h4>Fallback heading</h4><button>Fallback action</button>Fallback text</slot></dialog>';
      root.querySelector("dialog").showModal();
    }
  });
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(snapshot.contains(r#"- dialog "Delete 3 files?" [open=true]"#), "{snapshot}");
    assert!(snapshot.contains(r#"  - heading "Delete 3 files?" [level=2]"#), "{snapshot}");
    assert!(snapshot.contains(r#"    - button "Delete" [ref="#), "{snapshot}");
    assert!(snapshot.contains(r#"    - button "Keep" [ref="#), "{snapshot}");
    assert!(!snapshot.contains("Fallback") && !snapshot.contains("New file"), "{snapshot}");

    // Scoping directly to a <slot> traverses its assigned nodes instead of inactive fallback children.
    let slot_snap = h.ok("snapshot", json!({ "within": "slotted-dialog >> slot" })).await;
    assert!(slot_snap.contains(r#"- heading "Delete 3 files?" [level=2]"#), "{slot_snap}");
    assert!(slot_snap.contains(r#"  - button "Delete" [ref="#), "{slot_snap}");
    assert!(slot_snap.contains(r#"  - button "Keep" [ref="#), "{slot_snap}");
    assert!(!slot_snap.contains("Fallback") && !slot_snap.contains("visible text"), "{slot_snap}");

    // Scoping above the host must not visit the slotted button twice.
    let whole = h.ok("snapshot", json!({ "within": "body" })).await;
    assert_eq!(whole.lines().filter(|l| l.contains(r#"button "Delete""#)).count(), 1, "{whole}");

    let found = h.ok("snapshot", json!({ "find": "Delete" })).await;
    assert!(found.contains(r#"button "Delete" [ref="#), "{found}");
    h.ok("click", json!({ "ref": ref_of(&found, r#"button "Delete""#) })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"slotted-deleted\"");

    // Non-heading assigned content still suppresses the fallback heading; an empty slot uses it.
    let fallback_url = h.server.page(
        "/shadow-slot-fallback",
        r#"<!doctype html>
<main><button>New file</button></main>
<fb-dialog><p>Body only</p><button>OK</button></fb-dialog>
<script>
  const root = document.querySelector("fb-dialog").attachShadow({ mode: "open" });
  root.innerHTML = '<dialog><slot><h2>Fallback title</h2></slot></dialog>';
  root.querySelector("dialog").showModal();
</script>"#,
    );
    h.ok("navigate", json!({ "url": fallback_url })).await;
    let assigned_no_heading = h.ok("snapshot", json!({})).await;
    assert!(assigned_no_heading.contains("- dialog [open=true]"), "{assigned_no_heading}");
    assert!(!assigned_no_heading.contains("Fallback title"), "{assigned_no_heading}");
    h.ok("eval", json!({ "expression": "document.querySelector('fb-dialog').innerHTML = 'Plain warning text<button>OK</button>'" })).await;
    let slot_text = h.ok("snapshot", json!({ "within": "fb-dialog >> slot" })).await;
    assert!(slot_text.contains("1 visible text block is not shown"), "{slot_text}");
    assert!(slot_text.contains(r#"button "OK" [ref="#), "{slot_text}");
    h.ok("eval", json!({ "expression": "document.querySelector('fb-dialog').innerHTML = ''" })).await;
    let empty_slot = h.ok("snapshot", json!({})).await;
    assert!(empty_slot.contains(r#"- dialog "Fallback title" [open=true]"#), "{empty_slot}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scopes_to_nested_shadow_modal_and_picks_topmost_stacked_modal() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let nested_url = h.server.page(
        "/shadow-nested",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<outer-shell></outer-shell>
<script>
  const outer = document.querySelector("outer-shell").attachShadow({ mode: "open" });
  outer.innerHTML = '<inner-modal></inner-modal>';
  const inner = outer.querySelector("inner-modal").attachShadow({ mode: "open" });
  inner.innerHTML = '<dialog><h2>Nested confirm</h2><button id="ok">Confirm</button></dialog>';
  inner.getElementById("ok").onclick = () => { document.title = "nested-ok"; };
  inner.querySelector("dialog").showModal();
</script>"#,
    );
    h.ok("navigate", json!({ "url": nested_url })).await;
    let nested = h.ok("snapshot", json!({})).await;
    assert!(nested.contains(r#"dialog "Nested confirm" [open=true]"#), "{nested}");
    assert!(nested.contains(r#"button "Confirm" [ref="#), "{nested}");
    assert!(!nested.contains("New file"), "{nested}");
    h.ok("click", json!({ "ref": ref_of(&nested, r#"button "Confirm""#) })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"nested-ok\"");

    let stacked_url = h.server.page(
        "/shadow-stacked",
        r#"<!doctype html>
<main><h1>Files</h1><button>New file</button></main>
<shadow-modal></shadow-modal>
<dialog id="light"><h2>Light modal</h2><button>Light action</button></dialog>
<script>
  const root = document.querySelector("shadow-modal").attachShadow({ mode: "open" });
  root.innerHTML = '<dialog><h2>Shadow modal</h2><button>Shadow action</button></dialog>';
  // Open light first, then shadow second so shadow is topmost despite coming earlier in DOM order.
  document.getElementById("light").showModal();
  root.querySelector("dialog").showModal();
</script>"#,
    );
    h.ok("navigate", json!({ "url": stacked_url })).await;
    let shadow_top = h.ok("snapshot", json!({})).await;
    assert!(shadow_top.contains(r#"dialog "Shadow modal" [open=true]"#), "{shadow_top}");
    assert!(!shadow_top.contains("Light modal") && !shadow_top.contains("New file"), "{shadow_top}");

    // Re-open the light dialog on top of the shadow dialog.
    h.ok("eval", json!({ "expression": "(() => { const d = document.getElementById('light'); d.close(); d.showModal(); })()" })).await;
    let light_top = h.ok("snapshot", json!({})).await;
    assert!(light_top.contains(r#"dialog "Light modal" [open=true]"#), "{light_top}");
    assert!(!light_top.contains("Shadow modal") && !light_top.contains("New file"), "{light_top}");

    // An ARIA confirmation nested inside a native showModal() wins over the outer native dialog and blocked ARIA modals.
    let nested_aria_url = h.server.page(
        "/shadow-aria-in-native",
        r#"<!doctype html>
<main><button>New file</button></main>
<div role="dialog" aria-modal="true"><h2>Behind</h2><button>BehindBtn</button></div>
<host-dialog>
  <div role="alertdialog" aria-modal="true">
    <h3>Really delete?</h3>
    <button onclick="document.title = 'confirmed'">Yes delete</button>
  </div>
</host-dialog>
<script>
  const root = document.querySelector("host-dialog").attachShadow({ mode: "open" });
  root.innerHTML = '<dialog><h2>Outer native</h2><button>OuterBtn</button><slot></slot></dialog>';
  root.querySelector("dialog").showModal();
</script>"#,
    );
    h.ok("navigate", json!({ "url": nested_aria_url })).await;
    let nested_aria = h.ok("snapshot", json!({})).await;
    assert!(nested_aria.contains(r#"alertdialog "Really delete?""#), "{nested_aria}");
    assert!(!nested_aria.contains("OuterBtn") && !nested_aria.contains("BehindBtn") && !nested_aria.contains("New file"), "{nested_aria}");
    h.ok("click", json!({ "ref": ref_of(&nested_aria, r#"button "Yes delete""#) })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"confirmed\"");

    // Partially overlapping ARIA siblings whose centers are both visible resolve by paint order at their overlap.
    let overlap_url = h.server.page(
        "/shadow-aria-overlap",
        r#"<!doctype html>
<style>body{margin:0}</style>
<main><button>New file</button></main>
<div id="h1"></div>
<div id="h2"></div>
<script>
  const s1 = document.getElementById("h1").attachShadow({ mode: "open" });
  s1.innerHTML = '<div role="dialog" aria-modal="true" style="position:fixed;left:0;top:0;width:200px;height:200px;z-index:20;background:#fff"><h2>Top</h2><button>TopBtn</button></div>';
  const s2 = document.getElementById("h2").attachShadow({ mode: "open" });
  s2.innerHTML = '<div role="dialog" aria-modal="true" style="position:fixed;left:120px;top:120px;width:200px;height:200px;z-index:10;background:#eee"><h2>Bottom</h2><button>BottomBtn</button></div>';
</script>"#,
    );
    h.ok("navigate", json!({ "url": overlap_url })).await;
    let overlap = h.ok("snapshot", json!({})).await;
    assert!(overlap.contains(r#"dialog "Top""#), "{overlap}");
    assert!(overlap.contains(r#"button "TopBtn" [ref="#), "{overlap}");
    assert!(!overlap.contains("BottomBtn") && !overlap.contains("New file"), "{overlap}");

    // An unrelated overlay covering the topmost sibling's center does not discard it before overlap comparison.
    h.ok(
        "eval",
        json!({ "expression": r#"document.body.insertAdjacentHTML('beforeend', '<div style="position:fixed;left:90px;top:90px;width:20px;height:20px;z-index:999;background:red">!</div>')"# }),
    )
    .await;
    let overlap_covered = h.ok("snapshot", json!({})).await;
    assert!(overlap_covered.contains(r#"dialog "Top""#), "{overlap_covered}");
    assert!(overlap_covered.contains(r#"button "TopBtn" [ref="#), "{overlap_covered}");
    assert!(!overlap_covered.contains("BottomBtn") && !overlap_covered.contains("New file"), "{overlap_covered}");

    // Many nested modals pick the innermost in linear time; many disjoint modals fall back cleanly without hanging.
    let many_url = h.server.page(
        "/shadow-many-modals",
        r#"<!doctype html>
<main><button>MainBtn</button></main>
<div id="box"></div>
<script>
  const box = document.getElementById("box");
  for (let i = 0; i < 200; i++) {
    const d = document.createElement("div");
    d.setAttribute("role", "dialog");
    d.setAttribute("aria-modal", "true");
    d.style.cssText = "width:10px;height:10px;display:inline-block";
    d.textContent = "m" + i;
    box.appendChild(d);
  }
</script>"#,
    );
    h.ok("navigate", json!({ "url": many_url })).await;
    let many = h.ok("snapshot", json!({ "maxItems": 20 })).await;
    assert!(many.contains("- dialog"), "{many}");
    h.ok(
        "eval",
        json!({ "expression": "(() => { const box = document.getElementById('box'); box.innerHTML = ''; let cur = box; for (let i = 0; i < 40; i++) { const d = document.createElement('div'); d.setAttribute('role', 'dialog'); d.setAttribute('aria-modal', 'true'); d.style.padding = '1px'; cur.appendChild(d); cur = d; } cur.innerHTML = '<h2>Deepest</h2><button>Leaf</button>'; })()" }),
    )
    .await;
    let deepest = h.ok("snapshot", json!({})).await;
    assert!(deepest.contains(r#"dialog "Deepest""#) && deepest.contains(r#"button "Leaf" [ref="#), "{deepest}");
    assert!(!deepest.contains("MainBtn"), "{deepest}");
}
