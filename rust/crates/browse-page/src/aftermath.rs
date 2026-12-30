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
    main_frame: String,
    url: String,
    tabs: Vec<TabId>,
    /// The main document's generation: a navigation that really replaced the document changes it.
    generation: Option<u64>,
}

fn generation(page: &TabPage) -> Option<u64> {
    page.frame(&page.main_frame()).map(|f| f.generation)
}

/// Records HTTP status, server redirects (added to any client-side `redirects` already in `out`), and an error-page
/// warning from a main-frame `frameInfo` result.
fn record_navigation_info(out: &mut Map<String, Value>, info: &Value, url: &str) {
    let had_status = out.contains_key("status");
    if let Some(status) = info["status"].as_u64() {
        out.entry("status").or_insert_with(|| json!(status));
    }
    // Server redirects the navigation timing entry saw (same-origin ones) plus client-side ones.
    // Skip when `status` was already recorded so a fallback `read_title` cannot double-count server redirects.
    if !had_status {
        let server_redirects = info["redirects"].as_u64().unwrap_or(0);
        if server_redirects > 0 {
            let existing = out.get("redirects").and_then(Value::as_u64).unwrap_or(0);
            out.insert("redirects".into(), json!(existing.saturating_add(server_redirects)));
        }
    }
    if info["errorPage"].as_bool() == Some(true) && !out.contains_key("status") {
        let error = info["netError"].as_str().unwrap_or("a network error");
        out.entry("warning").or_insert_with(|| {
            json!(format!("The browser could not load {url} ({error}) and shows its error page instead."))
        });
    }
}

/// Reads the main frame's title after a completed navigation, recording protected-UI observation failures as warnings.
/// When `out` already marks `navigated: true`, also fills missing navigation metadata from the same `frameInfo` call.
pub(crate) async fn read_title(page: &TabPage, out: &mut Map<String, Value>) {
    let main = page.main_frame();
    match tokio::time::timeout(Duration::from_secs(2), page.call_value(&main, "frameInfo", vec![], false)).await {
        Ok(Ok(info)) => {
            out.insert("title".into(), info["title"].clone());
            if out.get("navigated") == Some(&Value::Bool(true)) {
                let url = out.get("url").and_then(Value::as_str).map_or_else(|| page.main_url(), |u| u.to_owned());
                record_navigation_info(out, &info, &url);
            }
        }
        Ok(Err(error)) if crate::navigation::is_protected_ui_error(&error) => {
            out.insert("warning".into(), json!(crate::navigation::observation_warning(&error)));
        }
        _ => {}
    }
}

/// The tabs this tab's page opened (its popups), which become agent tabs too.
async fn popups_of(ctx: &ToolContext, tab: TabId) -> anyhow::Result<Vec<browse_core::TabInfo>> {
    Ok(ctx.browser.tabs().await?.into_iter().filter(|t| t.opener == Some(tab)).collect())
}

pub async fn before(ctx: &ToolContext, page: &Arc<TabPage>) -> Before {
    let tabs = popups_of(ctx, page.tab()).await.map(|tabs| tabs.into_iter().map(|t| t.tab).collect()).unwrap_or_default();
    Before { seq: page.event_seq(), main_frame: page.main_frame(), url: page.main_url(), tabs, generation: generation(page) }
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
    // Locating a target or typing can take the entire action timeout before navigation even starts.
    let started_at = Instant::now();
    let seq = before.seq;
    if options.expect_navigation && page.dialog().is_none() {
        // A navigation the input started synchronously is announced before Chrome answers the input event, so it
        // is already queued; this short wait catches it and ones started a frame later.
        page.wait_until(Duration::from_millis(75), Duration::from_millis(50), |page| {
            let (started, committed) = started_navigation(&page.events_since(seq));
            started || committed || page.dialog().is_some()
        })
        .await;
        let (started, committed) = started_navigation(&page.events_since(seq));
        if started && !committed {
            page.wait_until(options.navigation_timeout.saturating_sub(started_at.elapsed()), Duration::from_millis(100), |page| {
                started_navigation(&page.events_since(seq)).1 || page.dialog().is_some()
            })
            .await;
        }
        let (_, committed) = started_navigation(&page.events_since(seq));
        if committed {
            let dcl_timeout = options.navigation_timeout.saturating_sub(started_at.elapsed()).max(Duration::from_millis(500));
            let waited_gen = generation(page);
            let wait_started = Instant::now();
            let dcl_ready = if page.main_frame() != before.main_frame {
                // A swapped-in main frame (such as an activated prerender) may already have passed DOMContentLoaded
                // before activation and emit no new lifecycle event, so check readyState right away.
                let main = page.main_frame();
                let already_ready = page.lifecycle_has(&main, browse_core::LoadState::DomContentLoaded)
                    || page.dialog().is_some()
                    || matches!(
                        tokio::time::timeout(Duration::from_millis(500).min(dcl_timeout), page.call_value(&main, "frameInfo", vec![], false)).await,
                        Ok(Ok(info)) if matches!(info["readyState"].as_str(), Some("interactive" | "complete"))
                    );
                if already_ready {
                    true
                } else {
                    crate::navigation::wait_lifecycle(page, browse_core::LoadState::DomContentLoaded, None, wait_started + dcl_timeout).await
                }
            } else {
                page.wait_until(dcl_timeout, Duration::from_millis(100), |page| {
                    page.lifecycle_has(&page.main_frame(), browse_core::LoadState::DomContentLoaded) || page.dialog().is_some()
                })
                .await
            };
            if !dcl_ready && page.dialog().is_none() {
                return describe_aftermath(ctx, page, before, options, true, waited_gen, wait_started.elapsed()).await;
            }
        }
    }
    describe(ctx, page, before, options).await
}

pub async fn describe(ctx: &ToolContext, page: &Arc<TabPage>, before: &Before, options: AfterOptions) -> Map<String, Value> {
    describe_aftermath(ctx, page, before, options, false, None, Duration::ZERO).await
}

async fn frame_info(page: &TabPage, dcl_timed_out: bool, waited_gen: Option<u64>) -> anyhow::Result<(Value, bool)> {
    // Only evidence for a timeout belongs to a particular document. Metadata follows redirects.
    let main = page.main_frame();
    let pinned = dcl_timed_out && waited_gen.is_some() && generation(page) == waited_gen;
    let info = tokio::time::timeout(Duration::from_secs(2), async {
        if pinned {
            page.call_value_for_generation(&main, waited_gen, "frameInfo", vec![]).await
        } else {
            page.call_value(&main, "frameInfo", vec![], false).await
        }
    }).await??;
    let loading = pinned && info["readyState"].as_str() == Some("loading") && info["errorPage"].as_bool() != Some(true);
    Ok((info, loading))
}

async fn describe_aftermath(
    ctx: &ToolContext,
    page: &Arc<TabPage>,
    before: &Before,
    options: AfterOptions,
    mut dcl_timed_out: bool,
    mut waited_gen: Option<u64>,
    mut waited: Duration,
) -> Map<String, Value> {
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
    let mut ready_state_loading = false;
    let mut protected_ui = false;
    if navigated && page.dialog().is_none() {
        match frame_info(page, dcl_timed_out, waited_gen).await {
            Ok((info, loading)) => {
                ready_state_loading = loading;
                if let Some(title) = info["title"].as_str() {
                    out.insert("title".into(), json!(title));
                }
                record_navigation_info(&mut out, &info, &url);
            }
            Err(error) if crate::navigation::is_protected_ui_error(&error) => {
                protected_ui = true;
                out.insert("warning".into(), json!(crate::navigation::observation_warning(&error)));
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
                // The original timeout describes the challenge. Check the replacement document independently.
                let mut reload_timed_out = false;
                if page.dialog().is_none() {
                    let deadline = Instant::now() + options.navigation_timeout;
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
                        waited_gen = generation(page);
                        let wait_started = Instant::now();
                        reload_timed_out = !crate::navigation::wait_lifecycle(
                            page,
                            browse_core::LoadState::DomContentLoaded,
                            None,
                            deadline,
                        )
                        .await;
                        waited = wait_started.elapsed();
                    }
                }
                dcl_timed_out = reload_timed_out;
                let url = page.main_url();
                out.insert("url".into(), json!(url));
                if let Some(pending) = page.pending_navigation().filter(|p| *p != url) {
                    out.insert("pending".into(), json!(pending));
                } else {
                    out.remove("pending");
                }
                ready_state_loading = false;
                if page.dialog().is_none()
                    && let Ok((info, loading)) = frame_info(page, dcl_timed_out, waited_gen).await
                {
                    ready_state_loading = loading;
                    if let Some(title) = info["title"].as_str() {
                        out.insert("title".into(), json!(title));
                    }
                }
            }
            if let Some(warning) = warning {
                out.insert("warning".into(), json!(warning));
            }
        }
    // The tab can crash while frameInfo or challenge detection is in flight.
    if events.iter().any(|e| matches!(e, TabEvent::Crashed))
        || page.events_since(before.seq).iter().any(|e| matches!(e, TabEvent::Crashed))
    {
        out.insert("crashed".into(), json!(true));
    }
    if dcl_timed_out
        && navigated
        && ready_state_loading
        && page.alive()
        && waited_gen.is_some()
        && generation(page) == waited_gen
        && page.dialog().is_none()
        && !page.lifecycle_has(&page.main_frame(), browse_core::LoadState::DomContentLoaded)
        && !out.contains_key("dialog")
        && !out.contains_key("crashed")
        && !out.contains_key("warning")
    {
        out.insert("warning".into(), json!(format!("Timed out after {} ms waiting for domcontentloaded; the page may still be loading.", waited.as_millis())));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use browse_core::testing::SingleTabBrowser;
    use browse_core::{
        Arg as DriverArg, CallOptions, CaptureDriver, CloseReason, ConsoleEvent, Dialog, DialogKind, DocumentId, DriverError, DriverResult, Eval, Evaluated, Frame, FrameId, Image, KeyEvent, LoadState, Modifiers, NavigationId, NetworkEvent, NetworkOptions, PageEvent, PointerEvent, PointerStep, Realm, Receiver, RemoteRef, RequestId, Screenshot, Subscription, TabDriver, Viewport, World,
    };
    use tokio::sync::{Notify, broadcast};

    use super::*;

    const SHOP: &str = "https://shop.example/";
    const PRODUCT: &str = "https://shop.example/product";
    const CHECKOUT: &str = "https://shop.example/checkout";
    const WAIT: Duration = Duration::from_millis(500);

    #[derive(Clone, Copy)]
    enum Mode {
        Ready(&'static str),
        StaleOnce,
        FailOnce,
        ErrorPage(Option<u16>),
        ProtectedUi,
        Fail,
        PauseFrameInfo,
        Challenge,
    }

    struct FakeTab {
        events: broadcast::Sender<PageEvent>,
        doc: AtomicU64,
        loaded: AtomicU64,
        mode: Mode,
        first_probe: AtomicBool,
        probed: Notify,
        resume: Notify,
    }

    impl FakeTab {
        fn start(&self, url: &str) {
            self.events.send(PageEvent::NavigationStarted {
                frame: FrameId::from("top"), navigation: None, url: url.into(),
            }).unwrap();
        }

        fn commit(&self, doc: u64, url: &str) {
            self.doc.store(doc, Ordering::SeqCst);
            self.events.send(PageEvent::Committed {
                frame: FrameId::from("top"), document: DocumentId(doc), navigation: None,
                url: url.into(), name: String::new(),
            }).unwrap();
        }

        fn load(&self, doc: u64) {
            self.loaded.store(doc, Ordering::SeqCst);
            self.events.send(PageEvent::Loaded {
                frame: FrameId::from("top"), document: DocumentId(doc), state: LoadState::DomContentLoaded,
            }).unwrap();
        }

        async fn wait_for_probe(&self) {
            tokio::time::timeout(Duration::from_secs(4), self.probed.notified()).await.unwrap();
        }
    }

    #[async_trait::async_trait]
    impl CaptureDriver for FakeTab {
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
    impl TabDriver for FakeTab {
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
            let doc = self.doc.load(Ordering::SeqCst);
            let url = if doc == 3 { PRODUCT } else { SHOP };
            if matches!(self.mode, Mode::ProtectedUi) {
                assert!(!declaration.contains("this.probe("), "protected UI must skip challenge detection");
            }
            if declaration.contains("this.probe(") && matches!(self.mode, Mode::Challenge) {
                self.probed.notify_one();
                let first = self.first_probe.swap(false, Ordering::SeqCst);
                return Ok(Ok(Evaluated::Json(if first {
                    json!({"url": url, "selectors": ["#sec-if-cpt-container"]})
                } else {
                    json!({"url": url})
                })));
            }
            if !declaration.contains("this.frameInfo(") {
                return Ok(Ok(Evaluated::Json(Value::Null)));
            }
            let info = match self.mode {
                Mode::Ready(state) => json!({"title": "Submitted", "readyState": state}),
                Mode::StaleOnce if self.first_probe.swap(false, Ordering::SeqCst) => return Err(DriverError::Stale),
                Mode::StaleOnce => json!({"title": "Submitted", "status": 200, "redirects": 1}),
                Mode::FailOnce if self.first_probe.swap(false, Ordering::SeqCst) => {
                    return Err(DriverError::Unsupported("frameInfo"));
                }
                Mode::FailOnce => json!({"title": "Broken", "status": 200, "redirects": 1}),
                Mode::ErrorPage(status) => json!({
                    "readyState": "loading", "errorPage": true, "status": status, "netError": "net::ERR_CONNECTION_REFUSED",
                }),
                Mode::ProtectedUi => return Err(DriverError::ProtectedUi { message: "Another extension's popup is covering the page. Press Escape, then retry.".into(), interrupted: false }),
                Mode::Fail => return Err(DriverError::Unsupported("frameInfo")),
                Mode::PauseFrameInfo => {
                    self.probed.notify_one();
                    self.resume.notified().await;
                    json!({"readyState": "loading"})
                }
                Mode::Challenge if self.loaded.load(Ordering::SeqCst) != doc => json!({"title": "", "readyState": "loading"}),
                Mode::Challenge => {
                    let title = match doc {
                        4 => "Checkout",
                        3 => "Real Storefront Title",
                        _ => "Inline Storefront Title",
                    };
                    json!({"title": title, "readyState": "interactive"})
                }
            };
            Ok(Ok(Evaluated::Json(info)))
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
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[PointerStep], _: Modifiers) -> browse_core::DragDelivery {
            browse_core::DragDelivery::Acked(browse_core::DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> DriverResult<()> {
            self.resume.notified().await;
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

    const OPTIONS: AfterOptions = AfterOptions { expect_navigation: true, navigation_timeout: WAIT, detect_challenge: false };

    async fn setup(mode: Mode) -> (ToolContext, Arc<FakeTab>, Arc<TabPage>, Before) {
        let tab = Arc::new(FakeTab {
            events: broadcast::channel(32).0,
            doc: AtomicU64::new(1),
            loaded: AtomicU64::new(0),
            mode,
            first_probe: AtomicBool::new(true),
            probed: Notify::new(),
            resume: Notify::new(),
        });
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(tab.clone())), file_roots: Vec::new() };
        let page = TabPage::attach(1, tab.clone()).await.unwrap();
        let before = before(&ctx, &page).await;
        (ctx, tab, page, before)
    }

    async fn navigate(tab: &FakeTab, page: &TabPage) {
        tab.start(SHOP);
        tab.commit(2, SHOP);
        assert!(page.wait_until(WAIT, WAIT, |p| generation(p) == Some(2)).await);
    }

    async fn run(mode: Mode) -> Map<String, Value> {
        let (ctx, tab, page, before) = setup(mode).await;
        navigate(&tab, &page).await;
        after(&ctx, &page, &before, AfterOptions { detect_challenge: true, ..OPTIONS }).await
    }

    fn assert_timeout(out: &Map<String, Value>, minimum_ms: u128) {
        let ms = out["warning"].as_str().unwrap()
            .strip_prefix("Timed out after ").unwrap()
            .strip_suffix(" ms waiting for domcontentloaded; the page may still be loading.").unwrap();
        assert!(ms.parse::<u128>().unwrap() >= minimum_ms, "{out:?}");
    }

    #[derive(Clone, Copy)]
    enum Reload {
        AlreadyCommitted,
        Redirect,
        PendingCommit,
        PendingAbort,
        Stuck,
    }

    async fn challenge_reload(reload: Reload, initial_dcl: bool) -> Map<String, Value> {
        let (ctx, tab, page, before) = setup(Mode::Challenge).await;
        navigate(&tab, &page).await;
        if initial_dcl {
            tab.load(2);
            assert!(page.wait_until(WAIT, WAIT, |p| p.lifecycle_has("top", LoadState::DomContentLoaded)).await);
        }
        let options = AfterOptions { detect_challenge: true, ..OPTIONS };
        let report = async {
            if initial_dcl {
                describe(&ctx, &page, &before, options).await
            } else {
                after(&ctx, &page, &before, options).await
            }
        };
        let (out, ()) = tokio::join!(report, async {
            tab.wait_for_probe().await; // Akamai interstitial
            tab.start(PRODUCT);
            if matches!(reload, Reload::AlreadyCommitted | Reload::Redirect | Reload::Stuck) {
                tab.commit(3, PRODUCT);
            }
            tab.wait_for_probe().await; // Challenge cleared; the reload may still be pending.
            match reload {
                Reload::Redirect => {
                    // The reload committed, but redirects before reaching DOMContentLoaded.
                    tab.start(CHECKOUT);
                    tab.commit(4, CHECKOUT);
                    tab.load(4);
                }
                Reload::PendingAbort => {
                    tab.events.send(PageEvent::NavigationAborted { frame: FrameId::from("top") }).unwrap();
                }
                Reload::AlreadyCommitted | Reload::PendingCommit => {
                    if matches!(reload, Reload::PendingCommit) {
                        tab.commit(3, PRODUCT);
                        assert!(page.wait_until(WAIT, WAIT, |p| generation(p) == Some(3)).await);
                    }
                    tab.load(3);
                }
                Reload::Stuck => {}
            }
        });
        assert_eq!(out["challenge"]["status"], "cleared");
        assert_eq!(out["challenge"]["vendor"], "akamai");
        assert!(!out.contains_key("pending"));
        out
    }

    #[tokio::test]
    async fn describe_waits_for_committed_and_pending_reloads_after_challenge_clears() {
        for reload in [Reload::AlreadyCommitted, Reload::PendingCommit] {
            let out = challenge_reload(reload, true).await;
            assert_eq!(out["url"], PRODUCT);
            assert_eq!(out["title"], "Real Storefront Title");
            assert!(!out.contains_key("warning"));
        }
    }

    #[tokio::test]
    async fn describe_follows_redirect_during_post_challenge_lifecycle_wait() {
        let out = challenge_reload(Reload::Redirect, true).await;
        assert_eq!(out["url"], CHECKOUT);
        assert_eq!(out["title"], "Checkout");
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn describe_handles_aborted_pending_reload_after_challenge_clears() {
        let out = challenge_reload(Reload::PendingAbort, true).await;
        assert_eq!(out["url"], SHOP);
        assert_eq!(out["title"], "Inline Storefront Title");
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn settled_reload_does_not_inherit_the_challenge_dcl_timeout() {
        let out = challenge_reload(Reload::PendingCommit, false).await;
        assert_eq!(out["title"], "Real Storefront Title");
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn describe_warns_for_stuck_reload_even_when_challenge_reached_dcl() {
        let out = challenge_reload(Reload::Stuck, true).await;
        assert_eq!(out["url"], PRODUCT);
        assert_timeout(&out, 450); // The reload budget starts just before the lifecycle wait.
    }

    #[tokio::test]
    async fn dcl_timeout_with_loading_ready_state_emits_warning() {
        let out = run(Mode::Ready("loading")).await;
        assert_eq!(out["navigated"], true);
        assert_eq!(out["url"], SHOP);
        assert_eq!(out["title"], "Submitted");
        assert_timeout(&out, WAIT.as_millis());
    }

    #[tokio::test]
    async fn slow_action_leaves_time_for_dcl_beyond_the_half_second_floor() {
        let (ctx, tab, page, before) = setup(Mode::Ready("loading")).await;
        tokio::time::sleep(Duration::from_millis(600)).await; // Locate and type before submitting.
        navigate(&tab, &page).await;
        let options = AfterOptions { navigation_timeout: Duration::from_secs(1), ..OPTIONS };
        let (out, ()) = tokio::join!(after(&ctx, &page, &before, options), async {
            tokio::time::sleep(Duration::from_millis(650)).await;
            tab.load(2);
        });
        assert_eq!(out["navigated"], true);
        assert!(!out.contains_key("warning"), "{out:?}");
    }

    #[tokio::test]
    async fn no_timeout_warning_without_positive_evidence_of_loading() {
        for mode in [Mode::Ready("complete"), Mode::Ready("interactive"), Mode::Fail, Mode::ErrorPage(Some(503))] {
            let out = run(mode).await;
            assert_eq!(out["navigated"], true);
            assert!(!out.contains_key("warning"), "{out:?}");
            if let Mode::ErrorPage(Some(status)) = mode {
                assert_eq!(out["status"], status);
            }
        }
    }

    #[tokio::test]
    async fn specific_warnings_take_priority_over_dcl_timeout() {
        let out = run(Mode::ProtectedUi).await;
        let warning = out["warning"].as_str().unwrap();
        assert!(warning.contains("Another extension's popup"), "{warning}");
        let lower = warning.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{warning}");
        assert!(!out.contains_key("challenge"));
        let out = run(Mode::ErrorPage(None)).await;
        assert_eq!(out["warning"], format!("The browser could not load {SHOP} (net::ERR_CONNECTION_REFUSED) and shows its error page instead."));
    }

    #[tokio::test]
    async fn describe_reads_the_document_committed_while_auto_answering_beforeunload() {
        for mode in [Mode::StaleOnce, Mode::ProtectedUi] {
            let (ctx, tab, page, before) = setup(mode).await;
            tab.events.send(PageEvent::DialogOpened(Dialog {
                kind: DialogKind::BeforeUnload, message: "Leave?".into(), default_prompt: String::new(), url: "about:blank".into(),
            })).unwrap();
            assert!(page.wait_until(WAIT, WAIT, |p| p.dialog().is_some()).await);
            let options = AfterOptions { detect_challenge: true, ..OPTIONS };
            let (out, ()) = tokio::join!(biased; describe(&ctx, &page, &before, options), async {
                navigate(&tab, &page).await;
                tab.resume.notify_one();
            });
            assert_eq!(out["url"], SHOP);
            assert_eq!(out["dialogs"][0]["handled"], "accepted");
            if matches!(mode, Mode::ProtectedUi) {
                assert!(out["warning"].as_str().unwrap().contains("Another extension's popup"));
                assert!(!out.contains_key("challenge"));
            } else {
                assert_eq!(out["title"], "Submitted");
                assert_eq!(out["status"], 200);
                assert_eq!(out["redirects"], 1);
            }
        }
    }

    #[tokio::test]
    async fn redirect_during_dcl_wait_keeps_metadata_without_inheriting_timeout() {
        let (ctx, tab, page, before) = setup(Mode::Ready("loading")).await;
        navigate(&tab, &page).await;
        let (out, ()) = tokio::join!(biased; after(&ctx, &page, &before, OPTIONS), async {
            tab.start(PRODUCT);
            tab.commit(3, PRODUCT);
        });
        assert_eq!(out["url"], PRODUCT);
        assert_eq!(out["title"], "Submitted");
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn dialog_during_dcl_wait_emits_dialog_without_timeout_warning() {
        let (ctx, tab, page, before) = setup(Mode::Ready("loading")).await;
        navigate(&tab, &page).await;
        let (out, ()) = tokio::join!(after(&ctx, &page, &before, OPTIONS), async {
            tab.events.send(PageEvent::DialogOpened(Dialog {
                kind: DialogKind::Alert, message: "Hold on".into(), default_prompt: String::new(), url: SHOP.into(),
            })).unwrap();
        });
        assert_eq!(out["dialog"]["message"], "Hold on");
        assert_eq!(out["dialog"]["pending"], true);
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn fresh_commit_during_frame_info_does_not_inherit_previous_timeout() {
        let (ctx, tab, page, before) = setup(Mode::PauseFrameInfo).await;
        navigate(&tab, &page).await;
        let (out, ()) = tokio::join!(after(&ctx, &page, &before, OPTIONS), async {
            tab.wait_for_probe().await;
            tab.commit(3, PRODUCT);
            assert!(page.wait_until(WAIT, WAIT, |p| generation(p) == Some(3)).await);
            tab.resume.notify_one();
        });
        assert_eq!(page.main_url(), PRODUCT);
        assert!(!out.contains_key("warning"), "{out:?}");
    }

    #[tokio::test]
    async fn crash_before_describe_sets_crashed_without_timeout_warning() {
        let (ctx, tab, page, before) = setup(Mode::Ready("loading")).await;
        navigate(&tab, &page).await;
        tab.events.send(PageEvent::Closed(CloseReason::Crashed)).unwrap();
        assert!(page.wait_until(WAIT, WAIT, |p| !p.alive()).await);
        let out = after(&ctx, &page, &before, OPTIONS).await;
        assert_eq!(out["crashed"], true);
        assert!(!out.contains_key("warning"));
    }

    #[tokio::test]
    async fn close_or_crash_during_frame_info_suppresses_timeout() {
        for reason in [CloseReason::Closed, CloseReason::Crashed] {
            let (ctx, tab, page, before) = setup(Mode::PauseFrameInfo).await;
            navigate(&tab, &page).await;
            let (out, ()) = tokio::join!(after(&ctx, &page, &before, OPTIONS), async {
                tab.wait_for_probe().await;
                tab.events.send(PageEvent::Closed(reason.clone())).unwrap();
                assert!(page.wait_until(WAIT, WAIT, |p| !p.alive()).await);
                tab.resume.notify_one();
            });
            assert_eq!(out.contains_key("crashed"), reason == CloseReason::Crashed);
            assert!(!out.contains_key("warning"), "{out:?}");
        }
    }

    #[tokio::test]
    async fn swapped_main_frame_already_complete_returns_promptly_without_dcl_event() {
        let (ctx, tab, page, before) = setup(Mode::Ready("complete")).await;
        tab.start(SHOP);
        tab.doc.store(2, Ordering::SeqCst);
        tab.events.send(PageEvent::FrameDetached(FrameId::from("top"))).unwrap();
        tab.events.send(PageEvent::FrameAttached(Frame {
            id: FrameId::from("prerendered"),
            parent: None,
            url: SHOP.into(),
            name: String::new(),
            document: DocumentId(2),
        })).unwrap();
        tab.events.send(PageEvent::Committed {
            frame: FrameId::from("prerendered"),
            document: DocumentId(2),
            navigation: None,
            url: SHOP.into(),
            name: String::new(),
        }).unwrap();
        assert!(page.wait_until(WAIT, WAIT, |p| p.main_frame() == "prerendered").await);
        let started = Instant::now();
        let out = after(&ctx, &page, &before, AfterOptions { navigation_timeout: Duration::from_secs(10), ..OPTIONS }).await;
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert_eq!(out["url"], SHOP);
        assert_eq!(out["navigated"], true);
        assert!(!out.contains_key("pending"), "{out:?}");
        assert!(!out.contains_key("warning"), "{out:?}");
    }

    #[tokio::test]
    async fn read_title_fills_navigation_metadata_only_when_navigated() {
        // (1) First frameInfo in describe fails; fallback read_title populates title, status, and redirects.
        let (ctx, tab, page, before) = setup(Mode::FailOnce).await;
        navigate(&tab, &page).await;
        let mut out = describe(&ctx, &page, &before, OPTIONS).await;
        assert_eq!(out["navigated"], true);
        assert!(!out.contains_key("title"), "{out:?}");
        assert!(!out.contains_key("status"), "{out:?}");
        assert!(!out.contains_key("redirects"), "{out:?}");
        read_title(&page, &mut out).await;
        assert_eq!(out["title"], "Broken");
        assert_eq!(out["status"], 200);
        assert_eq!(out["redirects"], 1);

        // (2) Without navigated: true (read-only open, rescue_goto, no-op history), only title is added.
        for navigated in [None, Some(false)] {
            let mut other = Map::new();
            other.insert("url".into(), json!(SHOP));
            if let Some(flag) = navigated {
                other.insert("navigated".into(), json!(flag));
            }
            read_title(&page, &mut other).await;
            assert_eq!(other["title"], "Broken");
            assert!(!other.contains_key("status"), "{other:?}");
            assert!(!other.contains_key("redirects"), "{other:?}");
        }

        // (3) Client-side redirects combine with server redirects once without double-counting on repeat calls.
        let (ctx, tab, page, before) = setup(Mode::FailOnce).await;
        navigate(&tab, &page).await;
        tab.start(PRODUCT);
        tab.commit(3, PRODUCT);
        assert!(page.wait_until(WAIT, WAIT, |p| generation(p) == Some(3)).await);
        let mut out = describe(&ctx, &page, &before, OPTIONS).await;
        assert_eq!(out["redirects"], 1);
        assert!(!out.contains_key("status"), "{out:?}");
        read_title(&page, &mut out).await;
        assert_eq!(out["title"], "Broken");
        assert_eq!(out["status"], 200);
        assert_eq!(out["redirects"], 2);
        read_title(&page, &mut out).await;
        assert_eq!(out["redirects"], 2);

        // An error page without an HTTP status records a warning, without overwriting an existing one.
        let (_ctx, tab, page, _before) = setup(Mode::ErrorPage(None)).await;
        navigate(&tab, &page).await;
        let mut err_out = Map::new();
        err_out.insert("navigated".into(), json!(true));
        err_out.insert("url".into(), json!(SHOP));
        read_title(&page, &mut err_out).await;
        assert!(!err_out.contains_key("status"), "{err_out:?}");
        assert_eq!(
            err_out["warning"],
            format!("The browser could not load {SHOP} (net::ERR_CONNECTION_REFUSED) and shows its error page instead."),
        );
        let mut kept = Map::new();
        kept.insert("navigated".into(), json!(true));
        kept.insert("warning".into(), json!("existing"));
        read_title(&page, &mut kept).await;
        assert_eq!(kept["warning"], "existing");
    }
}
