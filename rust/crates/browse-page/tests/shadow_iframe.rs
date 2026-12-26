//! An iframe in a shadow root that shares its src or title with one in the document, against a real headless Chromium
//! (skipped when none is installed; set BROWSE_TEST_CHROME): the snapshot reads each iframe's own content and a ref
//! under the shadow iframe clicks inside it (issue #785).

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

fn ref_after(snapshot: &str, frame: &str, needle: &str) -> String {
    let lines: Vec<&str> = snapshot.lines().collect();
    let start = lines.iter().position(|l| l.contains(frame)).unwrap_or_else(|| panic!("no {frame:?} in:\n{snapshot}"));
    let line = lines[start..].iter().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no {needle:?} after {frame:?} in:\n{snapshot}"));
    let at = line.find("ref=").expect("ref") + 4;
    line[at..].split([']', ' ']).next().unwrap().to_string()
}

fn content_after<'a>(snapshot: &'a str, frame: &str) -> &'a str {
    let lines: Vec<&str> = snapshot.lines().collect();
    let start = lines.iter().position(|l| l.contains(frame)).unwrap_or_else(|| panic!("no {frame:?} in:\n{snapshot}"));
    lines[start + 1..].iter().find(|l| l.contains(" frame\"")).unwrap_or_else(|| panic!("no frame text after {frame:?} in:\n{snapshot}"))
}

const PAY: &str = r#"<!doctype html><button onclick="document.title='paid'">Pay</button><p id="which"></p><script>which.textContent = window.name + " frame"</script>"#;

async fn check(h: &Harness, path: &str, shadow: &str, outside: &str) {
    let url = h.server.page(
        path,
        &format!(
            r#"<!doctype html><pay-box></pay-box><iframe id="outside" name="outside" {outside}></iframe><script>
customElements.define("pay-box", class extends HTMLElement {{
  connectedCallback() {{ this.attachShadow({{ mode: "open" }}).innerHTML = `<iframe name="inside" {shadow}></iframe>` }}
}})
</script>"#
        ),
    );
    h.ok("navigate", json!({ "url": url })).await;
    h.json("wait_for", json!({ "text": "outside frame", "timeout": 3000 })).await;
    h.ok("eval", json!({ "expression": "new Promise((done) => { const f = document.querySelector('pay-box').shadowRoot.querySelector('iframe'); const ready = () => f.contentDocument?.querySelector('#which')?.textContent ? done(1) : setTimeout(ready, 20); ready() })" })).await;
    let snapshot = h.ok("snapshot", json!({})).await;
    assert!(content_after(&snapshot, "iframe \"inside\"").contains("inside frame"), "{snapshot}");
    assert!(content_after(&snapshot, "iframe \"outside\"").contains("outside frame"), "{snapshot}");
    h.json("click", json!({ "ref": ref_after(&snapshot, "iframe \"inside\"", "button \"Pay\"") })).await;
    let titles = h
        .ok(
            "eval",
            json!({ "expression": "[document.querySelector('pay-box').shadowRoot.querySelector('iframe'), document.querySelector('#outside')].map((f) => f.contentDocument.title).join(',')" }),
        )
        .await;
    assert_eq!(titles, "\"paid,\"");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shadow_iframe_sharing_src_reads_and_clicks_its_own_content() {
    let h = harness!(false);
    h.server.page("/pay", PAY);
    check(&h, "/same-src", r#"src="/pay""#, r#"src="/pay""#).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shadow_iframe_sharing_title_reads_and_clicks_its_own_content() {
    let h = harness!(false);
    h.server.page("/pay", PAY);
    h.server.page("/pay2", PAY);
    // The snapshot names an iframe by its aria-label before its title, so the shared title stays out of the lines the
    // test looks for, while the shadow iframe's title still matches exactly one iframe in the document.
    check(&h, "/same-title", r#"aria-label="inside" title="Pay" src="/pay""#, r#"aria-label="outside" title="Pay" src="/pay2""#).await;
}
