//! Snapshot capture states, slotted accessible names, and `<main>` scope counting against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

fn ref_and_details<'a>(snapshot: &'a str, label: &str) -> (&'a str, &'a str) {
    let needle = format!("{label} [ref=");
    let line = snapshot.lines().find(|l| l.contains(&needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let rest = &line[line.find(&needle).unwrap() + needle.len()..];
    let bracket = rest.split_once(']').unwrap_or_else(|| panic!("unclosed [ref=...] in {line:?}")).0;
    let (id, details) = bracket.split_once(' ').unwrap_or((bracket, ""));
    assert!(
        id.strip_prefix('e').is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())),
        "expected e<digits> ref for {label:?}, got {id:?} in:\n{snapshot}"
    );
    (id, details)
}

fn assert_ref(snapshot: &str, label: &str, expected_details: &str) -> String {
    let (id, details) = ref_and_details(snapshot, label);
    assert_eq!(details, expected_details, "unexpected details for {label:?} in:\n{snapshot}");
    id.to_string()
}

fn outside_controls_html(count: usize) -> String {
    let buttons: String = (0..count).map(|i| format!(r#"<div role="button" tabindex="0">Action {i}</div>"#)).collect();
    format!("<!doctype html><main><p>x</p><button>Send message</button></main><div>{buttons}</div>")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_states_and_hidden_content() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };

    // Indeterminate native checkboxes read as checked=mixed, like aria-checked="mixed" (#914).
    let indeterminate = h.server.page(
        "/indeterminate",
        r#"<!doctype html><main>
  <label><input type="checkbox" id="all">Select all</label>
  <label><input type="checkbox" id="some" checked>Select some</label>
  <div role="checkbox" aria-checked="mixed" aria-label="Select page" tabindex="0">-</div>
</main>"#,
    );
    h.ok("navigate", json!({ "url": indeterminate })).await;
    h.ok(
        "eval",
        json!({ "expression": "(() => { for (const id of ['all', 'some']) document.getElementById(id).indeterminate = true; return true; })()" }),
    )
    .await;
    let mixed = h.ok("snapshot", json!({})).await;
    assert_ref(&mixed, r#"checkbox "Select all""#, "checked=mixed");
    assert_ref(&mixed, r#"checkbox "Select some""#, "checked=mixed");
    assert_ref(&mixed, r#"checkbox "Select page""#, "checked=mixed");
    h.ok("eval", json!({ "expression": "document.getElementById('all').indeterminate = false" })).await;
    let cleared = h.ok("snapshot", json!({})).await;
    assert_ref(&cleared, r#"checkbox "Select all""#, "unchecked");

    // Content skipped by a closed <details>, hidden="until-found", or content-visibility:hidden gets no ref or text;
    // opening <details> brings its content and clickable ref back (#930).
    let hidden = h.server.page(
        "/content-visibility",
        r#"<!doctype html>
<details><summary>Cancel order</summary><p>This cannot be undone.</p><button onclick="document.title = 'cancelled'">Cancel now</button></details>
<div hidden="until-found"><button>Found</button></div>
<div style="content-visibility:hidden"><button>Skipped</button></div>"#,
    );
    h.ok("navigate", json!({ "url": hidden })).await;
    let closed = h.ok("snapshot", json!({})).await;
    ref_and_details(&closed, r#"summary "Cancel order""#);
    for absent in ["Cancel now", "cannot be undone", "Found", "Skipped"] {
        assert!(!closed.contains(absent), "unexpected {absent:?} in:\n{closed}");
    }
    h.ok("eval", json!({ "expression": "document.querySelector('details').open = true" })).await;
    let opened = h.ok("snapshot", json!({})).await;
    assert!(opened.contains("This cannot be undone."), "{opened}");
    assert!(!opened.contains("Found") && !opened.contains("Skipped"), "{opened}");
    let cancel = assert_ref(&opened, r#"button "Cancel now""#, "");
    h.ok("click", json!({ "ref": cancel })).await;
    assert_eq!(h.ok("eval", json!({ "expression": "document.title" })).await, "\"cancelled\"");

    // Controls disabled by an ancestor <fieldset disabled> are marked disabled; controls inside its first <legend>
    // stay enabled, and re-enabling the fieldset clears disabled (#660).
    let fieldset = h.server.page(
        "/fieldset-disabled",
        r#"<!doctype html><main>
  <fieldset id="form" disabled>
    <legend>Example <button>Help</button></legend>
    <button>Save</button>
    <input aria-label="Name">
  </fieldset>
  <button disabled>Cancel</button>
</main>"#,
    );
    h.ok("navigate", json!({ "url": fieldset })).await;
    let disabled = h.ok("snapshot", json!({})).await;
    assert_ref(&disabled, r#"button "Save""#, "disabled");
    assert_ref(&disabled, r#"textbox "Name""#, "disabled");
    assert_ref(&disabled, r#"button "Cancel""#, "disabled");
    assert_ref(&disabled, r#"button "Help""#, "");
    h.ok("eval", json!({ "expression": "(() => { document.querySelector('#form').removeAttribute('disabled'); return true; })()" })).await;
    let enabled = h.ok("snapshot", json!({})).await;
    assert_ref(&enabled, r#"button "Save""#, "");
    assert_ref(&enabled, r#"textbox "Name""#, "");
    assert_ref(&enabled, r#"button "Cancel""#, "disabled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slotted_names_and_main_scope_counts() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };

    // Slot fallback is read once: replaced when filled, used when empty, and text after the slot is kept (#663).
    let fallback = h.server.page(
        "/slot-fallback",
        r#"<!doctype html>
<x-action id="save">Save</x-action><x-action id="empty"></x-action>
<x-suffix id="suffix">Open</x-suffix>
<script>
  window.clicked = [];
  for (const el of document.querySelectorAll("x-action")) {
    el.attachShadow({ mode: "open" }).innerHTML = "<button><slot>Default</slot></button>";
    el.shadowRoot.querySelector("button").onclick = () => window.clicked.push(el.id);
  }
  const suffix = document.querySelector("x-suffix");
  suffix.attachShadow({ mode: "open" }).innerHTML = "<button><slot>Fallback</slot> now</button>";
  suffix.shadowRoot.querySelector("button").onclick = () => window.clicked.push(suffix.id);
</script>"#,
    );
    h.ok("navigate", json!({ "url": fallback })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(!snapshot.contains("Fallback"), "{snapshot}");
    let save = assert_ref(&snapshot, r#"button "Save""#, "");
    let default_btn = assert_ref(&snapshot, r#"button "Default""#, "");
    let open_now = assert_ref(&snapshot, r#"button "Open now""#, "");
    for id in [save, default_btn, open_now] {
        h.ok("click", json!({ "ref": id })).await;
    }
    assert_eq!(h.json("eval", json!({ "expression": "window.clicked", "world": "main" })).await, json!(["save", "empty", "suffix"]));

    // Slotted block children keep a word boundary and inline ones stay joined, even around hidden siblings (#645).
    let blocks = h.server.page(
        "/slotted-blocks",
        r#"<!doctype html>
<x-action id="reports"><span style="display:block">Open</span><span style="display:block">Reports</span></x-action>
<x-action id="rainbow"><span>Rain</span><span>bow</span></x-action>
<x-action id="sunset"><span>Sun</span><span hidden>x</span><span style="display:none">y</span><span>set</span></x-action>
<script>
  window.clicked = [];
  for (const el of document.querySelectorAll("x-action")) {
    el.attachShadow({ mode: "open" }).innerHTML = "<button><slot></slot></button>";
    el.shadowRoot.querySelector("button").onclick = () => window.clicked.push(el.id);
  }
</script>"#,
    );
    h.ok("navigate", json!({ "url": blocks })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let reports = assert_ref(&snapshot, r#"button "Open Reports""#, "");
    let rainbow = assert_ref(&snapshot, r#"button "Rainbow""#, "");
    // Shadow refs are checked by Playwright's getByRole, which reads hidden siblings as a break, so check only the name.
    assert_ref(&snapshot, r#"button "Sunset""#, "");
    for id in [reports, rainbow] {
        h.ok("click", json!({ "ref": id })).await;
    }
    assert_eq!(h.json("eval", json!({ "expression": "window.clicked", "world": "main" })).await, json!(["reports", "rainbow"]));

    // A skip link to a wrapper containing <main> still jumps back into the scope, so it is not counted outside.
    let skip_wrapper = h.server.page(
        "/main-skip-wrapper",
        r##"<!doctype html><div id="content"><a href="#content">Skip to content</a><main><p>x</p><button>Send message</button></main></div>"##,
    );
    h.ok("navigate", json!({ "url": skip_wrapper })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(!snapshot.contains("scoped to <main>"), "{snapshot}");

    // 200 outside controls is the complete count; only a 201st countable control makes it "200+".
    let page_200 = h.server.page("/main-outside-200", &outside_controls_html(200));
    h.ok("navigate", json!({ "url": page_200 })).await;
    let exactly_200 = h.ok("snapshot", json!({})).await;
    assert_eq!(
        exactly_200.lines().next(),
        Some(r#"scoped to <main>; 200 controls outside it are not shown (within: "body" to include them)"#),
        "{exactly_200}"
    );

    let page_201 = h.server.page("/main-outside-201", &outside_controls_html(201));
    h.ok("navigate", json!({ "url": page_201 })).await;
    let over_200 = h.ok("snapshot", json!({})).await;
    assert_eq!(
        over_200.lines().next(),
        Some(r#"scoped to <main>; 200+ controls outside it are not shown (within: "body" to include them)"#),
        "{over_200}"
    );

    // A header with a re-admitted button is already partly shown, so it is not counted as a landmark.
    let partial_header = h.server.page(
        "/main-partial-header",
        r#"<!doctype html><header><button>Open menu</button><a href="/help">Help</a></header><main><p>x</p><button>Send message</button></main>"#,
    );
    h.ok("navigate", json!({ "url": partial_header })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert_eq!(
        snapshot.lines().next(),
        Some(r#"scoped to <main>; 1 control outside it is not shown (within: "body" to include them)"#),
        "{snapshot}"
    );
    assert!(!snapshot.contains("landmark"), "{snapshot}");
}
