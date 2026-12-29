//! Human-input `upload` stages local inline bytes and shared-directory files into a private temporary directory so
//! Chromium loads them through native `DOM.setFileInputFiles` and emits trusted `input`/`change` events, while falling
//! back to `copy` for remote browsers or custom MIME types (skipped when no Chromium is installed).

mod support;

use serde_json::{Value, json};
use support::Harness;

fn staged_dirs() -> Vec<String> {
    let prefix = format!("browse-upload-stage-{}-", std::process::id());
    std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(&prefix))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_inline_upload_stages_locally_for_trusted_events() {
    let _upload = support::UPLOAD_LOCK.lock().await;
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/upload-human",
        r#"<!doctype html>
<input id="file" type="file" multiple>
<input id="other" type="file">
<script>
  window.events = { input: [], change: [] };
  for (const el of document.querySelectorAll('input[type=file]')) {
    el.addEventListener('input', (e) => window.events.input.push({ id: el.id, trusted: e.isTrusted }));
    el.addEventListener('change', (e) => window.events.change.push({ id: el.id, trusted: e.isTrusted }));
  }
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    let uploaded = h
        .json(
            "upload",
            json!({
                "selector": "#file",
                "files": [
                    { "name": "dup.txt", "data": "Zmlyc3Q=", "mimeType": "text/plain", "lastModified": 1_700_000_000_000u64 },
                    { "name": "dup.txt", "data": "c2Vjb25k", "lastModified": 1_700_000_001_000u64 },
                    { "name": "meta.json", "data": "e30=" },
                ],
            }),
        )
        .await;
    assert_eq!(uploaded["via"], "paths", "{uploaded}");
    assert_eq!(uploaded["files"], json!(["dup.txt", "dup.txt", "meta.json"]));

    // A second upload on the same tab must keep the first upload's staged files readable for lazy reads.
    let second = h
        .json(
            "upload",
            json!({
                "selector": "#other",
                "files": { "name": "later.txt", "data": "bGF0ZXI=" },
            }),
        )
        .await;
    assert_eq!(second["via"], "paths", "{second}");

    let report: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": r#"(async () => {
                    const read = (id) => Promise.all(Array.from(document.getElementById(id).files).map(async (f) => ({
                        name: f.name,
                        size: f.size,
                        type: f.type,
                        lastModified: f.lastModified,
                        content: await f.text(),
                    })));
                    return { events: window.events, file: await read('file'), other: await read('other') };
                })()"#,
                "world": "main",
            }),
        )
        .await,
    )
    .unwrap();

    assert_eq!(
        report["events"]["input"],
        json!([{ "id": "file", "trusted": true }, { "id": "other", "trusted": true }]),
        "{report}"
    );
    assert_eq!(
        report["events"]["change"],
        json!([{ "id": "file", "trusted": true }, { "id": "other", "trusted": true }]),
        "{report}"
    );
    assert_eq!(report["file"][0]["name"], "dup.txt");
    assert_eq!(report["file"][0]["content"], "first");
    assert_eq!(report["file"][0]["type"], "text/plain");
    assert_eq!(report["file"][0]["lastModified"], 1_700_000_000_000u64);
    assert_eq!(report["file"][1]["name"], "dup.txt");
    assert_eq!(report["file"][1]["content"], "second");
    assert_eq!(report["file"][1]["lastModified"], 1_700_000_001_000u64);
    assert_eq!(report["file"][2]["name"], "meta.json");
    assert_eq!(report["file"][2]["type"], "application/json");
    assert_eq!(report["file"][2]["content"], "{}");
    assert_eq!(report["other"][0]["name"], "later.txt");
    assert_eq!(report["other"][0]["content"], "later");

    assert_eq!(staged_dirs().len(), 2, "expected both staged dirs while tab lives: {:?}", staged_dirs());
    drop(h);
    assert!(staged_dirs().is_empty(), "staged dirs should be removed when tab state drops: {:?}", staged_dirs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_inline_upload_with_custom_mime_falls_back_to_copy() {
    let _upload = support::UPLOAD_LOCK.lock().await;
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/upload-human-mime", r#"<!doctype html><input id="file" type="file">"#);
    h.ok("navigate", json!({ "url": url })).await;

    let uploaded = h
        .json(
            "upload",
            json!({
                "selector": "#file",
                "files": { "name": "payload.bin", "data": "aGVsbG8=", "mimeType": "text/csv" },
            }),
        )
        .await;
    assert_eq!(uploaded["via"], "copy", "{uploaded}");
    let info: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "(async () => { const f = document.getElementById('file').files[0]; return { name: f.name, type: f.type, content: await f.text() }; })()",
                "world": "main",
            }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(info, json!({ "name": "payload.bin", "type": "text/csv", "content": "hello" }));
    assert!(staged_dirs().is_empty(), "no staged dir should remain: {:?}", staged_dirs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_inline_upload_copies_when_browser_is_elsewhere() {
    let _upload = support::UPLOAD_LOCK.lock().await;
    let Some(h) = Harness::start_elsewhere(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page("/upload-human-remote", r#"<!doctype html><input id="file" type="file">"#);
    h.ok("navigate", json!({ "url": url })).await;

    let uploaded = h
        .json(
            "upload",
            json!({
                "selector": "#file",
                "files": { "name": "remote.txt", "data": "aGVsbG8=", "mimeType": "text/plain" },
            }),
        )
        .await;
    assert_eq!(uploaded["via"], "copy", "{uploaded}");
    assert!(!h.tab.methods().iter().any(|m| m == "DOM.setFileInputFiles"), "{:?}", h.tab.methods());
    let content = h
        .ok("eval", json!({ "expression": "document.getElementById('file').files[0].text()", "world": "main" }))
        .await;
    assert_eq!(content, "\"hello\"");
    assert!(staged_dirs().is_empty(), "no staged dir should be created for remote browser: {:?}", staged_dirs());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_upload_stages_file_from_group_writable_folder() {
    use std::os::unix::fs::PermissionsExt;
    let _upload = support::UPLOAD_LOCK.lock().await;
    let Some(h) = Harness::start(true).await else {
        eprintln!("no Chromium found; skipping");
        return;
    };
    let url = h.server.page(
        "/upload-human-shared",
        r#"<!doctype html>
<input id="file" type="file">
<script>
  window.events = [];
  const el = document.getElementById('file');
  el.addEventListener('input', (e) => window.events.push(['input', e.isTrusted]));
  el.addEventListener('change', (e) => window.events.push(['change', e.isTrusted]));
</script>"#,
    );
    h.ok("navigate", json!({ "url": url })).await;

    std::fs::set_permissions(&h.files.0, std::fs::Permissions::from_mode(0o775)).unwrap();
    let file = h.files.0.join("group.txt");
    std::fs::write(&file, "group bytes").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let uploaded = h.json("upload", json!({ "selector": "#file", "files": [file.display().to_string()] })).await;
    assert_eq!(uploaded["via"], "paths", "{uploaded}");
    let report: Value = serde_json::from_str(
        &h.ok(
            "eval",
            json!({
                "expression": "(async () => ({ events: window.events, content: await document.getElementById('file').files[0].text() }))()",
                "world": "main",
            }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(report["events"], json!([["input", true], ["change", true]]), "{report}");
    assert_eq!(report["content"], "group bytes");
    drop(h);
    assert!(staged_dirs().is_empty(), "staged dirs should be removed when tab state drops: {:?}", staged_dirs());
}
