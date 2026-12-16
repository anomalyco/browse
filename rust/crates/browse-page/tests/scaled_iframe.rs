//! Clicks inside a cross-origin iframe drawn with a CSS transform (a checkout overlay that scales in) land on the
//! element, not where it would be unscaled. Against a real headless Chromium (skipped when none is installed; set
//! BROWSE_TEST_CHROME).

mod support;

use serde_json::json;
use support::Harness;

const INNER: &str = r#"<!doctype html><body style="margin:0">
<div style="height:300px"></div>
<button style="margin-left:200px" onclick="document.body.dataset.step = '2'">Continuar con tu pago</button>
<label style="position:relative;display:inline-block;width:20px;height:20px;margin-left:200px">
<input type="checkbox" id="acceptance" style="position:absolute;opacity:0;width:1px;height:1px;margin:0"><span style="position:absolute;inset:0;border:1px solid"></span></label>
</body>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clicks_land_inside_a_scaled_cross_origin_iframe() {
    for human in [false, true] {
        let Some(h) = Harness::start(human).await else {
            eprintln!("no Chromium found; skipping");
            return;
        };
        h.server.page("/inner", INNER);
        let cross = h.server.other_origin("/inner");
        let url = h.server.page(
            "/outer",
            &format!(
                r#"<!doctype html><body style="margin:0"><h1>Shop</h1>
<iframe class="waybox-iframe" src="{cross}" style="position:fixed;inset:0;width:100%;height:100%;border:4px solid;padding:6px;box-sizing:border-box;transform:scale(0.8)"></iframe></body>"#
            ),
        );
        h.json("navigate", json!({ "url": url, "waitUntil": "settle" })).await;
        let snapshot = h.ok("snapshot", json!({})).await;
        let line = snapshot.lines().find(|l| l.contains("Continuar con tu pago")).unwrap_or_else(|| panic!("{snapshot}"));
        let id = line[line.find("ref=").unwrap() + 4..].split([']', ' ']).next().unwrap().to_string();

        h.ok("click", json!({ "ref": id })).await;
        let step = h.ok("eval", json!({ "expression": "document.body.dataset.step || 'none'", "frame": "iframe.waybox-iframe" })).await;
        assert_eq!(step, "\"2\"", "human {human}");

        h.ok("click", json!({ "selector": "iframe.waybox-iframe >> frame >> role=checkbox" })).await;
        let checked = h.ok("eval", json!({ "expression": "document.getElementById('acceptance').checked", "frame": "iframe.waybox-iframe" })).await;
        assert_eq!(checked, "true", "human {human}");
    }
}
