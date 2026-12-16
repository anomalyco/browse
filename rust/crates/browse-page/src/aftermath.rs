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
    Before { seq: page.event_seq(), url: page.main_url(), tabs, started: Instant::now(), generation: generation(page) }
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
    let mut protected_ui = false;
    if navigated && page.dialog().is_none() {
        let main = page.main_frame();
        match tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await {
            Ok(Ok(info)) => {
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
            Ok(Err(error)) if crate::navigation::is_protected_ui_error(&error) => {
                protected_ui = true;
                out.insert("warning".into(), json!(error.to_string()));
            }
            _ => {}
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
    if navigated && options.detect_challenge && !protected_ui && page.dialog().is_none()
        && let Some(outcome) = challenge::detect(page, Duration::from_millis(challenge::wait_ms())).await {
            let warning = challenge::warning(&outcome);
            out.insert("challenge".into(), serde_json::to_value(&outcome).unwrap_or(Value::Null));
            if outcome.status == "cleared" {
                if page.dialog().is_none() {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    let settled = if page.pending_navigation().is_some() {
                        page.wait_until(
                            deadline.saturating_duration_since(Instant::now()),
                            Duration::from_millis(50),
                            |page| page.pending_navigation().is_none() || page.blocking_dialog().is_some(),
                        )
                        .await
                    } else {
                        true
                    };
                    if settled && page.blocking_dialog().is_none() {
                        let _ = crate::navigation::wait_lifecycle(
                            page,
                            browse_core::LoadState::DomContentLoaded,
                            None,
                            deadline,
                        )
                        .await;
                    }
                }
                let url = page.main_url();
                out.insert("url".into(), json!(url));
                if let Some(pending) = page.pending_navigation().filter(|p| *p != url) {
                    out.insert("pending".into(), json!(pending));
                } else {
                    out.remove("pending");
                }
                let main = page.main_frame();
                if page.dialog().is_none()
                    && let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await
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
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    use browse_core::testing::SingleTabBrowser;
    use browse_core::{
        Arg as DriverArg, CallOptions, CaptureDriver, ConsoleEvent, DocumentId, DriverError, DriverResult, Eval, Evaluated, Frame, FrameId, Image, KeyEvent, LoadState, Modifiers, NavigationId, NetworkEvent, NetworkOptions, PageEvent, PointerEvent, PointerStep, Realm, Receiver, RemoteRef, RequestId, Screenshot, Subscription, TabDriver, Viewport, World,
    };
    use tokio::sync::broadcast;

    use super::*;

    #[derive(Clone, Copy)]
    enum ReloadMode {
        /// Reload commits before the cleared probe, and `DomContentLoaded` arrives afterwards.
        AlreadyCommitted,
        /// Reload is still pending (pre-commit) when the cleared probe runs, then commits and loads.
        PendingCommit,
        /// Reload is pending when the cleared probe runs, then aborts back to the current document.
        PendingAbort,
    }

    /// Fake tab that serves a non-interactive Akamai challenge, then transitions according to `ReloadMode`.
    struct ReloadAfterChallengeTab {
        events: broadcast::Sender<PageEvent>,
        doc: Arc<AtomicU64>,
        probes: AtomicU32,
        dom_ready: Arc<AtomicBool>,
        mode: ReloadMode,
    }

    #[async_trait::async_trait]
    impl CaptureDriver for ReloadAfterChallengeTab {
        async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
            Err(DriverError::Unsupported("console"))
        }
        async fn network(&self, _: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
            Err(DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &RequestId, _: browse_core::BodyKind) -> DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl TabDriver for ReloadAfterChallengeTab {
        fn events(&self) -> broadcast::Receiver<PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> DriverResult<Vec<Frame>> {
            Ok(vec![Frame {
                id: FrameId::from("top"),
                parent: None,
                url: "about:blank".into(),
                name: String::new(),
                document: DocumentId(self.doc.load(Ordering::SeqCst)),
            }])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> DriverResult<Option<NavigationId>> {
            Err(DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> DriverResult<()> {
            Err(DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &Realm, _: &str, _: CallOptions) -> Eval {
            Ok(Ok(Evaluated::Object(RemoteRef::new(
                realm.frame.clone(),
                realm.world,
                DocumentId(self.doc.load(Ordering::SeqCst)),
                "helpers",
            ))))
        }
        async fn call(&self, _: &Receiver, declaration: &str, _: &[DriverArg], _: CallOptions) -> Eval {
            if declaration.contains("this.probe(") {
                let n = self.probes.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // First probe sees the Akamai non-interactive challenge; then the reload either commits
                    // immediately (AlreadyCommitted) or starts without committing yet (PendingCommit / PendingAbort).
                    match self.mode {
                        ReloadMode::AlreadyCommitted => {
                            self.doc.store(3, Ordering::SeqCst);
                            let _ = self.events.send(PageEvent::Committed {
                                frame: FrameId::from("top"),
                                document: DocumentId(3),
                                navigation: Some(NavigationId::from("reload")),
                                url: "https://shop.example/product".into(),
                                name: String::new(),
                            });
                        }
                        ReloadMode::PendingCommit | ReloadMode::PendingAbort => {
                            let _ = self.events.send(PageEvent::NavigationStarted {
                                frame: FrameId::from("top"),
                                navigation: Some(NavigationId::from("reload")),
                                url: "https://shop.example/product".into(),
                            });
                        }
                    }
                    return Ok(Ok(Evaluated::Json(json!({
                        "url": "https://shop.example/",
                        "title": "",
                        "text": "",
                        "textLength": 0,
                        "selectors": ["#sec-if-cpt-container"],
                        "visibleSelectors": []
                    }))));
                }
                // Second probe sees the challenge gone.
                let events = self.events.clone();
                let doc = self.doc.clone();
                let dom_ready = self.dom_ready.clone();
                match self.mode {
                    ReloadMode::AlreadyCommitted => {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            dom_ready.store(true, Ordering::SeqCst);
                            let _ = events.send(PageEvent::Loaded {
                                frame: FrameId::from("top"),
                                document: DocumentId(3),
                                state: LoadState::DomContentLoaded,
                            });
                        });
                        return Ok(Ok(Evaluated::Json(json!({
                            "url": "https://shop.example/product",
                            "title": "",
                            "text": "",
                            "textLength": 0,
                            "selectors": [],
                            "visibleSelectors": []
                        }))));
                    }
                    ReloadMode::PendingCommit => {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            doc.store(3, Ordering::SeqCst);
                            let _ = events.send(PageEvent::Committed {
                                frame: FrameId::from("top"),
                                document: DocumentId(3),
                                navigation: Some(NavigationId::from("reload")),
                                url: "https://shop.example/product".into(),
                                name: String::new(),
                            });
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            dom_ready.store(true, Ordering::SeqCst);
                            let _ = events.send(PageEvent::Loaded {
                                frame: FrameId::from("top"),
                                document: DocumentId(3),
                                state: LoadState::DomContentLoaded,
                            });
                        });
                        return Ok(Ok(Evaluated::Json(json!({
                            "url": "https://shop.example/",
                            "title": "Challenge Interstitial",
                            "text": "",
                            "textLength": 0,
                            "selectors": [],
                            "visibleSelectors": []
                        }))));
                    }
                    ReloadMode::PendingAbort => {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let _ = events.send(PageEvent::NavigationAborted { frame: FrameId::from("top") });
                        });
                        return Ok(Ok(Evaluated::Json(json!({
                            "url": "https://shop.example/",
                            "title": "Inline Storefront Title",
                            "text": "",
                            "textLength": 0,
                            "selectors": [],
                            "visibleSelectors": []
                        }))));
                    }
                }
            }
            if declaration.contains("this.frameInfo(") {
                let doc = self.doc.load(Ordering::SeqCst);
                let ready = self.dom_ready.load(Ordering::SeqCst);
                let (title, ready_state) = match (self.mode, doc, ready) {
                    (_, 3, true) => ("Real Storefront Title", "interactive"),
                    (_, 3, false) => ("", "loading"),
                    (ReloadMode::PendingAbort, _, _) => ("Inline Storefront Title", "interactive"),
                    _ => ("Challenge Interstitial", "interactive"),
                };
                return Ok(Ok(Evaluated::Json(json!({
                    "title": title,
                    "readyState": ready_state,
                    "status": 200,
                    "redirects": 0
                }))));
            }
            Ok(Ok(Evaluated::Json(Value::Null)))
        }
        async fn release(&self, _: Vec<RemoteRef>) {}
        async fn adopt(&self, _: &RemoteRef, _: World) -> DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &FrameId) -> DriverResult<RemoteRef> {
            Err(DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &RemoteRef) -> DriverResult<Option<FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &RemoteRef, _: &[std::path::PathBuf]) -> DriverResult<()> {
            Err(DriverError::Unsupported("set_files"))
        }
        async fn pointer(&self, _: PointerEvent) -> DriverResult<()> {
            Ok(())
        }
        async fn key(&self, _: KeyEvent) -> DriverResult<()> {
            Ok(())
        }
        async fn insert_text(&self, _: &str) -> DriverResult<()> {
            Ok(())
        }
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[PointerStep], _: Modifiers) -> DriverResult<browse_core::DragOutcome> {
            Ok(browse_core::DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> DriverResult<()> {
            Ok(())
        }
        async fn viewport(&self) -> DriverResult<Viewport> {
            Err(DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: Screenshot) -> DriverResult<Image> {
            Err(DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn CaptureDriver {
            self
        }
    }

    async fn run_challenge_reload_scenario(mode: ReloadMode) -> Map<String, Value> {
        let driver = Arc::new(ReloadAfterChallengeTab {
            events: broadcast::channel(32).0,
            doc: Arc::new(AtomicU64::new(1)),
            probes: AtomicU32::new(0),
            dom_ready: Arc::new(AtomicBool::new(false)),
            mode,
        });
        let page = TabPage::attach(1, driver.clone()).await.unwrap();
        let ctx = ToolContext {
            browser: Arc::new(SingleTabBrowser::new(driver.clone())),
            file_roots: Vec::new(),
        };
        let before = before(&ctx, &page).await;

        // Initial navigation commits the challenge page (doc 2) and reaches DomContentLoaded.
        driver.doc.store(2, Ordering::SeqCst);
        driver
            .events
            .send(PageEvent::Committed {
                frame: FrameId::from("top"),
                document: DocumentId(2),
                navigation: Some(NavigationId::from("initial")),
                url: "https://shop.example/".into(),
                name: String::new(),
            })
            .unwrap();
        driver
            .events
            .send(PageEvent::Loaded {
                frame: FrameId::from("top"),
                document: DocumentId(2),
                state: LoadState::DomContentLoaded,
            })
            .unwrap();
        assert!(
            page.wait_until(Duration::from_secs(2), Duration::from_millis(10), |p| {
                p.main_url() == "https://shop.example/" && p.lifecycle_has("top", LoadState::DomContentLoaded)
            })
            .await
        );

        describe(&ctx, &page, &before, AfterOptions::default()).await
    }

    #[tokio::test]
    async fn describe_waits_for_dom_content_loaded_after_non_interactive_challenge_clears() {
        let result = run_challenge_reload_scenario(ReloadMode::AlreadyCommitted).await;
        assert_eq!(result.get("challenge").and_then(|c| c.get("status")), Some(&json!("cleared")));
        assert_eq!(result.get("challenge").and_then(|c| c.get("vendor")), Some(&json!("akamai")));
        assert_eq!(result.get("url"), Some(&json!("https://shop.example/product")));
        assert_eq!(result.get("title"), Some(&json!("Real Storefront Title")));
    }

    #[tokio::test]
    async fn describe_waits_for_pending_reload_to_commit_and_load_after_challenge_clears() {
        let result = run_challenge_reload_scenario(ReloadMode::PendingCommit).await;
        assert_eq!(result.get("challenge").and_then(|c| c.get("status")), Some(&json!("cleared")));
        assert_eq!(result.get("challenge").and_then(|c| c.get("vendor")), Some(&json!("akamai")));
        assert_eq!(result.get("url"), Some(&json!("https://shop.example/product")));
        assert_eq!(result.get("title"), Some(&json!("Real Storefront Title")));
        assert_eq!(result.get("pending"), None);
    }

    #[tokio::test]
    async fn describe_handles_aborted_pending_reload_after_challenge_clears() {
        let result = run_challenge_reload_scenario(ReloadMode::PendingAbort).await;
        assert_eq!(result.get("challenge").and_then(|c| c.get("status")), Some(&json!("cleared")));
        assert_eq!(result.get("url"), Some(&json!("https://shop.example/")));
        assert_eq!(result.get("title"), Some(&json!("Inline Storefront Title")));
        assert_eq!(result.get("pending"), None);
    }
}
