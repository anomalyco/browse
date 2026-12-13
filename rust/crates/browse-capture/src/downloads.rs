//! `downloads` (Labs): wait for or list browser-managed downloads started by an agent tab.
//! Off unless the user turns on "Capture downloads" under Labs on the browse extension's options page.

use std::time::Duration;

use async_trait::async_trait;
use browse_core::{Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Value, json};

use crate::{arg_int, arg_str, bail_user, respond, tab_schema, target_tab};

/// The Labs feature this tool belongs to (`browse_relay::settings::LABS`).
pub(crate) const LAB: &str = "downloads";

const LAB_OFF: &str = "Capturing browser downloads is a browse Labs feature and it's off in this browser. The user can turn on \"Capture downloads\" under Labs on the browse extension's options page.";

const DEFAULT_TIMEOUT_MS: i64 = 30_000;
const MAX_TIMEOUT_MS: i64 = 120_000;

pub(crate) struct DownloadsTool;

#[async_trait]
impl Tool for DownloadsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "downloads".into(),
            description: "Wait for or list browser-managed downloads started by a tab. Completed files are copied into browse's agent files directory; returns {status, suggestedFilename, bytes, path?, mime?, url?, error?} or {seq, downloads, inFlight?}."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tab": tab_schema(),
                    "action": {
                        "type": "string",
                        "enum": ["wait", "list"],
                        "description": "wait (default): wait for the next completed download on this tab; list: return completed and in-flight downloads."
                    },
                    "afterSeq": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only consider downloads with seq > afterSeq (from an earlier list or download result)."
                    },
                    "timeout": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_MS,
                        "description": "Milliseconds to wait when action is wait (default 30000, max 120000)."
                    }
                },
                "required": ["tab"],
                "additionalProperties": false
            }),
            output_schema: None,
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        respond(
            async {
                let tab = target_tab(&args)?;
                if !ctx.browser.lab_enabled(tab, LAB).await {
                    bail_user!("{LAB_OFF}");
                }
                let action = match arg_str(&args, "action")? {
                    None | Some("wait") => "wait",
                    Some("list") => "list",
                    Some(_) => bail_user!("action must be \"wait\" or \"list\""),
                };
                let after_seq = arg_int(&args, "afterSeq", 0, i64::MAX)?.map(|v| v as u64);

                if action == "list" {
                    let (seq, downloads, inflight) = ctx.browser.downloads_since(tab, after_seq.unwrap_or(0)).await;
                    let mut out = serde_json::Map::new();
                    out.insert("seq".into(), json!(seq));
                    out.insert("downloads".into(), serde_json::to_value(&downloads)?);
                    if !inflight.is_empty() {
                        out.insert("inFlight".into(), serde_json::to_value(&inflight)?);
                    }
                    return crate::json_output(&Value::Object(out));
                }

                let timeout_ms = arg_int(&args, "timeout", 1, MAX_TIMEOUT_MS)?.unwrap_or(DEFAULT_TIMEOUT_MS) as u64;
                let cursor = match after_seq {
                    Some(seq) => seq,
                    None => ctx.browser.downloads_since(tab, u64::MAX).await.0,
                };
                match ctx.browser.wait_for_download(tab, cursor, Duration::from_millis(timeout_ms)).await? {
                    Some(result) => crate::json_output(&result),
                    None => bail_user!("Timed out after {timeout_ms} ms waiting for a download on tab {tab}"),
                }
            }
            .await,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use browse_core::testing::{SingleTabBrowser, TestDownloads};
    use browse_core::{DownloadResult, DownloadStatus, InFlightDownload, Tool, ToolContext};
    use serde_json::json;

    use super::*;
    use crate::testing::FakeCdp;

    fn ctx(labs: bool) -> (ToolContext, Arc<TestDownloads>) {
        let cdp = FakeCdp::new();
        let driver = browse_cdp::CdpTabDriver::new(cdp);
        let downloads = Arc::new(TestDownloads::default());
        let browser = Arc::new(SingleTabBrowser::new(driver).with_labs(labs).with_downloads(downloads.clone()));
        (ToolContext { browser, file_roots: vec![] }, downloads)
    }

    fn text(output: &ToolOutput) -> String {
        output
            .content
            .iter()
            .filter_map(|c| match c {
                browse_core::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn refuses_when_lab_is_off() {
        let (ctx, _) = ctx(false);
        let out = DownloadsTool.call(ctx, json!({ "tab": 1 })).await.unwrap();
        assert!(out.is_error);
        assert!(text(&out).contains("Capture downloads"), "{}", text(&out));
    }

    #[tokio::test]
    async fn lists_waits_and_times_out_when_lab_is_on() {
        let (ctx, queue) = ctx(true);
        queue.start(InFlightDownload {
            id: "dl-1".into(),
            suggested_filename: "report.csv".into(),
            url: Some("https://example.com/report.csv".into()),
        });

        let list_out = DownloadsTool.call(ctx.clone(), json!({ "tab": 1, "action": "list" })).await.unwrap();
        assert!(!list_out.is_error);
        let listed: Value = serde_json::from_str(&text(&list_out)).unwrap();
        assert_eq!(listed["seq"], 0);
        assert_eq!(listed["downloads"], json!([]));
        assert_eq!(listed["inFlight"][0]["id"], "dl-1");

        let q2 = queue.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            q2.finish(DownloadResult {
                id: "dl-1".into(),
                seq: 0,
                tab: 1,
                status: DownloadStatus::Completed,
                suggested_filename: "report.csv".into(),
                bytes: 42,
                path: Some("/tmp/agent/downloads/abc-report.csv".into()),
                mime: Some("text/csv".into()),
                url: Some("https://example.com/report.csv".into()),
                error: None,
            });
        });

        let wait_out = DownloadsTool.call(ctx.clone(), json!({ "tab": 1, "action": "wait", "timeout": 2000 })).await.unwrap();
        assert!(!wait_out.is_error);
        let waited: Value = serde_json::from_str(&text(&wait_out)).unwrap();
        assert_eq!(waited["status"], "completed");
        assert_eq!(waited["suggestedFilename"], "report.csv");
        assert_eq!(waited["bytes"], 42);
        assert_eq!(waited["seq"], 1);

        let timeout_out = DownloadsTool
            .call(ctx, json!({ "tab": 1, "action": "wait", "afterSeq": 1, "timeout": 30 }))
            .await
            .unwrap();
        assert!(timeout_out.is_error);
        assert!(text(&timeout_out).contains("Timed out after 30 ms"));
    }
}