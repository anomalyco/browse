//! Navigation and waiting: goto/back/forward/reload with load, domcontentloaded, commit or settle (network quiet
//! and DOM quiet, capped), and wait_for conditions.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use browse_core::protocol_gen::{STORE_HOSTS, WEB_SCHEMES};
use browse_core::{Browser, DriverError, LoadState, NavigationErrorKind, NavigationId, PageEvent};
use serde_json::{Map, Value};

use crate::page::{TabEvent, TabPage, v};
use crate::state::PageTab;
use crate::target::{self, ResolveOptions, Spec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    None,
    Commit,
    DomContentLoaded,
    Load,
    Settle,
}

impl WaitUntil {
    pub fn parse(value: Option<&str>) -> Result<WaitUntil> {
        Ok(match value.unwrap_or("load") {
            "none" => WaitUntil::None,
            "commit" => WaitUntil::Commit,
            "domcontentloaded" | "DOMContentLoaded" => WaitUntil::DomContentLoaded,
            "load" => WaitUntil::Load,
            "settle" | "networkidle" => WaitUntil::Settle,
            other => bail!("waitUntil must be load, domcontentloaded, settle, commit or none; got {other:?}"),
        })
    }
}

impl WaitUntil {
    /// The name users pass (`load`, `domcontentloaded`, …).
    pub fn name(self) -> &'static str {
        match self {
            WaitUntil::None => "none",
            WaitUntil::Commit => "commit",
            WaitUntil::DomContentLoaded => "domcontentloaded",
            WaitUntil::Load => "load",
            WaitUntil::Settle => "settle",
        }
    }
}

impl std::fmt::Display for WaitUntil {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// `example.com` → `https://example.com`, `localhost:3000` / `:3000` → `http://localhost:3000`. Anything with a
/// scheme (`https:`, `mailto:`, `about:`, …) is left alone; only a bare host[:port][/path] gets one. `artifact:` URLs
/// pass only when the browser accepts that scheme.
pub fn normalize_url(url: &str, browser: &dyn Browser) -> Result<String> {
    let url = url.trim();
    if url.is_empty() {
        bail!("navigate needs a url; got an empty string");
    }
    if let Some(port) = url.strip_prefix(':') {
        return Ok(format!("http://localhost:{port}"));
    }
    if let Some((scheme, rest)) = url.split_once(':') {
        let is_scheme = scheme.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
            && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        // `host:8080/path` is a host and port, not a scheme.
        let port = rest.split(['/', '?', '#']).next().unwrap_or("");
        let is_port = !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
        if is_scheme && !is_port {
            let scheme = scheme.to_ascii_lowercase();
            if scheme == "javascript" {
                bail!("navigate can't run javascript: URLs; use eval to run code in the page");
            }
            // Other schemes hand the URL to another app (mailto:, tel:, sms:, intent:, zoommtg:, …), which takes
            // over the tab or the user's desktop.
            let hosted = scheme == "artifact" && browser.accepts_scheme("artifact");
            if !WEB_SCHEMES.contains(&scheme.as_str()) && !hosted {
                bail!("navigate only opens web pages (http, https, about:blank, data:, blob:, file:, view-source:); {scheme}: URLs open another app, so browse doesn't follow them");
            }
            return Ok(url.to_string());
        }
    }
    if url.chars().any(char::is_whitespace) {
        bail!("{url:?} doesn't look like a URL; pass something like https://example.com or example.com/path");
    }
    let host = url.split(['/', '?', '#']).next().unwrap_or("");
    let bare = host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map(|(h, _)| h).unwrap_or(host);
    if bare == "localhost" || bare.ends_with(".localhost") || bare == "127.0.0.1" || bare == "[::1]" || bare.starts_with("192.168.") || bare.starts_with("10.") {
        return Ok(format!("http://{url}"));
    }
    Ok(format!("https://{url}"))
}

fn ready_state_matches(state: &str, target: LoadState) -> bool {
    match target {
        LoadState::Load => state == "complete",
        LoadState::DomContentLoaded => state == "interactive" || state == "complete",
        LoadState::NetworkIdle => false,
    }
}

pub(crate) fn is_protected_ui_error(error: &anyhow::Error) -> bool {
    error.chain().any(|e| matches!(e.downcast_ref::<DriverError>(), Some(DriverError::ProtectedUi { .. })))
}

pub(crate) fn is_detached_or_protected(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.downcast_ref::<DriverError>().is_some_and(DriverError::allows_navigate_rescue))
}

/// Whether `rescue_goto` has positive evidence that the requested navigation produced the observed main document.
/// A `chrome.tabs.update` fallback yields no loader ID (`has_loader == false`), so a matching or unknown prior URL
/// cannot prove a new document committed without an observed main-frame commit event.
fn rescue_verified(
    has_loader: bool,
    loader_committed: bool,
    prior_url: Option<&str>,
    observed_url: &str,
    saw_main_commit: bool,
) -> bool {
    if observed_url.is_empty() {
        return false;
    }
    if has_loader {
        return loader_committed;
    }
    saw_main_commit || prior_url.is_some_and(|prior| !prior.is_empty() && observed_url != prior)
}

/// Whether the latest drained commit document has been applied to the observed main frame.
fn commit_doc_applied(saw_commit_doc: Option<u64>, observed_generation: Option<u64>) -> bool {
    saw_commit_doc.is_some_and(|doc| observed_generation == Some(doc))
}

/// Drains queued driver events for real main-frame commits attributable to a `rescue_goto` navigation, recording the
/// latest matching commit's `DocumentId` so callers only accept it once `TabPage` observes that generation.
/// Synthetic reconciliation commits (`navigation: None`) are ignored; when `expected` is `Some`, only that loader ID
/// counts, and when `expected` is `None`, any real (`navigation: Some(_)`) commit on a known main frame counts.
fn drain_main_commits(
    rx: &mut tokio::sync::broadcast::Receiver<PageEvent>,
    main_frames: &[&str],
    expected: Option<&NavigationId>,
    saw_commit_doc: &mut Option<u64>,
) {
    use tokio::sync::broadcast::error::TryRecvError;
    if main_frames.iter().all(|f| f.is_empty()) {
        return;
    }
    loop {
        match rx.try_recv() {
            Ok(PageEvent::Committed { frame, document, navigation: Some(nav), .. })
                if !frame.as_str().is_empty() && main_frames.contains(&frame.as_str()) =>
            {
                if expected.is_none_or(|id| &nav == id) {
                    *saw_commit_doc = Some(document.0);
                }
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => continue,
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
}

/// Records `pending` (when set) and the standard navigation timeout `warning` into `out`.
/// Pass `observed_url: None` only when no page was observed (such as a `navigate` dispatch timeout); `Some("")`
/// preserves the `"and the tab still shows "` suffix for an attached tab whose main URL is empty.
pub(crate) fn record_nav_timeout(
    out: &mut Map<String, Value>,
    pending: Option<&str>,
    observed_url: Option<&str>,
    wait: WaitUntil,
    timeout: Duration,
) {
    let warning = match pending {
        Some(pending) => {
            out.insert("pending".into(), serde_json::json!(pending));
            match observed_url {
                Some(observed_url) => format!(
                    "The navigation to {pending} did not finish within {} ms; it is still loading, and the tab still shows {observed_url}.",
                    timeout.as_millis()
                ),
                None => format!("The navigation to {pending} did not finish within {} ms; it is still loading.", timeout.as_millis()),
            }
        }
        None => format!("Timed out after {} ms waiting for {wait}; the page may still be loading.", timeout.as_millis()),
    };
    out.insert("warning".into(), serde_json::json!(warning));
}

fn map_navigate_error(url: &str, error: DriverError) -> anyhow::Error {
    match error {
        DriverError::Navigation(nav_err) => match nav_err.kind {
            NavigationErrorKind::Blocked => anyhow!(
                "Navigation to the data: URL failed ({}): browsers block some top-level data: URL navigations. Serve the content from a real URL, or set it with eval (document.body.innerHTML = …)",
                nav_err.detail
            ),
            NavigationErrorKind::Aborted => anyhow!(
                "Navigation to {url} was aborted ({}): the response may be a download (check downloads), or the page cancelled it",
                nav_err.detail
            ),
            NavigationErrorKind::Failed => anyhow!("Navigation to {url} failed: {}", nav_err.detail),
        },
        // Chrome refuses an extension's navigation to the Web Store with a bare "Not allowed"; say why, so it isn't
        // read as a lost connection.
        DriverError::Protocol(message) | DriverError::Unattachable(message) if is_web_store(url) => anyhow!(
            "Navigation to {url} was refused ({message}): browsers don't let extensions open or control the Chrome Web Store, so browse can't use this page. The connection is fine; don't ask the user to reconnect or lend a tab. If the user needs this page, ask them to open it themselves."
        ),
        error => crate::page::driver_error(error),
    }
}

/// Records `url`, `pending`, and `warning` for a completed `rescue_goto` wait; returns `true` when the caller may
/// inspect the verified destination's title.
fn record_rescue_outcome(
    out: &mut Map<String, Value>,
    requested_url: &str,
    observed_url: &str,
    wait: WaitUntil,
    timeout: Duration,
    status: LifecycleWait,
    verified: bool,
) -> bool {
    if !observed_url.is_empty() {
        out.insert("url".into(), serde_json::json!(observed_url));
    }
    match status {
        LifecycleWait::TimedOut => {
            record_nav_timeout(out, (!verified).then_some(requested_url), Some(observed_url), wait, timeout);
            false
        }
        LifecycleWait::Blocked => {
            if !verified {
                out.insert("pending".into(), serde_json::json!(requested_url));
            }
            out.insert(
                "warning".into(),
                serde_json::json!(format!(
                    "Navigation to {requested_url} was sent, but another extension's UI blocked verifying {wait}; inspect the page before repeating it."
                )),
            );
            verified
        }
        LifecycleWait::Ready => {
            if !verified {
                out.insert("pending".into(), serde_json::json!(requested_url));
                out.insert(
                    "warning".into(),
                    serde_json::json!(format!(
                        "Navigation to {requested_url} was sent, but the new page has not been verified yet; inspect the page before repeating it."
                    )),
                );
                false
            } else {
                true
            }
        }
    }
}

/// Navigates an existing tab whose initial `TabPage::attach` failed because the debugger is blocked by foreign
/// extension UI, unattachable, or detached, sending `Page.navigate` directly so the extension's `chrome.tabs.update`
/// fallback can move the tab away. Reattachment, `waitUntil`, and title observation all share `timeout`; if the
/// destination cannot be observed, `pending` and a `warning` are returned instead of the unverified requested URL.
pub(crate) async fn rescue_goto(
    ctx: &browse_core::ToolContext,
    tab: browse_core::TabId,
    url: &str,
    wait: WaitUntil,
    referrer: Option<&str>,
    timeout: Duration,
) -> Result<serde_json::Map<String, Value>> {
    let deadline = Instant::now() + timeout;
    let driver = ctx.browser.tab_driver(tab).await?;
    let prior_url = tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), ctx.browser.tabs())
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|tabs| tabs.into_iter().find(|t| t.tab == tab))
        .map(|t| t.url);
    let mut out = serde_json::Map::new();
    out.insert("tab".into(), serde_json::json!(tab));
    let pre_nav_events = driver.events();
    let navigation = match tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), driver.navigate(url, referrer)).await {
        Ok(Ok(nav)) => nav,
        Ok(Err(error)) => return Err(map_navigate_error(url, error)),
        Err(_) => {
            record_nav_timeout(&mut out, Some(url), None, wait, timeout);
            return Ok(out);
        }
    };
    // Keep the pre-dispatch subscription only when `navigate` returned a loader ID we can match strictly (in case
    // `Page.frameNavigated` raced ahead of the reply). Without one (`chrome.tabs.update` fallback), discard it so
    // reconciliation or in-flight pre-dispatch commits cannot verify the old document.
    let mut nav_events = if navigation.is_some() {
        pre_nav_events
    } else {
        drop(pre_nav_events);
        driver.events()
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    let attached = if remaining.is_zero() {
        Err(None)
    } else {
        match tokio::time::timeout(remaining, async {
            let tab_state = crate::state::tab(ctx, tab).await?;
            tab_state.page(ctx).await
        })
        .await
        {
            Ok(Ok(page)) => Ok(page),
            Ok(Err(error)) => Err(Some(error)),
            Err(_) => Err(None),
        }
    };
    let page = match attached {
        Ok(page) => page,
        Err(Some(error)) => {
            out.insert("pending".into(), serde_json::json!(url));
            out.insert("warning".into(), serde_json::json!(observation_warning(&error)));
            return Ok(out);
        }
        Err(None) => {
            out.insert("pending".into(), serde_json::json!(url));
            out.insert(
                "warning".into(),
                serde_json::json!(format!(
                    "Navigation to {url} was sent, but browse could not reattach to verify it within {} ms; inspect the page before repeating it.",
                    timeout.as_millis()
                )),
            );
            return Ok(out);
        }
    };

    let prior = prior_url.as_deref().filter(|p| !p.is_empty());
    let prior_differs = prior.filter(|p| *p != url);
    let mut saw_commit_doc = None;
    let initial_main = page.main_frame();
    drain_main_commits(&mut nav_events, &[initial_main.as_str()], navigation.as_ref(), &mut saw_commit_doc);

    if navigation.is_none() && wait != WaitUntil::None {
        let mut is_verified = |page: &TabPage| {
            let current = page.main_frame();
            drain_main_commits(&mut nav_events, &[current.as_str(), initial_main.as_str()], None, &mut saw_commit_doc);
            let frame = page.frame(&current);
            let observed_url = frame.as_ref().map_or("", |f| f.url.as_str());
            let commit_applied = commit_doc_applied(saw_commit_doc, frame.as_ref().map(|f| f.generation));
            rescue_verified(false, false, prior, observed_url, commit_applied)
        };
        if !is_verified(&page) {
            if prior_differs.is_some() {
                let moved = page
                    .wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| {
                        is_verified(page) || page.blocking_dialog().is_some()
                    })
                    .await;
                if !moved {
                    let observed_url = page.main_url();
                    record_rescue_outcome(&mut out, url, &observed_url, wait, timeout, LifecycleWait::TimedOut, false);
                    page.release().await;
                    return Ok(out);
                }
            } else {
                // Same-URL or unknown-prior fallback: wait briefly for a main-frame commit (and longer while a
                // navigation is actively reported pending), without stalling the full timeout if it already committed
                // while detached.
                let probe_window = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(1_000));
                page.wait_until(probe_window, Duration::from_millis(50), |page| {
                    is_verified(page) || page.blocking_dialog().is_some()
                })
                .await;
                if !is_verified(&page)
                    && page.pending_navigation().is_some()
                    && page.blocking_dialog().is_none()
                {
                    page.wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| {
                        is_verified(page)
                            || page.pending_navigation().is_none()
                            || page.blocking_dialog().is_some()
                    })
                    .await;
                }
                if !is_verified(&page) {
                    let observed_url = page.main_url();
                    record_rescue_outcome(&mut out, url, &observed_url, wait, timeout, LifecycleWait::Ready, false);
                    page.release().await;
                    return Ok(out);
                }
            }
        }
    }

    let committed_before_attach = navigation.is_some()
        && !is_right_document(&page, navigation.as_ref())
        && commit_doc_applied(saw_commit_doc, page.frame(&initial_main).map(|f| f.generation));
    let wait_nav = if committed_before_attach { None } else { navigation.as_ref() };
    let status = wait_for_state_status(&page, wait, wait_nav, deadline).await;
    let main = page.main_frame();
    drain_main_commits(&mut nav_events, &[main.as_str(), initial_main.as_str()], navigation.as_ref(), &mut saw_commit_doc);
    let main_frame = page.frame(&main);
    let commit_applied = commit_doc_applied(saw_commit_doc, main_frame.as_ref().map(|f| f.generation));
    let loader_committed = navigation.as_ref().is_some_and(|id| {
        main_frame.as_ref().is_some_and(|f| f.navigation.as_ref() == Some(id)) || commit_applied
    });
    let observed_url = main_frame.map_or_else(|| page.main_url(), |f| f.url);
    let verified = rescue_verified(navigation.is_some(), loader_committed, prior, &observed_url, commit_applied);
    if record_rescue_outcome(&mut out, url, &observed_url, wait, timeout, status, verified) {
        let title_left = deadline.saturating_duration_since(Instant::now());
        if !title_left.is_zero() && page.dialog().is_none() && page.pending_navigation().is_none() {
            let _ = tokio::time::timeout(title_left, crate::aftermath::read_title(&page, &mut out)).await;
        }
    }
    page.release().await;
    Ok(out)
}

/// Renders a post-action/post-navigation protected-UI observation failure as a warning without telling
/// the caller to repeat the already-completed action or navigation.
pub(crate) fn observation_warning(error: &anyhow::Error) -> String {
    let detail = browse_core::wire_error::replace_retry_clauses(
        &error.to_string(),
        ", then inspect or snapshot the page before taking another action",
    );
    format!("Could not inspect the page afterward (do not repeat the action or navigation before checking the page): {detail}")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LifecycleWait {
    Ready,
    Blocked,
    TimedOut,
}

/// The main frame holds `navigation`, or the navigation a script redirect committed in its place.
fn is_right_document(page: &TabPage, navigation: Option<&NavigationId>) -> bool {
    let Some(frame) = page.frame(&page.main_frame()) else { return false };
    navigation.map(|id| frame.navigation == Some(page.latest_navigation(id))).unwrap_or(true)
}

/// Polls `page` until `ready` holds, `deadline` expires, or a periodic `frameInfo` probe either satisfies
/// `probe_ready` or reports a foreign extension popup blocking CDP (so 302 redirects and pre-commit detaches
/// exit promptly instead of waiting out the full navigation timeout).
async fn wait_or_probe_protected_ui(
    page: &Arc<TabPage>,
    deadline: Instant,
    ready: impl Fn(&TabPage) -> bool,
    probe_ready: impl Fn(&TabPage, &serde_json::Value) -> bool,
) -> LifecycleWait {
    let mut last_probe = Instant::now();
    loop {
        if page.blocking_dialog().is_some() || ready(page) {
            return LifecycleWait::Ready;
        }
        if last_probe.elapsed() >= Duration::from_millis(400) {
            last_probe = Instant::now();
            let main = page.main_frame();
            match tokio::time::timeout(Duration::from_millis(500), page.call_value(&main, "frameInfo", vec![], false)).await {
                Ok(Ok(info)) if probe_ready(page, &info) => return LifecycleWait::Ready,
                Ok(Err(error)) if is_protected_ui_error(&error) => return LifecycleWait::Blocked,
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return LifecycleWait::TimedOut;
        }
        let mut rx = page.subscribe();
        let _ = tokio::time::timeout(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())), rx.changed()).await;
    }
}

async fn wait_lifecycle_status(
    page: &Arc<TabPage>,
    target: LoadState,
    navigation: Option<&NavigationId>,
    deadline: Instant,
) -> LifecycleWait {
    wait_or_probe_protected_ui(
        page,
        deadline,
        |page| {
            is_right_document(page, navigation)
                && page.frame(&page.main_frame()).is_some_and(|f| f.lifecycle.contains(&target))
        },
        |page, info| {
            is_right_document(page, navigation)
                && ready_state_matches(info["readyState"].as_str().unwrap_or(""), target)
        },
    )
    .await
}

/// Waits for a lifecycle state of the main frame's current document (`navigation` when known), falling back to
/// document.readyState for documents restored from the back/forward cache, which fire no lifecycle events.
pub async fn wait_lifecycle(
    page: &Arc<TabPage>,
    target: LoadState,
    navigation: Option<&NavigationId>,
    deadline: Instant,
) -> bool {
    matches!(wait_lifecycle_status(page, target, navigation, deadline).await, LifecycleWait::Ready)
}

/// After load: the network goes quiet and the DOM stops changing, within a cap.
async fn settle(page: &Arc<TabPage>, deadline: Instant) -> LifecycleWait {
    let cap = deadline.min(Instant::now() + Duration::from_secs(5));
    let main = page.main_frame();
    if matches!(
        wait_or_probe_protected_ui(
            page,
            cap,
            |page| page.lifecycle_has(&main, LoadState::NetworkIdle),
            |_, _| false,
        )
        .await,
        LifecycleWait::Blocked
    ) {
        return LifecycleWait::Blocked;
    }
    if page.dialog().is_none() {
        let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(2));
        if left > Duration::from_millis(50)
            && matches!(
                crate::settle::wait_dom_quiet(page, &main, Duration::from_millis(300), left).await,
                crate::settle::DomQuiet::Blocked
            )
        {
            return LifecycleWait::Blocked;
        }
    }
    LifecycleWait::Ready
}

async fn wait_for_state_status(page: &Arc<TabPage>, wait: WaitUntil, navigation: Option<&NavigationId>, deadline: Instant) -> LifecycleWait {
    match wait {
        WaitUntil::None => LifecycleWait::Ready,
        WaitUntil::Commit => {
            let Some(navigation) = navigation else { return LifecycleWait::Ready };
            let ok = page
                .wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| {
                    is_right_document(page, Some(navigation)) || page.blocking_dialog().is_some()
                })
                .await;
            if ok { LifecycleWait::Ready } else { LifecycleWait::TimedOut }
        }
        WaitUntil::DomContentLoaded => wait_lifecycle_status(page, LoadState::DomContentLoaded, navigation, deadline).await,
        WaitUntil::Load => wait_lifecycle_status(page, LoadState::Load, navigation, deadline).await,
        WaitUntil::Settle => match wait_lifecycle_status(page, LoadState::Load, navigation, deadline).await {
            LifecycleWait::Ready => settle(page, deadline).await,
            other => other,
        },
    }
}

#[derive(Debug, Default)]
pub struct NavResult {
    pub timed_out: bool,
    /// Another extension's UI blocked verifying the requested load state.
    pub blocked: bool,
    /// The URL still loading when the wait ended: the tab still shows the previous document.
    pub pending: Option<String>,
}

impl NavResult {
    fn from_wait(status: LifecycleWait, pending: Option<String>) -> Self {
        match status {
            LifecycleWait::Ready => Self::default(),
            LifecycleWait::TimedOut => Self { timed_out: true, blocked: false, pending },
            LifecycleWait::Blocked => Self { timed_out: false, blocked: true, pending },
        }
    }
}

/// Resolves when a dialog opens that browse won't answer by itself (beforeunload dialogs and an auto policy are
/// answered in the background, so a navigation just continues past them).
async fn blocking_dialog(page: &Arc<TabPage>) {
    let mut rx = page.subscribe();
    while page.blocking_dialog().is_none() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

pub async fn goto(page: &Arc<TabPage>, url: &str, wait: WaitUntil, timeout: Duration, referrer: Option<&str>) -> Result<NavResult> {
    let deadline = Instant::now() + timeout;
    let seq = page.event_seq();
    let result = tokio::select! {
        result = page.driver().navigate(url, referrer) => result,
        _ = tokio::time::sleep_until(deadline.into()) => return Ok(NavResult { timed_out: true, pending: Some(url.to_string()), ..NavResult::default() }),
        _ = blocking_dialog(page) => return Ok(NavResult::default()),
    };
    let navigation = match result {
        Ok(nav) => nav,
        Err(error) => {
            if matches!(error, DriverError::Navigation(ref e) if matches!(e.kind, NavigationErrorKind::Failed)) {
                // Chrome still commits its error page for a failed navigation, a moment after the failure: wait for
                // it, so its commit isn't taken for a navigation (or a redirect) of the next command.
                page.wait_until(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(1_000)), Duration::from_millis(20), |page| {
                    page.events_since(seq).iter().any(|e| matches!(e, TabEvent::Navigated { same_document: false, .. }))
                })
                .await;
            }
            return Err(map_navigate_error(url, error));
        }
    };
    let Some(navigation) = navigation else {
        // A same-document navigation (only the fragment changed): wait for the URL change to be seen.
        page.wait_until(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(1_000)), Duration::from_millis(20), |page| {
            page.events_since(seq).iter().any(|e| matches!(e, TabEvent::Navigated { .. }))
        })
        .await;
        return Ok(NavResult::default());
    };
    let status = wait_for_state_status(page, wait, Some(&navigation), deadline).await;
    let committed = is_right_document(page, Some(&navigation));
    Ok(NavResult::from_wait(status, (!committed).then(|| url.to_string())))
}

/// The Chrome Web Store, which Chrome never lets extensions script or debug (the toolbar notice matches the same URLs).
fn is_web_store(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    let (host, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let host = host.to_ascii_lowercase();
    STORE_HOSTS.iter().any(|entry| match entry.split_once('/') {
        None => host == *entry,
        Some((entry_host, entry_path)) => {
            host == entry_host
                && path
                    .strip_prefix('/')
                    .and_then(|p| p.strip_prefix(entry_path))
                    .is_some_and(|r| r.is_empty() || r.starts_with(['/', '?', '#']))
        }
    })
}

pub async fn history(page: &Arc<TabPage>, delta: i64, wait: WaitUntil, timeout: Duration) -> Result<Option<NavResult>> {
    let deadline = Instant::now() + timeout;
    let seq = page.event_seq();
    let moved = page.guard_dialog(page.driver().traverse_history(delta as i32)).await?;
    if !moved {
        return Ok(None);
    }
    let committed = page
        .wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| {
            page.events_since(seq).iter().any(|e| matches!(e, TabEvent::Navigated { .. })) || page.blocking_dialog().is_some()
        })
        .await;
    if !committed {
        return Ok(Some(NavResult { timed_out: true, pending: page.pending_navigation(), ..NavResult::default() }));
    }
    let same_document = page.events_since(seq).iter().all(|e| !matches!(e, TabEvent::Navigated { same_document: false, .. }));
    let status = if same_document { LifecycleWait::Ready } else { wait_for_state_status(page, wait, None, deadline).await };
    Ok(Some(NavResult::from_wait(status, None)))
}

pub async fn reload(page: &Arc<TabPage>, wait: WaitUntil, timeout: Duration, ignore_cache: bool) -> Result<NavResult> {
    let deadline = Instant::now() + timeout;
    let seq = page.event_seq();
    page.driver().reload(ignore_cache).await.map_err(crate::page::driver_error)?;
    let committed = page
        .wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| {
            page.events_since(seq).iter().any(|e| matches!(e, TabEvent::Navigated { same_document: false, .. })) || page.blocking_dialog().is_some()
        })
        .await;
    if !committed {
        return Ok(NavResult { timed_out: true, pending: page.pending_navigation(), ..NavResult::default() });
    }
    let navigation = page.frame(&page.main_frame()).and_then(|f| f.navigation);
    let status = wait_for_state_status(page, wait, navigation.as_ref(), deadline).await;
    Ok(NavResult::from_wait(status, None))
}

/// Whether a pattern written as `/body/flags` is meant as a regular expression: flags from [dgimsuy] and a body
/// with regex syntax (`\\ ^ $ * + ? ( ) [ ] { } |`). A plain path such as `/docs/us` stays a substring.
fn as_regex(pattern: &str) -> Option<(&str, &str)> {
    if pattern.len() <= 2 || !pattern.starts_with('/') {
        return None;
    }
    let end = pattern.rfind('/').filter(|e| *e > 0)?;
    let (body, flags) = (&pattern[1..end], &pattern[end + 1..]);
    if !flags.chars().all(|c| "dgimsuy".contains(c)) {
        return None;
    }
    body.chars().any(|c| "\\^$*+?()[]{}|".contains(c)).then_some((body, flags))
}

pub fn regex_matches(body: &str, flags: &str, url: &str) -> Result<bool> {
    let prefix = if flags.contains('i') { "(?i)" } else { "" };
    let regex = regex_lite::Regex::new(&format!("{prefix}{body}")).map_err(|e| anyhow!("Invalid url regex /{body}/{flags}: {e}"))?;
    Ok(regex.is_match(url))
}

/// A URL pattern: `/regex/flags` (when the body uses regex syntax, see [as_regex]), a glob with `*` (`**` also
/// crosses `/`), or a substring.
pub fn url_matches(pattern: &str, url: &str) -> Result<bool> {
    if let Some((body, flags)) = as_regex(pattern) {
        return regex_matches(body, flags, url);
    }
    if pattern.contains('*') {
        let mut regex = String::from("^");
        let chars: Vec<char> = pattern.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '*' if chars.get(i + 1) == Some(&'*') => {
                    regex.push_str(".*");
                    i += 1;
                }
                '*' => regex.push_str("[^/]*"),
                c => regex.push_str(&regex_lite::escape(&c.to_string())),
            }
            i += 1;
        }
        regex.push('$');
        let regex = regex_lite::Regex::new(&regex)?;
        // A glob without a scheme matches anywhere after it.
        if regex.is_match(url) {
            return Ok(true);
        }
        if !pattern.contains("://") {
            let without_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
            return Ok(regex.is_match(without_scheme));
        }
        return Ok(false);
    }
    Ok(url.contains(pattern))
}

#[derive(Debug, Default)]
pub struct WaitFor {
    pub text: Option<String>,
    pub text_gone: Option<String>,
    pub url: Option<String>,
    /// A regular expression the URL must match (no slashes or flags; case-sensitive unless it starts with (?i)).
    pub url_regex: Option<String>,
    /// Match text exactly (case and whitespace) instead of Playwright's case-insensitive, whitespace-normalized match.
    pub exact: bool,
    pub spec: Option<Spec>,
    pub state: String,
    pub load: Option<WaitUntil>,
    pub ms: Option<u64>,
}

async fn element_state(page: &Arc<TabPage>, tab_state: &PageTab, spec: &Spec, state: &str) -> Result<bool> {
    let resolved = target::resolve(page, tab_state, spec, ResolveOptions { timeout: Duration::ZERO, act: false }).await;
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(error) => match error.downcast_ref::<target::TargetGone>() {
            Some(target::TargetGone::Missing(_) | target::TargetGone::Stale(_)) => return Ok(matches!(state, "hidden" | "detached")),
            Some(target::TargetGone::DetachedFrame(_)) if matches!(state, "hidden" | "detached") => return Ok(true),
            _ => return Err(error),
        },
    };
    if state == "attached" {
        return Ok(true);
    }
    if state == "detached" {
        return Ok(false);
    }
    let visible = page.call_element(&resolved.element, "checkStates", vec![v(["visible"])], true).await?.as_str() == Some("ok");
    Ok(if state == "hidden" { !visible } else { visible })
}

/// Whether the text is in the page or any of its frames (same- or cross-origin): a document's innerText never includes
/// its iframes, while snapshot shows them. `None` when the main frame could not be read; a child frame that can't be read
/// (detached, mid-navigation) counts as not having the text.
async fn any_frame_has_text(page: &Arc<TabPage>, main: &str, text: &str, exact: bool) -> Option<bool> {
    let has = |frame: String| async move {
        let call = page.call_value(&frame, "hasText", vec![v(text), v(exact)], false);
        tokio::time::timeout(Duration::from_millis(1000), call).await.ok().and_then(Result::ok).map(|v| v.as_bool() == Some(true))
    };
    if has(main.to_string()).await? {
        return Some(true);
    }
    for frame in page.frames() {
        if frame.id != main && has(frame.id).await == Some(true) {
            return Some(true);
        }
    }
    Some(false)
}

/// Waits until every given condition holds. Returns a description of what was waited for.
/// Check the display environment lazily: only a timed-out DOM wait needs it.
pub async fn wait_for(
    page: &Arc<TabPage>,
    tab_state: &PageTab,
    conditions: &WaitFor,
    timeout: Duration,
    wayland_session: fn() -> bool,
) -> Result<String> {
    if let Some(ms) = conditions.ms {
        tokio::time::sleep(Duration::from_millis(ms.min(120_000))).await;
    }
    let deadline = Instant::now() + timeout;
    let mut waiting_for = Vec::new();
    if let Some(load) = conditions.load {
        waiting_for.push(format!("load state {load}"));
        // A navigation in flight: wait for its document rather than the one it is replacing.
        if let Some(pending) = page.pending_navigation() {
            let committed = page
                .wait_until(deadline.saturating_duration_since(Instant::now()), Duration::from_millis(50), |page| page.pending_navigation().is_none() || page.blocking_dialog().is_some())
                .await;
            if !committed {
                bail!("Timed out after {} ms waiting for {load}: the navigation to {pending} has not committed yet", timeout.as_millis());
            }
        }
        let navigation = page.frame(&page.main_frame()).and_then(|f| f.navigation);
        let load = if load == WaitUntil::None { WaitUntil::Commit } else { load };
        match wait_for_state_status(page, load, navigation.as_ref(), deadline).await {
            LifecycleWait::Ready => {}
            LifecycleWait::TimedOut => bail!("Timed out after {} ms waiting for the page to reach {load} (it is at {})", timeout.as_millis(), page.main_url()),
            LifecycleWait::Blocked => bail!("Another extension's UI blocked waiting for the page to reach {load}"),
        }
    }
    if let Some(text) = &conditions.text {
        waiting_for.push(format!("text {text:?}"));
    }
    if let Some(text) = &conditions.text_gone {
        waiting_for.push(format!("text {text:?} to disappear"));
    }
    if let Some(url) = &conditions.url {
        waiting_for.push(format!("url {url:?}"));
    }
    if let Some(regex) = &conditions.url_regex {
        waiting_for.push(format!("url matching /{regex}/"));
    }
    if let Some(spec) = &conditions.spec {
        waiting_for.push(format!("{} to be {}", spec.label(), conditions.state));
    }
    loop {
        page.ensure_no_dialog().await?;
        let mut ok = true;
        let main = page.main_frame();
        if ok
            && let Some(pattern) = &conditions.url {
                ok = url_matches(pattern, &page.main_url())?;
            }
        if ok
            && let Some(regex) = &conditions.url_regex {
                ok = regex_matches(regex, "", &page.main_url())?;
            }
        let url_matched = ok;
        if ok
            && let Some(text) = &conditions.text {
                ok = any_frame_has_text(page, &main, text, conditions.exact).await == Some(true);
            }
        if ok
            && let Some(text) = &conditions.text_gone {
                ok = any_frame_has_text(page, &main, text, conditions.exact).await == Some(false);
            }
        if ok
            && let Some(spec) = &conditions.spec {
                ok = element_state(page, tab_state, spec, &conditions.state).await?;
            }
        if ok {
            return Ok(waiting_for.join(", "));
        }
        if Instant::now() >= deadline {
            let waiting = if waiting_for.is_empty() { "nothing".into() } else { waiting_for.join(", ") };
            let message = format!("Timed out after {} ms waiting for {waiting}", timeout.as_millis());
            if url_matched && wayland_session() {
                // A 500 ms timer can land on the next 1 Hz tick. Allow another second for setup and IPC.
                const FRAME_MS: u64 = 500;
                let budget = Duration::from_millis(FRAME_MS + 2_000);
                let probe = page.call_value(&main, "nextFrame", vec![v(FRAME_MS)], false);
                match tokio::time::timeout(budget, probe).await {
                    Ok(Ok(Value::Bool(false))) => {
                        bail!("{message}. requestAnimationFrame did not fire within {FRAME_MS} ms. {}", crate::WAYLAND_FRAME_HINT);
                    }
                    Ok(Ok(Value::String(state))) if state == "hidden" => {
                        bail!("{message}. The tab was hidden, which can pause animation frames. Bring it to the foreground on a visible workspace and retry.");
                    }
                    // A slow or failed probe alone tells us nothing about frames.
                    _ => {}
                }
            }
            bail!("{message}");
        }
        let mut rx = page.subscribe();
        let _ = tokio::time::timeout(Duration::from_millis(150).min(deadline.saturating_duration_since(Instant::now())), rx.changed()).await;
    }
}

pub fn parse_wait_for(args: &Value) -> Result<WaitFor> {
    let string = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
    let state = string("state").unwrap_or_else(|| "visible".into());
    if !matches!(state.as_str(), "visible" | "hidden" | "attached" | "detached") {
        bail!("state must be visible, hidden, attached or detached");
    }
    let load = match string("load") {
        Some(load) if load == "none" => bail!("load must be load, domcontentloaded, settle or commit; got \"none\""),
        Some(load) => Some(WaitUntil::parse(Some(&load)).map_err(|_| anyhow!("load must be load, domcontentloaded, settle or commit; got {load:?}"))?),
        None => None,
    };
    let url_regex = string("urlRegex");
    if let Some(regex) = &url_regex {
        regex_lite::Regex::new(regex).map_err(|e| anyhow!("Invalid urlRegex {regex:?}: {e}"))?;
    }
    if let Some(url) = string("url")
        && let Some((body, flags)) = as_regex(&url) {
            regex_matches(body, flags, "")?;
        }
    Ok(WaitFor {
        text: string("text"),
        text_gone: string("textGone"),
        url: string("url"),
        url_regex,
        exact: args.get("exact").and_then(Value::as_bool).unwrap_or(false),
        spec: Spec::from_args(args),
        state,
        load,
        ms: args.get("ms").and_then(Value::as_u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
    use browse_core::{ToolContext, testing::SingleTabBrowser};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::broadcast;

    enum FrameReply {
        Stalled,
        Hidden,
        Fired,
        Unsupported,
        Hung,
    }

    struct WaitTab {
        events: broadcast::Sender<CdpEvent>,
        reply: FrameReply,
        probes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Cdp for WaitTab {
        async fn send(&self, method: &str, params: Value, _: Option<&str>) -> Result<Value, CdpError> {
            Ok(match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.test/", "loaderId": "l1" } } }),
                "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
                "Runtime.evaluate" => json!({ "result": { "type": "object", "objectId": "helpers" } }),
                "Runtime.callFunctionOn" => {
                    let function = params["functionDeclaration"].as_str().unwrap();
                    if function.contains("this.hasText(") {
                        return Ok(json!({ "result": { "value": false } }));
                    }
                    assert!(function.contains("this.nextFrame("), "{function}");
                    assert_eq!(params["awaitPromise"], true);
                    assert_eq!(params["arguments"][0]["value"], r#"[{"v":500}]"#);
                    self.probes.fetch_add(1, Ordering::SeqCst);
                    match self.reply {
                        FrameReply::Stalled => {
                            tokio::time::sleep(Duration::from_millis(1_500)).await;
                            json!({ "result": { "value": false } })
                        }
                        FrameReply::Hidden => json!({ "result": { "value": "hidden" } }),
                        FrameReply::Fired => json!({ "result": { "value": true } }),
                        FrameReply::Unsupported => return Err(CdpError::Protocol("unsupported helper".into())),
                        FrameReply::Hung => std::future::pending().await,
                    }
                }
                _ => json!({}),
            })
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    async fn timed_out_wait(args: Value, reply: FrameReply, wayland: fn() -> bool, probes: usize) -> String {
        let cdp = Arc::new(WaitTab { events: broadcast::channel(16).0, reply, probes: AtomicUsize::new(0) });
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(CdpTabDriver::new(cdp.clone()))), file_roots: vec![] };
        let tab = crate::state::tab(&ctx, 1).await.unwrap();
        let page = tab.page(&ctx).await.unwrap();
        let conditions = parse_wait_for(&args).unwrap();
        let error = wait_for(&page, &tab, &conditions, Duration::ZERO, wayland).await.unwrap_err();
        assert_eq!(cdp.probes.load(Ordering::SeqCst), probes);
        error.to_string()
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_distinguishes_stalled_frames_from_background_tabs() {
        let args = json!({ "text": "ready" });
        let error = timed_out_wait(args.clone(), FrameReply::Stalled, || true, 1).await;
        assert!(error.starts_with("Timed out after 0 ms waiting for text \"ready\""));
        assert!(error.contains("requestAnimationFrame"));
        assert!(error.contains(crate::WAYLAND_FRAME_HINT));
        let error = timed_out_wait(args, FrameReply::Hidden, || true, 1).await;
        assert!(error.contains("tab was hidden"));
        assert!(!error.contains("Wayland"));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_preserves_the_timeout_without_evidence_of_stalled_frames() {
        let args = json!({ "text": "ready" });
        let original = "Timed out after 0 ms waiting for text \"ready\"";
        for reply in [FrameReply::Fired, FrameReply::Unsupported, FrameReply::Hung] {
            assert_eq!(timed_out_wait(args.clone(), reply, || true, 1).await, original);
        }
        assert_eq!(timed_out_wait(args, FrameReply::Stalled, || false, 0).await, original);
        let unmatched = json!({ "text": "ready", "url": "/elsewhere" });
        let error = timed_out_wait(unmatched, FrameReply::Stalled, || true, 0).await;
        assert_eq!(error, format!("{original}, url \"/elsewhere\""));
    }

    #[tokio::test]
    async fn urls_normalize() {
        let cdp = Arc::new(WaitTab { events: broadcast::channel(1).0, reply: FrameReply::Fired, probes: AtomicUsize::new(0) });
        let browser = SingleTabBrowser::new(CdpTabDriver::new(cdp));
        let normalize_url = |url: &str| super::normalize_url(url, &browser);
        let n = |url: &str| normalize_url(url).unwrap();
        assert_eq!(n("example.com"), "https://example.com");
        assert_eq!(n(":3000/x"), "http://localhost:3000/x");
        assert_eq!(n("localhost:8080"), "http://localhost:8080");
        assert_eq!(n("example.com:8443/a"), "https://example.com:8443/a");
        assert_eq!(n("https://a.b/c"), "https://a.b/c");
        assert_eq!(n("about:blank"), "about:blank");
        assert_eq!(n("data:text/html,hi"), "data:text/html,hi");
        assert!(normalize_url("mailto:a@b.c").unwrap_err().to_string().contains("another app"));
        assert!(normalize_url("tel:+15551234").is_err());
        assert!(normalize_url("intent://x#Intent;end").is_err());
        assert!(normalize_url("").is_err());
        assert!(normalize_url("  ").is_err());
        assert!(normalize_url("artifact://report/index.html").unwrap_err().to_string().contains("artifact: URLs open another app"));
        assert!(normalize_url("javascript:alert(1)").unwrap_err().to_string().contains("eval"));
    }

    #[test]
    fn web_store_urls() {
        assert!(is_web_store("https://chrome.google.com/webstore/devconsole/"));
        assert!(is_web_store("https://chromewebstore.google.com/detail/x"));
        assert!(is_web_store("https://CHROME.google.com/webstore"));
        assert!(!is_web_store("https://chrome.google.com/webstorefront"));
        assert!(!is_web_store("https://example.com/webstore"));
        assert!(!is_web_store("https://chromewebstore.google.com.example.com/"));
    }

    #[test]
    fn url_patterns() {
        assert!(url_matches("/checkout", "https://shop.example/checkout?x").unwrap());
        assert!(url_matches("**/orders/*", "https://shop.example/orders/12").unwrap());
        assert!(!url_matches("**/orders/*", "https://shop.example/orders/12/items").unwrap());
        assert!(url_matches("/orders\\/\\d+$/", "https://shop.example/orders/12").unwrap());
        assert!(url_matches("/ORDERS\\/\\d+/i", "https://shop.example/orders/12").unwrap());
        // A path is a substring, not /regex/flags.
        assert!(url_matches("/docs/us", "https://a.example/docs/us/x").unwrap());
        assert!(!url_matches("/docs/us", "https://a.example/d").unwrap());
        assert!(url_matches("/ORDERS/i", "https://a.example/ORDERS/i").unwrap());
    }

    #[test]
    fn rescue_gate_accepts_all_detach_and_refusal_variants() {
        use browse_core::CloseReason;
        for err in [
            DriverError::ProtectedUi { message: "popup".into(), interrupted: false },
            DriverError::ProtectedUi { message: "popup".into(), interrupted: true },
            DriverError::Unattachable("Cannot attach to this target.".into()),
            DriverError::Interrupted { message: "Detached while handling command.".into(), reattached: false },
            DriverError::Interrupted { message: "cut off".into(), reattached: true },
            DriverError::Closed(CloseReason::Detached("Debugger is not attached".into())),
        ] {
            let wrapped = crate::page::driver_error(err);
            assert!(is_detached_or_protected(&wrapped), "{wrapped:?}");
        }
        for err in [
            DriverError::Closed(CloseReason::Closed),
            DriverError::Closed(CloseReason::BrowserDisconnected),
            DriverError::Protocol("other".into()),
            DriverError::Refused("allowlist".into()),
        ] {
            let wrapped = crate::page::driver_error(err);
            assert!(!is_detached_or_protected(&wrapped), "{wrapped:?}");
        }
    }

    #[test]
    fn rescue_requires_positive_destination_evidence() {
        let a = "https://a.example/";
        let b = "https://b.example/";
        // Fallback (no loader ID): unknown, empty, or unchanged prior URL is never verified without a commit event.
        assert!(!rescue_verified(false, false, None, a, false));
        assert!(!rescue_verified(false, false, Some(""), a, false));
        assert!(!rescue_verified(false, false, Some(a), a, false));
        assert!(!rescue_verified(false, false, Some(a), "", false));
        assert!(!rescue_verified(false, false, Some(a), "", true));
        // Positive evidence for fallback: URL changed from a known prior URL, or a main-frame commit was observed.
        assert!(rescue_verified(false, false, Some(a), b, false));
        assert!(rescue_verified(false, false, Some(a), a, true));
        assert!(rescue_verified(false, false, None, a, true));
        // Known loader ID: requires that loader to have committed (even if URL differs or another commit occurred).
        assert!(!rescue_verified(true, false, Some(a), b, true));
        assert!(!rescue_verified(true, false, Some(a), a, false));
        assert!(rescue_verified(true, true, Some(a), a, false));
        assert!(!rescue_verified(true, true, Some(a), "", true));
    }

    #[test]
    fn rescue_outcome_marks_unverified_and_blocked_waits() {
        let timeout = Duration::from_secs(5);
        // Protected-UI interruption before a known loader commits stays pending with a warning and skips title read.
        let mut out = serde_json::Map::new();
        let read_title = record_rescue_outcome(&mut out, "https://b.example/", "https://a.example/", WaitUntil::Load, timeout, LifecycleWait::Blocked, false);
        assert!(!read_title);
        assert_eq!(out["pending"], "https://b.example/");
        assert_eq!(out["url"], "https://a.example/");
        assert!(out["warning"].as_str().is_some_and(|w| w.contains("blocked verifying load")));

        // Protected-UI interruption after commit keeps a warning without marking pending, and may read title.
        let mut out = serde_json::Map::new();
        let read_title = record_rescue_outcome(&mut out, "https://b.example/", "https://b.example/", WaitUntil::Load, timeout, LifecycleWait::Blocked, true);
        assert!(read_title);
        assert!(!out.contains_key("pending"));
        assert!(out["warning"].as_str().is_some_and(|w| w.contains("blocked verifying load")));

        // Unverified Ready (e.g. same-URL or unknown-prior fallback, or blocking dialog before commit) is pending.
        let mut out = serde_json::Map::new();
        let read_title = record_rescue_outcome(&mut out, "https://a.example/", "https://a.example/", WaitUntil::Commit, timeout, LifecycleWait::Ready, false);
        assert!(!read_title);
        assert_eq!(out["pending"], "https://a.example/");
        assert!(out["warning"].as_str().is_some_and(|w| w.contains("not been verified yet")));

        // Verified Ready succeeds cleanly with no pending or warning.
        let mut out = serde_json::Map::new();
        let read_title = record_rescue_outcome(&mut out, "https://b.example/", "https://b.example/", WaitUntil::Load, timeout, LifecycleWait::Ready, true);
        assert!(read_title);
        assert_eq!(out["url"], "https://b.example/");
        assert!(!out.contains_key("pending"));
        assert!(!out.contains_key("warning"));
    }

    #[test]
    fn record_nav_timeout_distinguishes_empty_observed_url_from_dispatch_timeout() {
        let timeout = Duration::from_secs(5);
        let mut out = serde_json::Map::new();
        record_nav_timeout(&mut out, Some("https://b.example/"), Some(""), WaitUntil::Load, timeout);
        assert_eq!(out["warning"], "The navigation to https://b.example/ did not finish within 5000 ms; it is still loading, and the tab still shows .");

        let mut out = serde_json::Map::new();
        record_nav_timeout(&mut out, Some("https://b.example/"), None, WaitUntil::Load, timeout);
        assert_eq!(out["warning"], "The navigation to https://b.example/ did not finish within 5000 ms; it is still loading.");
    }

    #[test]
    fn drain_main_commits_ignores_child_frames_and_tracks_expected_loader() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let expected = NavigationId::from("nav-2");
        let _ = tx.send(PageEvent::Committed {
            frame: browse_core::FrameId::from("child"),
            document: browse_core::DocumentId(10),
            navigation: Some(expected.clone()),
            url: "https://a.example/sub".into(),
            name: String::new(),
        });
        let mut saw_commit_doc = None;
        drain_main_commits(&mut rx, &["main"], Some(&expected), &mut saw_commit_doc);
        assert_eq!(saw_commit_doc, None);
        assert!(!commit_doc_applied(saw_commit_doc, None));
        assert!(!commit_doc_applied(saw_commit_doc, Some(10)));

        // Synthetic reconciliation commits (`navigation: None`) never count, even without an expected loader ID.
        let _ = tx.send(PageEvent::Committed {
            frame: browse_core::FrameId::from("main"),
            document: browse_core::DocumentId(12),
            navigation: None,
            url: "https://a.example/".into(),
            name: String::new(),
        });
        drain_main_commits(&mut rx, &["main"], None, &mut saw_commit_doc);
        assert_eq!(saw_commit_doc, None);

        // A different loader ID does not satisfy `expected`.
        let _ = tx.send(PageEvent::Committed {
            frame: browse_core::FrameId::from("main"),
            document: browse_core::DocumentId(13),
            navigation: Some(NavigationId::from("nav-other")),
            url: "https://a.example/".into(),
            name: String::new(),
        });
        drain_main_commits(&mut rx, &["main"], Some(&expected), &mut saw_commit_doc);
        assert_eq!(saw_commit_doc, None);

        let _ = tx.send(PageEvent::Committed {
            frame: browse_core::FrameId::from("main"),
            document: browse_core::DocumentId(11),
            navigation: Some(expected.clone()),
            url: "https://a.example/".into(),
            name: String::new(),
        });
        drain_main_commits(&mut rx, &["main"], Some(&expected), &mut saw_commit_doc);
        assert_eq!(saw_commit_doc, Some(11));

        // Without an expected loader ID, a real commit still records its document ID so it is only accepted once
        // `TabPage` has applied that generation (never while the main frame still shows an older document).
        let _ = tx.send(PageEvent::Committed {
            frame: browse_core::FrameId::from("main"),
            document: browse_core::DocumentId(14),
            navigation: Some(NavigationId::from("nav-fallback")),
            url: "https://b.example/".into(),
            name: String::new(),
        });
        drain_main_commits(&mut rx, &["main"], None, &mut saw_commit_doc);
        assert_eq!(saw_commit_doc, Some(14));
        assert!(!commit_doc_applied(saw_commit_doc, None));
        assert!(!commit_doc_applied(saw_commit_doc, Some(11)));
        assert!(!rescue_verified(false, false, Some("https://a.example/"), "https://a.example/", commit_doc_applied(saw_commit_doc, Some(11))));
        assert!(commit_doc_applied(saw_commit_doc, Some(14)));
        assert!(rescue_verified(false, false, Some("https://a.example/"), "https://a.example/", commit_doc_applied(saw_commit_doc, Some(14))));
    }

    #[derive(Clone, Copy)]
    enum RescueCase {
        SyntheticOnly,
        PreDispatchLoaderWithNoneReturn,
        PreDispatchExpectedLoader,
        PostDispatchLoaderWithNoneReturn,
    }

    struct RescueTab {
        events: broadcast::Sender<CdpEvent>,
        case: RescueCase,
        enables: AtomicUsize,
        trees: AtomicUsize,
    }

    impl RescueTab {
        fn frame_navigated(&self, loader_id: &str) {
            let _ = self.events.send(CdpEvent {
                method: "Page.frameNavigated".into(),
                params: json!({ "frame": { "id": "main", "url": "https://example.test/", "loaderId": loader_id } }),
                session_id: None,
            });
        }
    }

    #[async_trait::async_trait]
    impl Cdp for RescueTab {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.enable" => {
                    let n = self.enables.fetch_add(1, Ordering::SeqCst);
                    if n == 0 && matches!(self.case, RescueCase::SyntheticOnly) {
                        return Err(CdpError::Detached("detached".into()));
                    }
                    Ok(json!({}))
                }
                "Page.getFrameTree" => {
                    let n = self.trees.fetch_add(1, Ordering::SeqCst);
                    if n == 0 && matches!(self.case, RescueCase::SyntheticOnly) {
                        return Err(CdpError::Detached("detached".into()));
                    }
                    if n == 1 && matches!(self.case, RescueCase::SyntheticOnly) {
                        self.frame_navigated("");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.test/", "loaderId": "l1" } } }))
                }
                "Page.navigate" => match self.case {
                    RescueCase::SyntheticOnly => {
                        self.frame_navigated("");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(json!({ "frameId": "main" }))
                    }
                    RescueCase::PreDispatchLoaderWithNoneReturn => {
                        self.frame_navigated("pre");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(json!({ "frameId": "main" }))
                    }
                    RescueCase::PreDispatchExpectedLoader => {
                        self.frame_navigated("expected");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(json!({ "frameId": "main", "loaderId": "expected" }))
                    }
                    RescueCase::PostDispatchLoaderWithNoneReturn => {
                        let tx = self.events.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            let _ = tx.send(CdpEvent {
                                method: "Page.frameNavigated".into(),
                                params: json!({ "frame": { "id": "main", "url": "https://example.test/", "loaderId": "post" } }),
                                session_id: None,
                            });
                        });
                        Ok(json!({ "frameId": "main" }))
                    }
                },
                "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                "Runtime.evaluate" => Ok(json!({ "result": { "type": "object", "objectId": "helpers" } })),
                "Runtime.callFunctionOn" => Ok(json!({ "result": { "value": { "title": "Example", "readyState": "complete" } } })),
                _ => Ok(json!({})),
            }
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    async fn run_rescue(case: RescueCase, timeout: Duration) -> serde_json::Map<String, Value> {
        let cdp = Arc::new(RescueTab {
            events: broadcast::channel(16).0,
            case,
            enables: AtomicUsize::new(0),
            trees: AtomicUsize::new(0),
        });
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(CdpTabDriver::new(cdp))), file_roots: vec![] };
        rescue_goto(&ctx, 1, "https://example.test/", WaitUntil::Commit, None, timeout).await.unwrap()
    }

    #[tokio::test]
    async fn rescue_goto_requires_commit_attributable_to_dispatched_navigation() {
        // (a) Synthetic `Committed { navigation: None }` during `navigate()` and `tab_state.page()` stays unverified.
        let out = run_rescue(RescueCase::SyntheticOnly, Duration::from_millis(300)).await;
        assert_eq!(out.get("pending"), Some(&json!("https://example.test/")), "{out:?}");
        assert!(out.get("warning").and_then(Value::as_str).is_some_and(|w| w.contains("not been verified yet")), "{out:?}");

        // (b) A real commit emitted before `navigate()` returns `None` does not verify the fallback...
        let out = run_rescue(RescueCase::PreDispatchLoaderWithNoneReturn, Duration::from_millis(300)).await;
        assert_eq!(out.get("pending"), Some(&json!("https://example.test/")), "{out:?}");
        assert!(out.get("warning").and_then(Value::as_str).is_some_and(|w| w.contains("not been verified yet")), "{out:?}");

        // ...while a matching `Some("expected")` loader ID emitted before `navigate()` returns DOES verify it.
        let out = run_rescue(RescueCase::PreDispatchExpectedLoader, Duration::from_secs(2)).await;
        assert_eq!(out.get("url"), Some(&json!("https://example.test/")), "{out:?}");
        assert!(!out.contains_key("pending"), "{out:?}");
        assert!(!out.contains_key("warning"), "{out:?}");

        // (c) A real `Committed { navigation: Some("post") }` after `navigate()` returns `None` DOES verify it.
        let out = run_rescue(RescueCase::PostDispatchLoaderWithNoneReturn, Duration::from_secs(2)).await;
        assert_eq!(out.get("url"), Some(&json!("https://example.test/")), "{out:?}");
        assert!(!out.contains_key("pending"), "{out:?}");
        assert!(!out.contains_key("warning"), "{out:?}");
    }
}
