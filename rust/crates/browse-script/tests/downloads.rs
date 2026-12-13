//! Deterministic tests for `page.waitForEvent("download")` and the `Download` handle in `browse-script`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
use browse_core::testing::{SingleTabBrowser, TestDownloads};
use browse_core::{Content, DownloadResult, DownloadStatus, InFlightDownload, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use tokio::sync::broadcast;

struct NoopCdp(broadcast::Sender<CdpEvent>);

impl NoopCdp {
    fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(16);
        Arc::new(Self(tx))
    }
}

#[async_trait]
impl Cdp for NoopCdp {
    async fn send(&self, _method: &str, _params: Value, _session: Option<&str>) -> Result<Value, CdpError> {
        Ok(json!({}))
    }
    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.0.subscribe()
    }
}

/// A synthetic trigger tool so `execute` scripts can trigger downloads concurrently with `page.waitForEvent("download")`.
struct TriggerTool {
    downloads: Arc<TestDownloads>,
    root: PathBuf,
}

#[async_trait]
impl Tool for TriggerTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger".into(),
            description: "triggers a simulated download".into(),
            input_schema: json!({ "type": "object" }),
            output_schema: None,
        }
    }

    async fn call(&self, _ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        let id = args["id"].as_str().unwrap_or("dl-1").to_string();
        let filename = args["filename"].as_str().unwrap_or("report.csv").to_string();
        let status = match args["status"].as_str().unwrap_or("completed") {
            "cancelled" => DownloadStatus::Cancelled,
            "failed" => DownloadStatus::Failed,
            _ => DownloadStatus::Completed,
        };
        let body = args["body"].as_str().unwrap_or("a,b\n1,2\n").as_bytes().to_vec();
        let delay_ms = args["delayMs"].as_u64().unwrap_or(20);
        let error = args["error"].as_str().map(str::to_string);
        let tab = args["tab"].as_i64().unwrap_or(1);

        self.downloads.start(InFlightDownload {
            id: id.clone(),
            suggested_filename: filename.clone(),
            url: Some(format!("https://example.com/{filename}")),
        });

        let queue = self.downloads.clone();
        let root = self.root.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let (path, bytes) = if status == DownloadStatus::Completed {
                let rel = format!("downloads/{}-{filename}", browse_core::rand::random_hex(6));
                let dest = browse_core::files::output_path(std::slice::from_ref(&root), &rel, "download").unwrap();
                browse_core::files::write(std::slice::from_ref(&root), &dest, &body, "download").unwrap();
                (Some(dest.display().to_string()), body.len() as u64)
            } else {
                (None, args["bytes"].as_u64().unwrap_or(0))
            };
            queue.finish(DownloadResult {
                id,
                seq: 0,
                tab,
                status,
                suggested_filename: filename.clone(),
                bytes,
                path,
                mime: Some("text/csv".into()),
                url: Some(format!("https://example.com/{filename}")),
                error,
            });
        });

        Ok(ToolOutput::text(r#"{"ok":true}"#))
    }
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("browse-script-dl-{}-{name}", browse_core::rand::random_hex(5)));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::canonicalize(root).unwrap()
}

fn build_execute(labs: bool, root: PathBuf) -> (Arc<dyn Tool>, ToolContext) {
    let downloads = Arc::new(TestDownloads::default());
    let driver = CdpTabDriver::new(NoopCdp::new());
    let browser = Arc::new(SingleTabBrowser::new(driver).with_labs(labs).with_downloads(downloads.clone()));
    let ctx = ToolContext { browser, file_roots: vec![root.clone()] };
    let mut others = browse_capture::tools();
    others.push(Arc::new(TriggerTool { downloads, root }));
    let execute = browse_script::tools(&others).into_iter().next().unwrap();
    (execute, ctx)
}

fn output_json(out: &ToolOutput) -> Value {
    let text: String = out
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let body = text.split_once("

").map(|(_, rest)| rest).unwrap_or(&text);
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not json ({e}): {text}"))
}

#[tokio::test]
async fn wait_for_event_download_supports_promise_all_sequential_predicate_and_save_as() {
    let root = temp_root("happy");
    let (execute, ctx) = build_execute(true, root.clone());

    // 1. Playwright Promise.all idiom + Download handle methods + saveAs.
    let code = r#"
        const [dl] = await Promise.all([
            page.waitForEvent("download"),
            browse.trigger({ id: "d1", filename: "report.csv", body: "col1,col2\n10,20\n" }),
        ]);
        const copied = await dl.saveAs("saved/final-report.csv");
        return {
            url: dl.url(),
            suggestedFilename: dl.suggestedFilename(),
            status: dl.status(),
            bytes: dl.bytes(),
            mime: dl.mime(),
            error: dl.error(),
            path: await dl.path(),
            failure: await dl.failure(),
            copied,
            json: dl.toJSON(),
        };
    "#;
    let out = execute.call(ctx.clone(), json!({ "tab": 1, "code": code })).await.unwrap();
    assert!(!out.is_error, "execute failed: {:?}", out.content);
    let res = output_json(&out);
    assert_eq!(res["status"], "completed");
    assert_eq!(res["suggestedFilename"], "report.csv");
    assert_eq!(res["bytes"], 16);
    assert_eq!(res["mime"], "text/csv");
    assert!(res["error"].is_null());
    assert!(res["failure"].is_null());
    let path = PathBuf::from(res["path"].as_str().unwrap());
    let copied = PathBuf::from(res["copied"].as_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"col1,col2\n10,20\n");
    assert_eq!(std::fs::read(&copied).unwrap(), b"col1,col2\n10,20\n");
    assert_eq!(res["json"]["suggestedFilename"], "report.csv");

    // 2. Sequential idiom (`const p = page.waitForEvent("download"); await action(); const dl = await p`)
    // AND predicate filtering to pick the second download by filename.
    let code2 = r#"
        const p = page.waitForEvent("download", (d) => d.suggestedFilename() === "wanted.csv");
        await browse.trigger({ id: "skip", filename: "other.csv", body: "skip", delayMs: 10 });
        await browse.trigger({ id: "keep", filename: "wanted.csv", body: "found-me!", delayMs: 30 });
        const dl = await p;
        return { name: dl.suggestedFilename(), bytes: dl.bytes(), path: await dl.path() };
    "#;
    let out2 = execute.call(ctx, json!({ "tab": 1, "code": code2 })).await.unwrap();
    assert!(!out2.is_error, "execute failed: {:?}", out2.content);
    let res2 = output_json(&out2);
    assert_eq!(res2["name"], "wanted.csv");
    assert_eq!(res2["bytes"], 9);
    assert_eq!(std::fs::read(res2["path"].as_str().unwrap()).unwrap(), b"found-me!");

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn wait_for_event_download_handles_cancelled_failed_and_lab_off() {
    let root = temp_root("errors");

    // 1. Lab OFF rejects immediately with helpful Labs message.
    let (exec_off, ctx_off) = build_execute(false, root.clone());
    let out_off = exec_off
        .call(ctx_off, json!({ "tab": 1, "code": "return await page.waitForEvent('download')" }))
        .await
        .unwrap();
    assert!(out_off.is_error);
    let err_off = format!("{:?}", out_off.content);
    assert!(err_off.contains("Capture downloads"), "{err_off}");

    // 2. Cancelled and failed downloads resolve with null path, non-null failure(), and saveAs() rejects.
    let (exec_on, ctx_on) = build_execute(true, root.clone());
    let code = r#"
        const [cancelled] = await Promise.all([
            page.waitForEvent("download"),
            browse.trigger({ id: "c1", filename: "big.iso", status: "cancelled", error: "USER_CANCELED", bytes: 512 }),
        ]);
        let saveErr = null;
        try { await cancelled.saveAs("out.iso") } catch (e) { saveErr = e.message }
        const [failed] = await Promise.all([
            page.waitForEvent("download"),
            browse.trigger({ id: "f1", filename: "bad.bin", status: "failed", error: "NETWORK_FAILED", bytes: 128 }),
        ]);
        return {
            cancelled: { status: cancelled.status(), path: await cancelled.path(), failure: await cancelled.failure(), bytes: cancelled.bytes(), saveErr },
            failed: { status: failed.status(), path: await failed.path(), failure: await failed.failure(), bytes: failed.bytes() },
        };
    "#;
    let out = exec_on.call(ctx_on, json!({ "tab": 1, "code": code })).await.unwrap();
    assert!(!out.is_error, "execute failed: {:?}", out.content);
    let res = output_json(&out);
    assert_eq!(res["cancelled"]["status"], "cancelled");
    assert!(res["cancelled"]["path"].is_null());
    assert_eq!(res["cancelled"]["failure"], "USER_CANCELED");
    assert_eq!(res["cancelled"]["bytes"], 512);
    assert!(res["cancelled"]["saveErr"].as_str().unwrap().contains("USER_CANCELED"));
    assert_eq!(res["failed"]["status"], "failed");
    assert!(res["failed"]["path"].is_null());
    assert_eq!(res["failed"]["failure"], "NETWORK_FAILED");
    assert_eq!(res["failed"]["bytes"], 128);

    std::fs::remove_dir_all(root).unwrap();
}