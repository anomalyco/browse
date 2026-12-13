//! What an action changed: navigations, dialogs, new tabs, a challenge page (the "aftermath" of
//! cli/src/execute/code-runner.ts), reported compactly in every action result.

use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{TabId, ToolContext};
use serde_json::{Map, Value, json};

use crate::challenge;
use crate::page::{TabEvent, TabPage};

pub struct Before {
    seq: u64,
    url: String,
    tabs: Vec<TabId>,
    started: Instant,
    /// The main document's generation: a navigation that really replaced the document changes it.
    generation: Option<u64>,
    /// Download-start sequence cursor before the action, present only when Labs `downloads` is enabled on this tab.
    download_start_seq: Option<u64>,
}

impl Before {
    pub(crate) fn download_start_seq(&self) -> Option<u64> {
        self.download_start_seq
    }

    pub(crate) fn started(&self) -> Instant {
        self.started
    }
}

fn generation(page: &TabPage) -> Option<u64> {
    page.frame(&page.main_frame()).map(|f| f.generation)
}

/// The tabs this tab's page opened (its popups), which become agent tabs too.
async fn popups_of(ctx: &ToolContext, tab: TabId) -> anyhow::Result<Vec<browse_core::TabInfo>> {
    Ok(ctx.browser.tabs().await?.into_iter().filter(|t| t.opener == Some(tab)).collect())
}

pub async fn before(ctx: &ToolContext, page: &Arc<TabPage>) -> Before {
    let tabs = popups_of(ctx, page.tab()).await.map(|tabs| tabs.into_iter().map(|t| t.tab).collect()).unwrap_or_default();
    let download_start_seq = if ctx.browser.lab_enabled(page.tab(), "downloads").await {
        Some(ctx.browser.download_start_seq(page.tab()).await)
    } else {
        None
    };
    Before { seq: page.event_seq(), url: page.main_url(), tabs, started: Instant::now(), generation: generation(page), download_start_seq }
}

#[derive(Clone, Copy)]
pub struct AfterOptions {
    /// Give the action a moment to start a navigation, and wait for one that started to commit.
    pub expect_navigation: bool,
    pub navigation_timeout: Duration,
    pub detect_challenge: bool,
}

impl Default for AfterOptions {
    fn default() -> Self {
        AfterOptions { expect_navigation: true, navigation_timeout: Duration::from_secs(10), detect_challenge: true }
    }
}

fn started_navigation(events: &[TabEvent]) -> (bool, bool) {
    let mut started = false;
    let mut committed = false;
    for event in events {
        match event {
            TabEvent::NavigationStarted { .. } => {
                started = true;
                committed = false;
            }
            TabEvent::Navigated { same_document: false, .. } => committed = true,
            _ => {}
        }
    }
    (started, committed)
}

pub async fn after(ctx: &ToolContext, page: &Arc<TabPage>, before: &Before, options: AfterOptions) -> Map<String, Value> {
    let seq = before.seq;
    if options.expect_navigation && page.dialog().is_none() {
        // A navigation the input started synchronously is announced before Chrome answers the input event, so it
        // is already queued; this short wait catches it and ones started a frame later.
        page.wait_until(Duration::from_millis(75), Duration::from_millis(50), |page| {
            let (started, _) = started_navigation(&page.events_since(seq));
            started || page.dialog().is_some()
        })
        .await;
        let (started, committed) = started_navigation(&page.events_since(seq));
        if started && !committed {
            page.wait_until(options.navigation_timeout, Duration::from_millis(100), |page| {
                started_navigation(&page.events_since(seq)).1 || page.dialog().is_some()
            })
            .await;
        }
        let (_, committed) = started_navigation(&page.events_since(seq));
        if committed {
            let main = page.main_frame();
            let remaining = options.navigation_timeout.saturating_sub(before.started.elapsed()).max(Duration::from_millis(500));
            page.wait_until(remaining, Duration::from_millis(100), |page| page.lifecycle_has(&main, browse_core::LoadState::DomContentLoaded) || page.dialog().is_some()).await;
        }
    }
    if let Some(after_start_seq) = before.download_start_seq
        && page.dialog().is_none()
        && ctx.browser.has_download_activity(page.tab(), after_start_seq).await
    {
        let (finished, _) = ctx.browser.downloads_started_since(page.tab(), after_start_seq).await;
        if finished.is_empty() {
            let deadline = before.started + options.navigation_timeout;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let _ = ctx.browser.wait_for_download_started_since(page.tab(), after_start_seq, remaining).await;
        }
    }
    describe(ctx, page, before, options).await
}

pub async fn describe(ctx: &ToolContext, page: &Arc<TabPage>, before: &Before, options: AfterOptions) -> Map<String, Value> {
    // A dialog browse answers by itself (auto policy, beforeunload) is being handled in the background.
    if page.dialog().is_some() && page.blocking_dialog().is_none() {
        page.wait_until(Duration::from_secs(2), Duration::from_millis(25), |page| page.dialog().is_none()).await;
    }
    let events = page.events_since(before.seq);
    let mut out = Map::new();
    let url = page.main_url();
    out.insert("url".into(), json!(url));
    if let Some(pending) = page.pending_navigation().filter(|p| *p != url) {
        // A navigation that started and is still loading; `url` is what the tab shows until it commits.
        out.insert("pending".into(), json!(pending));
    }
    let navigations: Vec<&str> = events.iter().filter_map(|e| match e { TabEvent::Navigated { url, same_document: false } => Some(url.as_str()), _ => None }).collect();
    // A late commit event of the previous document doesn't count: the document itself must have changed.
    let navigated = !navigations.is_empty() && generation(page) != before.generation;
    if navigated {
        out.insert("navigated".into(), json!(true));
        if before.url != url {
            out.insert("from".into(), json!(before.url));
        }
        if navigations.len() > 1 {
            out.insert("redirects".into(), json!(navigations.len() - 1));
        }
    } else if before.url != url {
        out.insert("urlChanged".into(), json!({ "from": before.url }));
    }
    if navigated && page.dialog().is_none() {
        let main = page.main_frame();
        if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await {
            if let Some(title) = info["title"].as_str() {
                out.insert("title".into(), json!(title));
            }
            if let Some(status) = info["status"].as_u64() {
                out.insert("status".into(), json!(status));
            }
            // Server redirects the navigation timing entry saw (same-origin ones) plus client-side ones.
            let redirects = navigations.len() - 1 + info["redirects"].as_u64().unwrap_or(0) as usize;
            if redirects > 0 {
                out.insert("redirects".into(), json!(redirects));
            }
            if info["errorPage"].as_bool() == Some(true) && info["status"].as_u64().is_none() {
                let error = info["netError"].as_str().unwrap_or("a network error");
                out.insert("warning".into(), json!(format!("The browser could not load {url} ({error}) and shows its error page instead.")));
            }
        }
    }
    let handled: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::DialogClosed { accepted, auto: true } => Some(json!(if *accepted { "accepted" } else { "dismissed" })), _ => None }).collect();
    let opened: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::Dialog(d) => Some(json!({ "type": d.kind, "message": d.message })), _ => None }).collect();
    if let Some(dialog) = page.dialog() {
        out.insert("dialog".into(), json!({ "type": dialog.kind, "message": dialog.message, "pending": true, "next": "call dialog with action \"accept\" or \"dismiss\"; the page is paused until then" }));
    } else if !opened.is_empty() {
        out.insert("dialogs".into(), json!(opened.iter().zip(handled.iter().chain(std::iter::repeat(&json!("handled")))).map(|(d, h)| { let mut d = d.clone(); d["handled"] = h.clone(); d }).collect::<Vec<_>>()));
    }
    if events.iter().any(|e| matches!(e, TabEvent::Crashed)) {
        out.insert("crashed".into(), json!(true));
    }
    // A popup the page opened (Page.windowOpen) can take a moment to show up as a tab.
    let popups = events.iter().filter(|e| matches!(e, TabEvent::Popup { .. })).count();
    if popups > 0 {
        let until = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < until {
            match popups_of(ctx, page.tab()).await {
                Ok(tabs) if tabs.iter().filter(|t| !before.tabs.contains(&t.tab)).count() >= popups => break,
                Ok(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(_) => break,
            }
        }
    }
    if let Ok(tabs) = popups_of(ctx, page.tab()).await {
        let new: Vec<Value> = tabs.iter().filter(|t| !before.tabs.contains(&t.tab)).map(|t| json!({ "tab": t.tab, "url": t.url })).collect();
        if !new.is_empty() {
            out.insert("newTabs".into(), json!(new));
        }
    } else {
        let popups: Vec<Value> = events.iter().filter_map(|e| match e { TabEvent::Popup { url } => Some(json!({ "url": url })), _ => None }).collect();
        if !popups.is_empty() {
            out.insert("newTabs".into(), json!(popups));
        }
    }
    if let Some(after_start_seq) = before.download_start_seq {
        let (finished, inflight) = ctx.browser.downloads_started_since(page.tab(), after_start_seq).await;
        if !finished.is_empty() {
            if let Ok(value) = serde_json::to_value(&finished) {
                out.insert("downloads".into(), value);
            }
        } else if !inflight.is_empty() {
            out.entry("warning").or_insert_with(|| {
                json!("A download is still in progress; call downloads with action \"wait\" to wait for it to finish.")
            });
        }
    }
    if navigated && options.detect_challenge && page.dialog().is_none()
        && let Some(outcome) = challenge::detect(page, Duration::from_millis(challenge::wait_ms())).await {
            let warning = challenge::warning(&outcome);
            out.insert("challenge".into(), serde_json::to_value(&outcome).unwrap_or(Value::Null));
            if outcome.status == "cleared" {
                out.insert("url".into(), json!(page.main_url()));
                let main = page.main_frame();
                if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await
                    && let Some(title) = info["title"].as_str() {
                        out.insert("title".into(), json!(title));
                    }
            }
            if let Some(warning) = warning {
                out.insert("warning".into(), json!(warning));
            }
        }
    out
}
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
    use browse_core::testing::{SingleTabBrowser, TestDownloads};
    use browse_core::{DownloadResult, DownloadStatus, InFlightDownload, ToolContext};
    use serde_json::{Value, json};
    use tokio::sync::broadcast;

    use super::*;

    struct StubCdp(broadcast::Sender<CdpEvent>);

    impl StubCdp {
        fn new() -> Arc<Self> {
            let (tx, _) = broadcast::channel(32);
            Arc::new(Self(tx))
        }
    }

    #[async_trait]
    impl Cdp for StubCdp {
        async fn send(&self, method: &str, _params: Value, _session: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://app.example/" } } })),
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.0.subscribe()
        }
    }

    #[tokio::test]
    async fn aftermath_reports_completed_downloads_and_inflight_warning_only_when_lab_is_on() {
        let downloads = Arc::new(TestDownloads::default());
        let driver = CdpTabDriver::new(StubCdp::new());
        let browser = Arc::new(
            SingleTabBrowser::new(driver.clone())
                .with_labs(true)
                .with_downloads(downloads.clone()),
        );
        let ctx = ToolContext { browser, file_roots: vec![] };
        let page = TabPage::attach(1, driver).await.unwrap();

        // 1. Download starts during action and finishes shortly after -> aftermath waits and includes `downloads`.
        let b1 = before(&ctx, &page).await;
        downloads.start(InFlightDownload {
            id: "dl-after-1".into(),
            suggested_filename: "invoice.pdf".into(),
            url: Some("https://app.example/invoice.pdf".into()),
        });
        let q = downloads.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            q.finish(DownloadResult {
                id: "dl-after-1".into(),
                seq: 0,
                tab: 1,
                status: DownloadStatus::Completed,
                suggested_filename: "invoice.pdf".into(),
                bytes: 2048,
                path: Some("/tmp/agent/downloads/xyz-invoice.pdf".into()),
                mime: Some("application/pdf".into()),
                url: Some("https://app.example/invoice.pdf".into()),
                error: None,
            });
        });
        let a1 = after(
            &ctx,
            &page,
            &b1,
            AfterOptions { expect_navigation: false, navigation_timeout: Duration::from_secs(2), detect_challenge: false },
        )
        .await;
        assert_eq!(a1["downloads"][0]["status"], "completed");
        assert_eq!(a1["downloads"][0]["suggestedFilename"], "invoice.pdf");
        assert_eq!(a1["downloads"][0]["bytes"], 2048);

        // 2. Download stays in flight without completing -> describe emits warning.
        let b2 = before(&ctx, &page).await;
        downloads.start(InFlightDownload {
            id: "dl-slow".into(),
            suggested_filename: "huge.iso".into(),
            url: None,
        });
        let a2 = describe(
            &ctx,
            &page,
            &b2,
            AfterOptions { expect_navigation: false, navigation_timeout: Duration::from_millis(50), detect_challenge: false },
        )
        .await;
        assert!(!a2.contains_key("downloads"));
        assert!(a2["warning"].as_str().unwrap().contains("downloads"));

        // 2b. Subsequent ordinary click while "dl-slow" is STILL in flight must NOT block or report stale download state.
        let b_click = before(&ctx, &page).await;
        let click_started = Instant::now();
        let a_click = after(
            &ctx,
            &page,
            &b_click,
            AfterOptions { expect_navigation: false, navigation_timeout: Duration::from_secs(2), detect_challenge: false },
        )
        .await;
        assert!(click_started.elapsed() < Duration::from_millis(250), "ordinary click blocked on previous inflight download");
        assert!(!a_click.contains_key("downloads"));
        assert!(!a_click.contains_key("warning"));
        page.release().await;

        // 3. Lab OFF -> zero downloads key or warning.
        let driver_off = CdpTabDriver::new(StubCdp::new());
        let browser_off = Arc::new(
            SingleTabBrowser::new(driver_off.clone())
                .with_labs(false)
                .with_downloads(downloads),
        );
        let ctx_off = ToolContext { browser: browser_off, file_roots: vec![] };
        let page_off = TabPage::attach(1, driver_off).await.unwrap();
        let b3 = before(&ctx_off, &page_off).await;
        assert!(b3.download_start_seq().is_none());
        let a3 = after(
            &ctx_off,
            &page_off,
            &b3,
            AfterOptions { expect_navigation: false, navigation_timeout: Duration::from_millis(50), detect_challenge: false },
        )
        .await;
        assert!(!a3.contains_key("downloads"));
        assert!(!a3.contains_key("warning"));
        page_off.release().await;
    }
}
