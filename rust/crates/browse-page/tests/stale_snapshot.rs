//! Stale refs and the Labs feature "Fresh snapshot on stale refs" against a real headless Chromium (skipped when none is installed;
//! set BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const PAGE: &str = r#"<!doctype html><main>
<button onclick="this.remove(); document.querySelector('main').insertAdjacentHTML('beforeend', '<button>Continue</button>')">Start</button>
</main>"#;

fn ref_of(snapshot: &str, needle: &str) -> String {
    let line = snapshot.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in:\n{snapshot}"));
    let start = line.find("ref=").expect("ref") + 4;
    line[start..].split([']', ' ']).next().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unnamed_button_gaining_a_name_invalidates_its_ref() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/unnamed",
        r#"<!doctype html><button id="action" style="width:100px;height:40px" onclick="this.dataset.clicked='yes'"></button>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let action = ref_of(&snapshot, "- button [ref=");
    let clicked = json!({ "expression": "document.getElementById('action').hasAttribute('data-clicked')" });
    h.ok("click", json!({ "ref": action })).await;
    assert_eq!(h.ok("eval", clicked.clone()).await, "true");

    h.ok("eval", json!({ "expression": "(() => { const b = document.getElementById('action'); delete b.dataset.clicked; b.textContent = 'Delete' })()" })).await;
    let error = h.err("click", json!({ "ref": action })).await;
    assert!(error.contains("is stale") && error.contains("now reads \"Delete\""), "{error}");
    assert_eq!(h.ok("eval", clicked.clone()).await, "false");

    let fresh = ref_of(&h.ok("snapshot", json!({})).await, "button \"Delete\"");
    assert_ne!(fresh, action);
    h.ok("click", json!({ "ref": fresh })).await;
    assert_eq!(h.ok("eval", clicked).await, "true");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unnamed_shadow_file_input_resolves_until_labeled() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/shadow-file",
        r#"<!doctype html><div id="host"></div><script>
const root = document.getElementById("host").attachShadow({ mode: "open" });
root.innerHTML = '<input id="file" type="file">';
root.getElementById("file").onclick = (e) => { e.preventDefault(); e.currentTarget.dataset.clicked = "yes"; };
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let file = ref_of(&h.ok("snapshot", json!({})).await, "- button [ref=");
    let clicked = json!({ "expression": "document.getElementById('host').shadowRoot.getElementById('file').hasAttribute('data-clicked')" });
    h.ok("click", json!({ "ref": file })).await;
    assert_eq!(h.ok("eval", clicked.clone()).await, "true");

    h.ok(
        "eval",
        json!({ "expression": "(() => { const f = document.getElementById('host').shadowRoot.getElementById('file'); delete f.dataset.clicked; f.setAttribute('aria-label', 'Upload') })()" }),
    )
    .await;
    let error = h.err("click", json!({ "ref": file })).await;
    assert!(error.contains("is stale") && error.contains("now reads \"Upload\""), "{error}");
    assert_eq!(h.ok("eval", clicked.clone()).await, "false");

    let fresh = ref_of(&h.ok("snapshot", json!({})).await, "button \"Upload\"");
    assert_ne!(fresh, file);
    h.ok("click", json!({ "ref": fresh })).await;
    assert_eq!(h.ok("eval", clicked).await, "true");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_input_replaced_with_an_image_button_invalidates_its_ref() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let dot = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    let url = h.server.page(
        "/image-input",
        &format!(
            r#"<!doctype html><input id="x" style="width:80px;height:30px"><input id="img" type="image" alt="Go" src="{dot}" style="width:40px;height:40px" onclick="event.preventDefault(); this.dataset.clicked='yes'"><button id="ext" style="width:80px;height:30px"></button>"#
        ),
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let x = ref_of(&snapshot, "- textbox [ref=");
    let img = ref_of(&snapshot, "button \"Go\" [ref=");
    let ext = ref_of(&snapshot, "- button [ref=");

    let clicked = |id: &str| json!({ "expression": format!("document.getElementById('{id}').hasAttribute('data-clicked')") });
    h.ok("click", json!({ "ref": img })).await;
    assert_eq!(h.ok("eval", clicked("img")).await, "true");

    h.ok(
        "eval",
        json!({ "expression": format!(r#"(() => {{ document.getElementById('x').outerHTML = '<input id="x" type="image" alt="Delete" src="{dot}" style="width:40px;height:40px">'; document.getElementById('x').onclick = (e) => {{ e.preventDefault(); e.currentTarget.dataset.clicked = 'yes'; }}; const img = document.getElementById('img'); delete img.dataset.clicked; img.alt = 'Delete'; const label = document.createElement('label'); label.htmlFor = 'ext'; label.textContent = 'Remove'; document.body.append(label) }})()"#) }),
    )
    .await;
    let swapped = h.err("click", json!({ "ref": x })).await;
    assert!(swapped.contains("is stale") && swapped.contains("is now button \"Delete\""), "{swapped}");
    assert_eq!(h.ok("eval", clicked("x")).await, "false");

    let renamed = h.err("click", json!({ "ref": img })).await;
    assert!(renamed.contains("is stale") && renamed.contains("now reads \"Delete\""), "{renamed}");
    assert_eq!(h.ok("eval", clicked("img")).await, "false");

    let labeled = h.err("click", json!({ "ref": ext })).await;
    assert!(labeled.contains("is stale") && labeled.contains("now reads \"Remove\""), "{labeled}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_href_from_an_unnamed_link_invalidates_its_ref() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/unnamed-link",
        r#"<!doctype html><a id="x" href="/safe" style="display:inline-block;width:80px;height:30px"></a>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let link = ref_of(&h.ok("snapshot", json!({})).await, "- link [ref=");
    h.ok(
        "eval",
        json!({ "expression": "(() => { const a = document.getElementById('x'); a.removeAttribute('href'); a.onclick = (e) => { e.currentTarget.dataset.clicked = 'yes'; }; })()" }),
    )
    .await;
    let error = h.err("click", json!({ "ref": link })).await;
    assert!(error.contains("is stale") && error.contains("is now a \"\""), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('x').hasAttribute('data-clicked')" })).await, "false");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_case_aria_hidden_hides_a_ref() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/aria-hidden-case",
        r#"<!doctype html><button id="action" style="width:80px;height:30px" onclick="this.dataset.clicked='yes'"></button><div id="host"></div><script>
const root = document.getElementById("host").attachShadow({ mode: "open" });
root.innerHTML = '<button id="secret" style="width:80px;height:30px">Secret</button>';
root.getElementById("secret").onclick = (e) => { e.currentTarget.dataset.clicked = "yes"; };
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    let action = ref_of(&snapshot, "- button [ref=");
    let secret = ref_of(&snapshot, "button \"Secret\"");
    h.ok("eval", json!({ "expression": "document.getElementById('action').setAttribute('aria-hidden', 'TRUE')" })).await;
    let error = h.err("click", json!({ "ref": action, "timeout": 300 })).await;
    assert!(error.contains("is hidden"), "{error}");
    assert_eq!(h.ok("eval", json!({ "expression": "document.getElementById('action').hasAttribute('data-clicked')" })).await, "false");

    h.ok("eval", json!({ "expression": "document.getElementById('host').setAttribute('aria-hidden', 'TRUE')" })).await;
    let shadow_error = h.err("click", json!({ "ref": secret, "timeout": 300 })).await;
    assert!(shadow_error.contains("is hidden"), "{shadow_error}");
    assert_eq!(
        h.ok("eval", json!({ "expression": "document.getElementById('host').shadowRoot.getElementById('secret').hasAttribute('data-clicked')" })).await,
        "false"
    );
}

/// Snapshots the page, clicks Start (which replaces itself with Continue), then clicks Start's ref again.
async fn stale_click(h: &Harness) -> String {
    let url = h.server.page("/stale-snapshot", PAGE);
    h.ok("navigate", json!({ "url": url })).await;
    let start = ref_of(&h.ok("snapshot", json!({})).await, "button \"Start\"");
    h.ok("click", json!({ "ref": start })).await;
    h.err("click", json!({ "ref": start })).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_ref_fails_alone_with_the_lab_off() {
    let Some(h) = Harness::start(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let error = stale_click(&h).await;
    assert!(error.contains("stale"), "{error}");
    assert!(!error.contains("Fresh snapshot"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_ref_comes_back_with_a_fresh_snapshot_with_the_lab_on() {
    let Some(h) = Harness::start_labs(false).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    // Still a failure, and nothing was clicked, but the new button's ref works straight away.
    let error = stale_click(&h).await;
    assert!(error.contains("stale") && error.contains("Fresh snapshot"), "{error}");
    let next = ref_of(&error, "button \"Continue\"");
    let clicked = h.json("click", json!({ "ref": next })).await;
    assert!(clicked["clicked"].as_str().unwrap().contains("Continue"), "{clicked}");
}
