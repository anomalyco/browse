//! Deterministic tests for download recovery on `navigate` (`ERR_ABORTED`) and download reporting in `aftermath`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
use browse_core::testing::{SingleTabBrowser, TestDownloads};
use browse_core::{Content, DownloadResult, DownloadStatus, InFlightDownload, ToolContext, ToolOutput};
use serde_json::{Value, json};
use tokio::sync::broadcast;

struct FakeCdp {
    events: broadcast::Sender<CdpEvent>,
    navigate_error: Mutex<Option<String>>,
}

impl FakeCdp {
    fn new(navigate_error: Option<&str>) -> Arc<Self> {
        let (events, _) = broadcast::channel(64);
        Arc::new(Self {
            events,
            navigate_error: Mutex::new(navigate_error.map(str::to_string)),
        })
    }
}

#[async_trait]
impl Cdp for FakeCdp {
    async fn send(&self, method: &str, _params: Value, _session: Option<&str>) -> Result<Value, CdpError> {
        match method {
            "Page.getFrameTree" => Ok(json!({
                "frameTree": {
                    "frame": { "id": "main", "url": "https://app.example/start" }
                }
            })),
            "Page.navigate" => {
                if let Some(err) = self.navigate_error.lock().unwrap().clone() {
                    Ok(json!({ "frameId": "main", "errorText": err }))
                } else {
                    Ok(json!({ "frameId": "main", "loaderId": "L1" }))
                }
            }
            "Page.enable" | "Page.setLifecycleEventsEnabled" | "Runtime.enable" => Ok(json!({})),
            _ => Ok(json!({})),
        }
    }

    fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }
}

fn text(out: &ToolOutput) -> String {
    out.content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn navigate_tool() -> Arc<dyn browse_core::Tool> {
    browse_page::tools().into_iter().find(|t| t.spec().name == "navigate").unwrap()
}

#[tokio::test]
async fn navigate_recovers_from_err_aborted_when_labs_downloads_is_on() {
    let cdp = FakeCdp::new(Some("net::ERR_ABORTED"));
    let driver = CdpTabDriver::new(cdp);
    let downloads = Arc::new(TestDownloads::default());
    let browser = Arc::new(SingleTabBrowser::new(driver).with_labs(true).with_downloads(downloads.clone()));
    let ctx = ToolContext { browser, file_roots: vec![] };

    // Simulate Chrome firing downloads.started + downloads.completed right after ERR_ABORTED.
    let q = downloads.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        q.start(InFlightDownload {
            id: "dl-nav-1".into(),
            suggested_filename: "export.csv".into(),
            url: Some("https://app.example/export.csv".into()),
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        q.finish(DownloadResult {
            id: "dl-nav-1".into(),
            seq: 0,
            tab: 1,
            status: DownloadStatus::Completed,
            suggested_filename: "export.csv".into(),
            bytes: 128,
            path: Some("/tmp/agent/downloads/abc-export.csv".into()),
            mime: Some("text/csv".into()),
            url: Some("https://app.example/export.csv".into()),
            error: None,
        });
    });

    let nav = navigate_tool();
    let out = nav
        .call(ctx, json!({ "tab": 1, "url": "https://app.example/export.csv", "timeout": 3000 }))
        .await
        .unwrap();
    assert!(!out.is_error, "expected download recovery, got error: {}", text(&out));
    let parsed: Value = serde_json::from_str(&text(&out)).unwrap();
    assert_eq!(parsed["tab"], 1);
    assert_eq!(parsed["downloads"][0]["status"], "completed");
    assert_eq!(parsed["downloads"][0]["suggestedFilename"], "export.csv");
    assert_eq!(parsed["downloads"][0]["bytes"], 128);
    assert_eq!(parsed["downloads"][0]["path"], "/tmp/agent/downloads/abc-export.csv");
}

#[tokio::test]
async fn navigate_propagates_err_aborted_when_lab_is_off_or_no_download_starts() {
    // 1. Lab OFF: propagates ERR_ABORTED immediately even if a download were somehow queued.
    let cdp = FakeCdp::new(Some("net::ERR_ABORTED"));
    let driver = CdpTabDriver::new(cdp);
    let downloads = Arc::new(TestDownloads::default());
    let browser = Arc::new(SingleTabBrowser::new(driver).with_labs(false).with_downloads(downloads));
    let ctx = ToolContext { browser, file_roots: vec![] };

    let nav = navigate_tool();
    let out = nav
        .call(ctx, json!({ "tab": 1, "url": "https://app.example/cancel", "timeout": 1000 }))
        .await
        .unwrap();
    assert!(out.is_error);
    assert!(text(&out).contains("was aborted"), "{}", text(&out));

    // 2. Lab ON, no download starts: still propagates ERR_ABORTED cleanly.
    let cdp2 = FakeCdp::new(Some("net::ERR_ABORTED"));
    let driver2 = CdpTabDriver::new(cdp2);
    let browser2 = Arc::new(SingleTabBrowser::new(driver2).with_labs(true));
    let ctx2 = ToolContext { browser: browser2, file_roots: vec![] };
    let out2 = nav
        .call(ctx2, json!({ "tab": 1, "url": "https://app.example/cancel", "timeout": 200 }))
        .await
        .unwrap();
    assert!(out2.is_error);
    assert!(text(&out2).contains("was aborted"), "{}", text(&out2));
}

#[tokio::test]
async fn navigate_rejects_unrelated_existing_download_and_enforces_single_deadline() {
    // 1. An unrelated pre-existing in-flight download completes during an aborted navigation:
    // navigate MUST NOT attribute it to this navigation and must still return ERR_ABORTED.
    let cdp = FakeCdp::new(Some("net::ERR_ABORTED"));
    let driver = CdpTabDriver::new(cdp);
    let downloads = Arc::new(TestDownloads::default());
    downloads.start(InFlightDownload {
        id: "dl-preexisting".into(),
        suggested_filename: "unrelated.zip".into(),
        url: Some("https://app.example/unrelated.zip".into()),
    });
    let browser = Arc::new(SingleTabBrowser::new(driver).with_labs(true).with_downloads(downloads.clone()));
    let ctx = ToolContext { browser, file_roots: vec![] };

    let q = downloads.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        q.finish(DownloadResult {
            id: "dl-preexisting".into(),
            seq: 0,
            tab: 1,
            status: DownloadStatus::Completed,
            suggested_filename: "unrelated.zip".into(),
            bytes: 999,
            path: Some("/tmp/agent/downloads/old-unrelated.zip".into()),
            mime: Some("application/zip".into()),
            url: Some("https://app.example/unrelated.zip".into()),
            error: None,
        });
    });

    let nav = navigate_tool();
    let out = nav
        .call(ctx, json!({ "tab": 1, "url": "https://app.example/aborted-nav", "timeout": 150 }))
        .await
        .unwrap();
    assert!(out.is_error, "unrelated existing download must not satisfy aborted navigate: {}", text(&out));
    assert!(text(&out).contains("was aborted"), "{}", text(&out));

    // 2. Single absolute deadline: a small timeout (80 ms) with a new download that never finishes
    // must NOT stall for the old forced 500 ms minimum!
    let cdp2 = FakeCdp::new(Some("net::ERR_ABORTED"));
    let driver2 = CdpTabDriver::new(cdp2);
    let downloads2 = Arc::new(TestDownloads::default());
    let browser2 = Arc::new(SingleTabBrowser::new(driver2).with_labs(true).with_downloads(downloads2.clone()));
    let ctx2 = ToolContext { browser: browser2, file_roots: vec![] };

    let q2 = downloads2.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        q2.start(InFlightDownload {
            id: "dl-stalled".into(),
            suggested_filename: "never.bin".into(),
            url: Some("https://app.example/never.bin".into()),
        });
    });

    let started = std::time::Instant::now();
    let out2 = nav
        .call(ctx2, json!({ "tab": 1, "url": "https://app.example/never.bin", "timeout": 80 }))
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(out2.is_error);
    assert!(elapsed < Duration::from_millis(350), "navigate exceeded small timeout deadline: {elapsed:?}");
}