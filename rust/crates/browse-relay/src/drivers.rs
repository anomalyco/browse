//! Browsers the relay drives directly, next to the extension's links: a `BrowserDriver` (WebDriver BiDi for
//! Firefox) registered with `POST /drivers/connect`, its agent tabs (opened, observed, guarded and closed through the
//! driver), and its teardown.

mod frames;

pub(crate) use frames::MainFrameTracker;
use frames::OpenTargetGuard;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use browse_core::{
    BrowserDriver, BrowserEvent, CallOptions, CloseReason, DriverError, Evaluated, GuardedTabDriver, LoadState, PageEvent, Realm, Returns,
    TabDriver, TabOptions, TargetId, WindowPlacement, World,
};
use hyper::StatusCode;
use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot};

use crate::browser::RelayTabPolicy;
use crate::relay::{ChosenId, DirectTab, DriverEntry, Owner, PublishError, Relay, State, Tab, TabInit, TabKey, TabOwner, TabTransport};
use crate::rlog;
use crate::observe::url_allowed;
use crate::tabs::{Release, real_url};

/// How many browsers the relay drives directly at once.
pub const MAX_DRIVERS: usize = 8;
/// How long relay shutdown spends closing a driver's tabs, and then ending its session.
const TEARDOWN_STEP: Duration = Duration::from_millis(700);
/// How often the relay may try to attach the recorded Firefox profiles.
const AUTO_ATTACH_EVERY: Duration = Duration::from_secs(2);

/// Names a caller can use before the driver has registered its browser id.
pub(crate) struct PendingDriver {
    display: String,
    url: Option<String>,
}

impl State {
    fn matches_driver(&self, name: &str, key: &str, pending: &PendingDriver) -> bool {
        if let Some(exact) = self.exact_browser_key(name) {
            return key == exact;
        }
        let lower = name.to_lowercase();
        key == name || self.known.get(key).is_some_and(|k| k.name.to_lowercase() == lower)
            || pending.display.to_lowercase() == lower || crate::relay::browser_slug(&pending.display) == lower
            || (name.starts_with("ws://") && pending.url.as_deref().is_some_and(|u| endpoint(u).is_ok_and(|(normalized, _, _)| normalized == name)))
    }

    pub(crate) fn driver_pending(&self, name: &str) -> bool {
        self.probing.iter().chain(&self.connecting).any(|(key, pending)| self.matches_driver(name, key, pending))
    }
}

/// Keep queued probes visible to other callers and release them even on cancellation.
struct AutoAttach<'a> {
    relay: &'a Relay,
    key: String,
    queued: bool,
}

impl Drop for AutoAttach<'_> {
    fn drop(&mut self) {
        let mut st = self.relay.st();
        st.probing.remove(&self.key);
        if self.queued {
            self.relay.auto_attached.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.key);
        }
        drop(st);
        self.relay.browsers_changed();
    }
}

/// A javascript: URL (Firefox never answers a navigation to one).
pub fn is_javascript(url: &str) -> bool {
    url.trim_start().get(..11).is_some_and(|scheme| scheme.eq_ignore_ascii_case("javascript:"))
}

/// "firefox" -> "Firefox".
fn browser_name(raw: &str) -> String {
    let mut chars = raw.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Browser".into(),
    }
}

fn entry_json(entry: &DriverEntry) -> Value {
    json!({
        "id": entry.id,
        "name": entry.name,
        "version": entry.version,
        "protocol": entry.protocol,
        "transport": entry.transport,
        "endpoint": entry.endpoint,
        "local": entry.local,
        "key": entry.key,
    })
}

fn is_entry(tab: &Tab, entry: &Arc<DriverEntry>) -> bool {
    tab.direct().is_some_and(|d| Arc::ptr_eq(&d.entry, entry))
}

/// Where a directly driven browser puts a new tab: a window of its own, beside a tab the agent named, or wherever the
/// label's tabs and the agent window setting put it (the extension's `newWindow`, `windowOf` and `follow`).
#[derive(Debug, Clone)]
pub enum DirectPlacement {
    Auto,
    NewWindow,
    Beside(TargetId),
}

/// What opening a tab in a direct browser made: where it went (when the browser said, for `tabs`), and a message for
/// the agent (its label's tabs split across windows).
struct DirectOpened {
    target: TargetId,
    window: Option<String>,
    warning: Option<String>,
}

/// Why an explicit window request can't be met: the browser's driver has no window placement.
const DIRECT_NO_WINDOWS: &str = "newWindow and windowOf need window placement, which this directly driven browser doesn't support; open the tab without them.";

/// The reference tab (or its window) went away as the new tab was opening.
const DIRECT_REF_GONE: &str = "The tab named for the window is gone or in a window tabs can't open in";

/// Whether an error says the reference context for a placement vanished right as the tab was opening.
fn placement_gone(error: &DriverError) -> bool {
    match error {
        DriverError::Stale | DriverError::Closed(_) => true,
        DriverError::Protocol(message) | DriverError::Refused(message) => {
            let message = message.to_lowercase();
            message.contains("no such frame") || message.contains("no such window")
        }
        _ => false,
    }
}

/// The refusal or failure an agent sees when a direct browser won't open a tab where it was asked to.
fn window_error(entry: &DriverEntry, error: DriverError) -> anyhow::Error {
    match error {
        DriverError::Unsupported(_) => anyhow!("{DIRECT_NO_WINDOWS}"),
        error => anyhow!("Couldn't open a tab in {}: {error}", entry.name),
    }
}

/// How long a single `open_placed` call may hold `open_lock` in separate-window mode.
const OPEN_WINDOW_TIMEOUT: Duration = Duration::from_secs(15);

/// Each live top-level target's window in a directly driven browser: `None` when the browser errored or didn't answer
/// within 2 s, `Some(map)` when it answered cleanly.
pub(crate) async fn direct_target_windows(entry: &DriverEntry, targets: &[TargetId]) -> Option<HashMap<TargetId, String>> {
    match tokio::time::timeout(Duration::from_secs(2), entry.driver.target_windows(targets)).await {
        Ok(Ok(windows)) => Some(windows),
        _ => None,
    }
}

/// The warning a direct tab gets when its label's tabs are in several windows (the extension's words).
fn split_warning(entry: &DriverEntry, group: &str, windows: &[String]) -> String {
    let list = windows.iter().map(|window| entry.window_id(window).to_string()).collect::<Vec<_>>().join(", ");
    let into = windows.first().map(|window| format!(" window {}", entry.window_id(window))).unwrap_or_default();
    format!("Tabs labelled `{group}` are in several windows ({list}); this one opened in{into}, where the user used one last. If that may be wrong, ask the user which window to use, then open with windowOf set to a tab in it.")
}

impl Relay {
    /// Adds a connected driver: its browser gets an id agents can name, and its events are followed. A relay that is
    /// stopping (or already drives this key) ends the driver's session instead.
    pub async fn register_driver(
        self: &Arc<Self>,
        driver: Arc<dyn BrowserDriver>,
        key: String,
        name: String,
        version: Option<String>,
        endpoint: Option<String>,
        local: bool,
    ) -> anyhow::Result<Arc<DriverEntry>> {
        let events = driver.events();
        let registered = {
            let mut st = self.st();
            if self.is_stopping() {
                Err("the relay is stopping")
            } else if st.drivers.iter().any(|d| d.key == key) {
                Err("that browser is already connected")
            } else if st.drivers.len() >= MAX_DRIVERS {
                Err("browse already drives as many browsers as it can")
            } else {
                let (id, name) = st.identify(&self.paths, &key, &name, false);
                let entry = Arc::new(DriverEntry::new(key.clone(), id, name, version, endpoint, local, driver.clone()));
                st.drivers.push(entry.clone());
                Ok(entry)
            }
        };
        let entry = match registered {
            Ok(entry) => entry,
            Err(reason) => {
                driver.shutdown().await;
                bail!("{reason}");
            }
        };
        self.follow_driver(&entry, events);
        rlog!("driver.connected", browser = entry.id.clone(), protocol = entry.protocol.clone(), local = entry.local);
        self.browsers_changed();
        Ok(entry)
    }

    pub(crate) fn follow_driver(self: &Arc<Self>, entry: &Arc<DriverEntry>, events: broadcast::Receiver<BrowserEvent>) {
        let pump = tokio::spawn(pump(self.clone(), entry.clone(), events));
        *entry.pump.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pump.abort_handle());
    }

    /// Opens an agent tab in a directly driven browser: blank first (so the allowlist sees the first commit and every
    /// redirect), then navigated through the guarded driver.
    pub async fn create_tab_direct(
        self: &Arc<Self>,
        entry: Arc<DriverEntry>,
        url: Option<&str>,
        options: &TabOptions,
        opener: Option<i64>,
        chosen: Option<&str>,
    ) -> anyhow::Result<i64> {
        self.create_tab_direct_placed(entry, url, options, opener, chosen, DirectPlacement::Auto, crate::settings::agent_window_override()).await
    }

    /// `create_tab_direct` with an explicit placement: a window of its own, beside a tab the agent named, or wherever
    /// the label's tabs and the agent window setting put it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_tab_direct_placed(
        self: &Arc<Self>,
        entry: Arc<DriverEntry>,
        url: Option<&str>,
        options: &TabOptions,
        opener: Option<i64>,
        chosen: Option<&str>,
        placement: DirectPlacement,
        override_window: Option<&str>,
    ) -> anyhow::Result<i64> {
        self.create_tab_direct_reserved(entry, url, options, opener, chosen.map(|id| ChosenId::Unreserved(id.to_string())), placement, override_window, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn create_tab_direct_reserved(
        self: &Arc<Self>,
        entry: Arc<DriverEntry>,
        url: Option<&str>,
        options: &TabOptions,
        opener: Option<i64>,
        chosen: Option<ChosenId>,
        placement: DirectPlacement,
        override_window: Option<&str>,
        session: Option<&browse_core::SessionId>,
    ) -> anyhow::Result<i64> {
        let url = url.map(str::trim).filter(|u| !u.is_empty() && *u != "about:blank");
        let mut options = Self::normalize_options(options)?;
        options.browser = None;
        // Window placement is this one tab's request: the tab (and its popups) never keep it.
        options.new_window = false;
        options.window_of = None;
        if let Some(url) = url {
            if let Some(refusal) = crate::guardrails::navigation_guard("Target.createTarget", url, entry.owner, None) {
                bail!(refusal);
            }
            if is_javascript(url) {
                bail!("browse blocked opening a javascript: URL: open the page, then run script with the evaluate tool");
            }
            if let Some(refusal) = self.navigation_refusal(&options, None, "Target.createTarget", url).await {
                bail!(refusal);
            }
        }
        if !entry.connected() {
            bail!("Browser '{}' disconnected.", entry.id);
        }
        let _opening = crate::relay::OpeningInPane::begin(self, entry.owner);
        // Every direct tab opens blank and then loads its URL where the observer sees it.
        options.initial_url = None;
        let opened = self.open_direct_placed(&entry, &options, placement, override_window, session).await?;
        let target = opened.target;
        let mut guard = OpenTargetGuard::new(self, &entry, &target);
        let raw = match entry.driver.attach(&target).await {
            Ok(raw) => raw,
            Err(error) => {
                guard.abandon().await;
                bail!("Couldn't attach to the new tab in {}: {error}", entry.name);
            }
        };
        let (tab, mut frames) = match self.insert_tracked(&entry, &target, raw.clone(), Owner::Relay, options.clone(), opener, chosen, false, session).await {
            Ok(inserted) => inserted,
            Err(error) => {
                guard.abandon().await;
                return Err(error);
            }
        };
        guard.published(tab);
        if let Some(warning) = opened.warning
            && let Some(entry) = self.st().table_of_mut(tab).get_mut(&tab)
        {
            entry.add_warning(warning);
        }
        rlog!(
            "tab.created",
            tabId = tab,
            browser = entry.id.clone(),
            group = options.group.clone(),
            window = opened.window.as_deref().map(|window| entry.window_id(window)),
        );
        let Some(url) = url else {
            guard.keep();
            return Ok(tab);
        };
        if !self.st().table_of(tab).contains_key(&tab) {
            guard.keep();
            bail!("Tab {tab} went away");
        }
        let mut events = raw.events();
        // The URL passed the checks the tab's policy makes (above); the policy itself would refuse a read-only tab's
        // first load, which the opener asked for. Every later navigation goes through the guarded driver.
        let navigated = tokio::time::timeout(Duration::from_secs(30), raw.navigate(url, None)).await;
        let failure = match navigated {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("the browser didn't start loading it within 30 s".into()),
        };
        if let Some(failure) = failure {
            rlog!("create.navigate-failed", tabId = tab, error = failure.clone());
            guard.abandon().await;
            bail!("Opened tab {tab}, but navigating it failed: {failure}");
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(PageEvent::Loaded { frame, state: LoadState::Load, .. }) if frames.is_main(&frame) => break,
                    Ok(PageEvent::Closed(_)) | Err(broadcast::error::RecvError::Closed) => break,
                    Ok(event) => {
                        frames.track(&event);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        })
        .await;
        if let Ok(Ok(frames)) = tokio::time::timeout(Duration::from_secs(5), raw.frames()).await
            && let Some(top) = frames.first()
        {
            if !url_allowed(&options, &top.url) {
                let _ = tokio::time::timeout(Duration::from_secs(10), raw.navigate("about:blank", None)).await;
            } else if let Some(entry) = self.st().table_of_mut(tab).get_mut(&tab) {
                entry.set_url(top.url.clone());
            }
        }
        refresh_title(self, tab).await;
        if let (TabOwner::Pane(pane), Some(session)) = (entry.owner, session) {
            let member = self.st().panes.get(&pane).is_some_and(|pane| pane.members.contains(session));
            if !member {
                guard.abandon().await;
                bail!(crate::relay::IN_APP_UNAVAILABLE);
            }
        }
        guard.keep();
        Ok(tab)
    }

    /// A tab's direct browser and target id, when it is attached and driven directly.
    pub(crate) fn direct_tab_of(&self, tab: i64) -> Option<(Arc<DriverEntry>, String)> {
        let st = self.st();
        let entry = st.table_of(tab).get_open(tab)?;
        let direct = entry.direct()?;
        Some((direct.entry.clone(), entry.target_id().to_string()))
    }

    /// Opens a tab in `entry` at `placement`, with the extension's precedence (`window.ts` open()): an explicit window
    /// first, then the label's tabs, then the agent window setting.
    async fn open_direct_placed(
        self: &Arc<Self>,
        entry: &Arc<DriverEntry>,
        options: &TabOptions,
        placement: DirectPlacement,
        override_window: Option<&str>,
        session: Option<&browse_core::SessionId>,
    ) -> anyhow::Result<DirectOpened> {
        // A cold in-app browser can take longer than a window may; the pane's transport bounds the wait.
        if entry.owner.is_pane() && matches!(placement, DirectPlacement::Auto) {
            let target = self.open_in_pane(entry, options, session).await?;
            return Ok(DirectOpened { target, window: None, warning: None });
        }
        match placement {
            // A window of its own: not the agent window, so the setting stays as it is.
            DirectPlacement::NewWindow => {
                let target = entry.driver.open_placed(None, options, &WindowPlacement::NewWindow).await.map_err(|error| window_error(entry, error))?;
                Ok(DirectOpened { target, window: None, warning: None })
            }
            // Beside the tab the agent named: its window, exactly.
            DirectPlacement::Beside(reference) => {
                let opened = entry.driver.open_placed(None, options, &WindowPlacement::Beside(reference)).await;
                let target = opened.map_err(|error| if placement_gone(&error) { anyhow!("{DIRECT_REF_GONE}") } else { window_error(entry, error) })?;
                Ok(DirectOpened { target, window: None, warning: None })
            }
            DirectPlacement::Auto => match override_window {
                Some("separate") => self.open_direct_separate(entry, options).await,
                // The setting fixes placement, so the label doesn't move the tab: the browser's own window.
                Some("current") => {
                    let target = entry.driver.open(None, options).await.map_err(|error| anyhow!("Couldn't open a tab in {}: {error}", entry.name))?;
                    Ok(DirectOpened { target, window: None, warning: None })
                }
                _ => self.open_direct_followed(entry, options).await,
            },
        }
    }

    /// The "separate" setting: agent tabs in one window of their own, made once and made again when the user closes it.
    /// `open_lock` is held from choosing the window to recording it, so two tabs opened at once don't make two windows.
    async fn open_direct_separate(self: &Arc<Self>, entry: &Arc<DriverEntry>, options: &TabOptions) -> anyhow::Result<DirectOpened> {
        let _guard = entry.open_lock.lock().await;
        if let Some(window) = entry.agent_window() {
            // Only remake the separate window when the browser actually answered and confirmed it's gone: a slow or
            // failed getTree must not orphan the existing agent window by opening another one.
            let Some(live) = direct_target_windows(entry, &[]).await else {
                let target = tokio::time::timeout(OPEN_WINDOW_TIMEOUT, entry.driver.open(None, options))
                    .await
                    .map_err(|_| anyhow!("Opening a tab in {} timed out", entry.name))?
                    .map_err(|error| anyhow!("Couldn't open a tab in {}: {error}", entry.name))?;
                return Ok(DirectOpened { target, window: None, warning: None });
            };
            let registered = |target: &TargetId| {
                self.st().tabs.open_values().any(|tab| is_entry(tab, entry) && tab.target_id() == target.as_str())
            };
            let reference = live
                .iter()
                .filter(|(_, client)| **client == window)
                .map(|(target, _)| (*target).clone())
                .find(|target| registered(target))
                .or_else(|| live.iter().find(|(_, client)| **client == window).map(|(target, _)| (*target).clone()));
            if let Some(reference) = reference {
                let opened = tokio::time::timeout(OPEN_WINDOW_TIMEOUT, entry.driver.open_placed(None, options, &WindowPlacement::Beside(reference)))
                    .await
                    .map_err(|_| anyhow!("Opening a tab in {} timed out", entry.name))?;
                match opened {
                    Ok(target) => return Ok(DirectOpened { target, window: Some(window), warning: None }),
                    Err(DriverError::Unsupported(_)) => {}
                    // The agent window's last tab went away as we opened: make the window again, below.
                    Err(error) if placement_gone(&error) => {}
                    Err(error) => bail!("Couldn't open a tab in {}: {error}", entry.name),
                }
            }
        }
        let created = tokio::time::timeout(OPEN_WINDOW_TIMEOUT, entry.driver.open_placed(None, options, &WindowPlacement::NewWindow))
            .await
            .map_err(|_| anyhow!("Opening a window in {} timed out", entry.name))?;
        let target = match created {
            Ok(target) => target,
            Err(DriverError::Unsupported(_)) => {
                // No window placement in this driver: the tab goes wherever the browser puts it.
                entry.set_agent_window(None);
                let target = entry.driver.open(None, options).await.map_err(|error| anyhow!("Couldn't open a tab in {}: {error}", entry.name))?;
                return Ok(DirectOpened { target, window: None, warning: None });
            }
            Err(error) => bail!("Couldn't open a tab in {}: {error}", entry.name),
        };
        let mut window = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if let Some(found) = direct_target_windows(entry, std::slice::from_ref(&target)).await.and_then(|mut map| map.remove(&target)) {
                window = Some(found);
                break;
            }
        }
        entry.set_agent_window(window.clone());
        Ok(DirectOpened { target, window, warning: None })
    }

    /// No explicit placement and no window override: a labelled tab goes beside where its label's tabs are (the one
    /// used last), and the rest go in the browser's own window.
    async fn open_direct_followed(self: &Arc<Self>, entry: &Arc<DriverEntry>, options: &TabOptions) -> anyhow::Result<DirectOpened> {
        let labelled: Vec<(TargetId, Instant)> = match options.group.as_deref() {
            Some(group) => {
                let mut tabs: Vec<(TargetId, Instant)> = {
                    let st = self.st();
                    st.tabs
                        .open_values()
                        .filter(|tab| tab.options.group.as_deref() == Some(group) && is_entry(tab, entry))
                        .map(|tab| (TargetId::from(tab.target_id()), tab.last_used))
                        .collect()
                };
                tabs.sort_by_key(|a| std::cmp::Reverse(a.1));
                tabs
            }
            None => Vec::new(),
        };
        if !labelled.is_empty() {
            let targets: Vec<TargetId> = labelled.iter().map(|(target, _)| (*target).clone()).collect();
            let windows = direct_target_windows(entry, &targets).await.unwrap_or_default();
            let live: Vec<(&TargetId, &String)> =
                labelled.iter().filter_map(|(target, _)| windows.get(target).map(|window| (target, window))).collect();
            if let Some((best, best_window)) = live.first().copied() {
                let mut distinct: Vec<String> = Vec::new();
                for (_, window) in &live {
                    if !distinct.iter().any(|seen| seen == *window) {
                        distinct.push((*window).clone());
                    }
                }
                let warning = (distinct.len() > 1).then(|| split_warning(entry, options.group.as_deref().unwrap_or_default(), &distinct));
                match entry.driver.open_placed(None, options, &WindowPlacement::Beside((*best).clone())).await {
                    Ok(target) => return Ok(DirectOpened { target, window: Some((*best_window).clone()), warning }),
                    // The browser can't place windows, or the tab it should sit beside went away: open where it can.
                    Err(DriverError::Unsupported(_)) => {}
                    Err(error) if placement_gone(&error) => {}
                    Err(error) => bail!("Couldn't open a tab in {}: {error}", entry.name),
                }
            }
        }
        let target = entry.driver.open(None, options).await.map_err(|error| anyhow!("Couldn't open a tab in {}: {error}", entry.name))?;
        Ok(DirectOpened { target, window: None, warning: None })
    }

    /// A new direct tab failed: close it in the browser and forget it.
    pub(crate) async fn abandon_direct_tab(self: &Arc<Self>, tab: i64) {
        if self.close_or_release_why(tab, "attach-failed").await.is_err() {
            self.remove_tab(tab, Release { gone: true, ..Release::default() }, "attach-failed");
        }
    }

    /// Registers an attached direct tab owned by the relay.
    #[allow(clippy::too_many_arguments)]
    async fn insert_direct_tab(
        self: &Arc<Self>,
        entry: &Arc<DriverEntry>,
        target: &TargetId,
        raw: Arc<dyn TabDriver>,
        options: TabOptions,
        opener: Option<i64>,
        chosen: Option<ChosenId>,
        fresh_popup: bool,
    ) -> anyhow::Result<i64> {
        self.insert_direct_tab_with_owner(entry, target, raw, Owner::Relay, options, opener, chosen, fresh_popup).await
    }

    /// Registers an attached direct tab with explicit `owner` (`Relay` or user-lent `User`) and starts
    /// following its page events (subscribed before anything else, so no commit is missed).
    #[allow(clippy::too_many_arguments)]
    async fn insert_direct_tab_with_owner(
        self: &Arc<Self>, entry: &Arc<DriverEntry>, target: &TargetId, raw: Arc<dyn TabDriver>, owner: Owner,
        options: TabOptions, opener: Option<i64>, chosen: Option<ChosenId>, fresh_popup: bool,
    ) -> anyhow::Result<i64> {
        Ok(self.insert_tracked(entry, target, raw, owner, options, opener, chosen, fresh_popup, None).await?.0)
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_tracked(
        self: &Arc<Self>,
        entry: &Arc<DriverEntry>,
        target: &TargetId,
        raw: Arc<dyn TabDriver>,
        owner: Owner,
        options: TabOptions,
        opener: Option<i64>,
        chosen: Option<ChosenId>,
        fresh_popup: bool,
        session: Option<&browse_core::SessionId>,
    ) -> anyhow::Result<(i64, MainFrameTracker)> {
        let events = raw.events();
        let frames = frames::first_frames(entry, &*raw).await?;
        let main = frames.first().map(|f| f.id.to_string()).unwrap_or_else(|| target.to_string());
        let url = frames.first().map(|f| f.url.clone()).unwrap_or_default();
        let tab = {
            let mut st = self.st();
            let tab = st.alloc_tab_for(entry, target, session)?;
            let attachment_epoch = st.next_epoch();
            let policy = Arc::new(RelayTabPolicy { relay: self.clone(), tab });
            let guarded: Arc<dyn TabDriver> = GuardedTabDriver::new(raw.clone(), policy);
            let claimed_id = chosen.as_ref().and_then(ChosenId::reserved_id).map(str::to_string);
            let key = TabKey { id: tab, link_key: entry.key.clone(), target_id: target.to_string(), chosen };
            let ended = match st.table_for_mut(entry.owner).publish_reserved(key, TabInit {
                url,
                title: String::new(),
                owner,
                options,
                opener,
                state: Arc::default(),
                busy_keys: HashSet::new(),
                warnings: Vec::new(),
                created_at: browse_core::time::now_iso(),
                attachment_epoch,
                nav_seq: 0,
                main_frame: Some(main.clone()),
                last_used: Instant::now(),
                last_used_at: browse_core::time::now_iso(),
                fresh_popup,
                driver: Some(guarded),
                transport: TabTransport::Direct(DirectTab { entry: entry.clone(), raw_driver: raw, observer: None }),
            }) {
                Ok(ended) => ended,
                Err(PublishError::ChosenLost) => {
                    st.release_direct_tab_id(tab);
                    return Err(crate::relay::chosen_lost_error(claimed_id.as_deref().unwrap_or_default()));
                }
                Err(PublishError::Tombstoned) => Vec::new(),
            };
            for mut handoff in ended {
                if let Some(done) = handoff.done.take() {
                    let _ = done.send("closed");
                }
            }
            tab
        };
        let tracker = || MainFrameTracker::new(&main, &frames);
        let observer = tokio::spawn(observe(self.clone(), tab, tracker(), events));
        match self.st().table_of_mut(tab).get_mut(&tab).and_then(Tab::direct_mut) {
            Some(direct) => direct.observer = Some(observer.abort_handle()),
            None => observer.abort(),
        }
        rlog!("target.attached", tabId = tab, owner = owner.name(), browser = entry.id.clone());
        Ok((tab, tracker()))
    }

    /// A direct tab's page went away (closed, crashed, or its browser disconnected).
    fn direct_tab_closed(self: &Arc<Self>, tab: i64, reason: &CloseReason) {
        if *reason == CloseReason::Crashed {
            {
                let mut st = self.st();
                if !st.table_of(tab).contains_key(&tab) {
                    return;
                }
                if let Some(mut handoff) = st.table_of_mut(tab).mark_crashed(tab)
                    && let Some(done) = handoff.done.take()
                {
                    let _ = done.send("closed");
                }
            }
            rlog!("tab.crashed", tabId = tab);
            return;
        }
        if !self.st().table_of(tab).is_open(tab) {
            return;
        }
        let why = if *reason == CloseReason::BrowserDisconnected { "browser-disconnected" } else { "tab-closed" };
        self.remove_tab(tab, Release { gone: true, ..Release::default() }, why);
    }

    /// A popup an agent tab's page opened in a direct browser is an agent tab too, with the opener's options. Its
    /// current URL is checked at once: a commit before it was registered never reached its observer.
    /// Adopts a tab the user explicitly lent from a direct browser (e.g. Firefox WebExtension popup):
    /// owned by `Owner::User`, so `tabs.close` / idle cleanup releases it without closing the user's tab.
    fn adopt_direct_lent(self: &Arc<Self>, entry: &Arc<DriverEntry>, target: TargetId) {
        {
            let st = self.st();
            if st.table_for(entry.owner).values().any(|t| is_entry(t, entry) && t.target_id() == target.as_str()) || !entry.begin_adopt(target.as_str()) {
                return;
            }
        }
        let relay = self.clone();
        let entry = entry.clone();
        tokio::spawn(async move {
            let raw = match entry.driver.attach(&target).await {
                Ok(raw) => raw,
                Err(error) => {
                    entry.end_adopt(target.as_str());
                    rlog!("tab.lent.error", browser = entry.id.clone(), error = error.to_string());
                    return;
                }
            };
            let inserted = relay
                .insert_direct_tab_with_owner(&entry, &target, raw, Owner::User, TabOptions::default(), None, None, false)
                .await;
            entry.end_adopt(target.as_str());
            let Ok(tab) = inserted else {
                return;
            };
            rlog!("tab.lent", tabId = tab, browser = entry.id.clone());
        });
    }

    fn adopt_direct_popup(self: &Arc<Self>, entry: &Arc<DriverEntry>, target: TargetId, opener: TargetId) {
        let (opener_tab, options) = {
            let st = self.st();
            // Already registered, or announced again while it's being attached to (Firefox does that for a popup
            // without an opener): it's the same tab, so it isn't adopted twice.
            if st.table_for(entry.owner).values().any(|t| is_entry(t, entry) && t.target_id() == target.as_str()) || entry.adopting_has(target.as_str()) {
                return;
            }
            let Some(opener) = st.table_for(entry.owner).open_values().find(|t| is_entry(t, entry) && t.target_id() == opener.as_str()) else {
                drop(st);
                let entry = entry.clone();
                tokio::spawn(async move {
                    let _ = entry.driver.release(&target).await;
                });
                return;
            };
            // Match Chrome extension rule: a lent tab's popups are only adopted while an agent is actively working in it.
            if opener.owner == Owner::User && !st.tab_busy(opener.id()) {
                drop(st);
                let entry = entry.clone();
                tokio::spawn(async move {
                    let _ = entry.driver.release(&target).await;
                });
                return;
            }
            entry.begin_adopt(target.as_str());
            (opener.id(), opener.options.clone())
        };
        let relay = self.clone();
        let entry = entry.clone();
        tokio::spawn(async move {
            let raw = match entry.driver.attach(&target).await {
                Ok(raw) => raw,
                Err(error) => {
                    entry.end_adopt(target.as_str());
                    rlog!("tab.opened.error", openerTabId = opener_tab, error = error.to_string());
                    let _ = entry.driver.release(&target).await;
                    return;
                }
            };
            let inserted = relay.insert_direct_tab(&entry, &target, raw.clone(), options.clone(), Some(opener_tab), None, true).await;
            entry.end_adopt(target.as_str());
            let Ok(tab) = inserted else {
                let _ = entry.driver.release(&target).await;
                return;
            };
            rlog!("tab.opened", tabId = tab, openerTabId = opener_tab, group = options.group.clone());
            match tokio::time::timeout(Duration::from_secs(5), raw.frames()).await {
                Ok(Ok(frames)) => {
                    let current = frames.first().map(|f| f.url.clone()).unwrap_or_default();
                    let fresh = {
                        let mut st = relay.st();
                        let closing = st.table_of(tab).is_closing(tab);
                        let Some(popup) = st.table_of_mut(tab).get_mut(&tab) else { return };
                        if real_url(&current) {
                            popup.set_url(current.clone());
                        }
                        popup.fresh_popup && !closing
                    };
                    if fresh && real_url(&current) {
                        relay.check_committed_url(tab, &current);
                    }
                }
                _ => {
                    if relay.enforced(tab).is_some() {
                        relay.close_unverified_popup(tab, "its URL couldn't be read");
                    }
                }
            }
        });
    }

    /// Events were missed: drop the tabs whose page is gone.
    async fn probe_direct_tabs(self: &Arc<Self>, entry: &Arc<DriverEntry>) {
        let tabs: Vec<(i64, Arc<dyn TabDriver>)> = self
            .st()
            .table_for(entry.owner)
            .values()
            .filter_map(|t| t.direct().filter(|d| Arc::ptr_eq(&d.entry, entry)).map(|d| (t.id(), d.raw_driver.clone())))
            .collect();
        for (tab, raw) in tabs {
            if let Ok(Err(DriverError::Closed(_) | DriverError::Stale)) = tokio::time::timeout(Duration::from_secs(2), raw.frames()).await {
                self.direct_tab_closed(tab, &CloseReason::Closed);
            }
        }
    }

    /// A driver's browser went away: its tabs go (they can't come back: a new session has new contexts), and so does
    /// the driver.
    pub(crate) fn driver_gone(self: &Arc<Self>, entry: &Arc<DriverEntry>, reason: &str) {
        if let TabOwner::Pane(pane) = entry.owner {
            self.revoke_pane(pane, false);
            return;
        }
        entry.disconnect();
        let (tabs, removed) = {
            let mut st = self.st();
            let tabs: Vec<i64> = st.table_for(entry.owner).values().filter(|t| is_entry(t, entry)).map(Tab::id).collect();
            let before = st.drivers.len();
            st.drivers.retain(|d| !Arc::ptr_eq(d, entry));
            let removed = st.drivers.len() != before;
            if removed {
                let now = Instant::now();
                st.last_disconnected.insert(entry.key.clone(), now);
                if let Some(endpoint) = &entry.endpoint {
                    st.last_disconnected.insert(endpoint.clone(), now);
                }
            }
            (tabs, removed)
        };
        for tab in tabs {
            self.remove_tab(tab, Release { gone: true, ..Release::default() }, reason);
        }
        if removed {
            rlog!("driver.disconnected", browser = entry.id.clone(), reason = reason);
            self.browsers_changed();
        }
    }

    /// Lets a direct browser go (`POST /drivers/disconnect`): calls in its tabs stop, its agent tabs close
    /// (lent tabs release without closing), its session ends (or, with `quit`, the browser quits, tabs and all).
    pub async fn disconnect_driver(self: &Arc<Self>, entry: &Arc<DriverEntry>, quit: bool) {
        self.disconnect_driver_inner(entry, quit, true).await;
    }

    /// Variant called from `ffext::*` while the per-profile lock is already held and the entry's bound
    /// WebSocket has already been closed with its specific close code (4001/4006).
    pub(crate) async fn disconnect_driver_after_ffext_close(self: &Arc<Self>, entry: &Arc<DriverEntry>, quit: bool) {
        self.disconnect_driver_inner(entry, quit, false).await;
    }

    async fn disconnect_driver_inner(self: &Arc<Self>, entry: &Arc<DriverEntry>, quit: bool, close_ffext_user: bool) {
        entry.disconnect();
        let tabs: HashSet<i64> = self.st().tabs.values().filter(|t| is_entry(t, entry)).map(Tab::id).collect();
        self.stop_calls_where(&format!("{} was disconnected from browse while this ran, so it was stopped.", entry.name), |call| call.tabs.iter().any(|tab| tabs.contains(tab)));
        if quit {
            // BiDi can spend 5s on browser.close, then 2s each on unsubscribe and session.end.
            let timeout = Duration::from_secs(10);
            if let Err(error) = tokio::time::timeout(timeout, entry.driver.quit()).await.unwrap_or(Err(DriverError::Timeout(timeout))) {
                rlog!("driver.quit_failed", browser = entry.id.clone(), error = error.to_string());
                let _ = tokio::time::timeout(Duration::from_secs(3), entry.driver.shutdown()).await;
            }
        } else {
            let closes = tabs.iter().map(|tab| self.close_or_release_why(*tab, "driver-disconnected"));
            let _ = tokio::time::timeout(Duration::from_secs(5), futures_util::future::join_all(closes)).await;
            if close_ffext_user && entry.protocol == "firefox-webext" {
                crate::ffext::close_for_user_disconnect(self, entry).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(3), entry.driver.shutdown()).await;
        }
        self.driver_gone(entry, "driver-disconnected");
    }

    /// Connects the Firefox profiles `browse firefox` recorded (`<data>/firefox.json`) that listen for WebDriver BiDi,
    /// and OPENCODE_BROWSER_BIDI_URL, unless connected already. At most every 2 s per profile. It never scans profiles nobody
    /// recorded (another tool's session isn't browse's to take), and never launches or quits a browser.
    pub async fn auto_attach_firefox(self: &Arc<Self>) {
        self.auto_attach_firefox_for(None).await;
    }

    /// Match a named request before probing ports or taking a profile's single BiDi session.
    pub(crate) async fn auto_attach_firefox_for(self: &Arc<Self>, name: Option<&str>) {
        let extension = |key: &str| !key.starts_with("driver:") || crate::ffext::profile_key(key).is_some();
        if self.is_stopping() || name.is_some_and(|n| self.st().exact_browser_key(n).is_some_and(extension)) {
            return;
        }
        let mut bodies = Vec::new();
        if let Ok(raw) = std::env::var("OPENCODE_BROWSER_BIDI_URL")
            && let Ok((url, host, port)) = endpoint(&raw)
        {
            let key = format!("driver:bidi:{host}:{port}");
            if let Some(probe) = self.claim_auto_attach(name, &key, "Firefox", Some(&url)) {
                bodies.push((probe, None, json!({ "protocol": "webdriver-bidi", "url": url })));
            }
        }
        for record in crate::firefox::read_recorded(&self.paths) {
            let key = record.driver_key();
            let display = record.display_name();
            let candidate = if record.profile.as_os_str().is_empty() {
                record.endpoint
            } else {
                crate::firefox::profile_endpoint(&record.profile)
            };
            let Some(mut probe) = self.claim_auto_attach(name, &key, &display, candidate.as_deref()) else { continue };
            let url = if record.profile.as_os_str().is_empty() {
                candidate.filter(|u| crate::firefox::live_endpoint(u))
            } else if let crate::firefox::ProfileState::Listening { url, .. } = crate::firefox::state(&record.profile) {
                Some(url)
            } else {
                None
            };
            if let Some(url) = url {
                bodies.push((probe, Some(key.clone()), json!({ "protocol": "webdriver-bidi", "url": url, "key": key, "name": display })));
            } else {
                // A completed offline check still counts toward the per-profile throttle.
                probe.queued = false;
            }
        }
        for (mut probe, key, body) in bodies {
            probe.queued = false;
            let (status, value) = connect(self, &body).await;
            drop(probe);
            let busy = status == StatusCode::CONFLICT && value["code"] == "driver-session-busy";
            if let Some(key) = key {
                let mut held = self.firefox_busy.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                held.retain(|k| *k != key);
                if busy {
                    held.push(key);
                }
            }
            if status != StatusCode::OK {
                rlog!("driver.auto_attach_failed", status = status.as_u16(), code = value["code"].as_str().unwrap_or("").to_string());
            }
        }
    }

    /// Throttle each profile separately so a request for one browser cannot delay another.
    fn claim_auto_attach(&self, name: Option<&str>, key: &str, display: &str, url: Option<&str>) -> Option<AutoAttach<'_>> {
        let pending = PendingDriver { display: display.to_owned(), url: url.map(str::to_owned) };
        let mut st = self.st();
        if name.is_some_and(|n| !st.matches_driver(n, key, &pending)) {
            return None;
        }
        if st.probing.contains_key(key) || st.connecting.contains_key(key) || st.drivers.iter().any(|d| d.key == key && d.connected()) {
            return None;
        }
        let mut last = self.auto_attached.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        last.retain(|_, at| at.elapsed() < AUTO_ATTACH_EVERY);
        if last.contains_key(key) {
            return None;
        }
        last.insert(key.to_owned(), Instant::now());
        st.probing.insert(key.to_owned(), pending);
        Some(AutoAttach { relay: self, key: key.to_owned(), queued: true })
    }

    /// Spawns `auto_attach_firefox` when a runtime is there to run it.
    pub(crate) fn auto_attach_soon(self: &Arc<Self>) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let relay = self.clone();
            runtime.spawn(async move { relay.auto_attach_firefox().await });
        }
    }

    /// Relay shutdown: every driver's agent tabs close and its session ends, all at once and briefly, so the shutdown's
    /// final registry write still happens well before the watchdog would end the process.
    pub(crate) async fn shutdown_drivers(self: &Arc<Self>) {
        let drivers: Vec<Arc<DriverEntry>> = self.st().drivers.clone();
        let each = drivers.iter().map(|entry| async move {
            entry.disconnect();
            let tabs: Vec<i64> = self.st().tabs.values().filter(|t| is_entry(t, entry)).map(Tab::id).collect();
            let closes = tabs.iter().map(|tab| self.close_or_release_why(*tab, "driver-disconnected"));
            let _ = tokio::time::timeout(TEARDOWN_STEP, futures_util::future::join_all(closes)).await;
            let _ = tokio::time::timeout(TEARDOWN_STEP, entry.driver.shutdown()).await;
            self.driver_gone(entry, "driver-disconnected");
        });
        tokio::join!(futures_util::future::join_all(each), self.shutdown_panes(TEARDOWN_STEP));
    }
}

/// Follows a direct tab's main-frame navigation for the allowlist, its URL, and its going away.
async fn observe(relay: Arc<Relay>, tab: i64, mut main: MainFrameTracker, mut events: broadcast::Receiver<PageEvent>) {
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                resync(&relay, tab, &mut main).await;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => {
                relay.direct_tab_closed(tab, &CloseReason::BrowserDisconnected);
                return;
            }
        };
        let committed = main.track(&event);
        match event {
            PageEvent::NavigationStarted { frame, url, .. } if main.is_main(&frame) => {
                if (url.starts_with("http:") || url.starts_with("https:"))
                    && let Some((rules, _)) = relay.enforced(tab)
                    && let crate::domain::UrlDecision::Refused(reason) = crate::domain::check_url(&url, &rules, false)
                {
                    relay.allowlist_violation(tab, &url, &reason);
                }
            }
            PageEvent::Committed { frame, url, .. } if committed => {
                match relay.st().table_of_mut(tab).get_mut(&tab) {
                    Some(entry) => {
                        entry.main_frame = Some(frame.to_string());
                        entry.nav_seq += 1;
                        entry.url = url.clone();
                    }
                    None => return,
                }
                relay.check_committed_url(tab, &url);
            }
            PageEvent::UrlChanged { frame, url } if main.is_main(&frame) => {
                if let Some(entry) = relay.st().table_of_mut(tab).get_mut(&tab) {
                    entry.nav_seq += 1;
                    entry.url = url;
                }
            }
            PageEvent::Closed(reason) => {
                relay.direct_tab_closed(tab, &reason);
                return;
            }
            _ => {}
        }
    }
}

/// Missed page events: read the main frame's URL again and check it.
async fn resync(relay: &Arc<Relay>, tab: i64, main: &mut MainFrameTracker) {
    let Some(raw) = relay.st().table_of(tab).get(&tab).and_then(Tab::direct).map(|d| d.raw_driver.clone()) else { return };
    match tokio::time::timeout(Duration::from_secs(2), raw.frames()).await {
        Ok(Ok(frames)) => {
            let Some(url) = frames.first().map(|f| f.url.clone()) else { return };
            *main = MainFrameTracker::new(main.main(), &frames);
            match relay.st().table_of_mut(tab).get_mut(&tab) {
                Some(entry) => {
                    entry.main_frame = Some(main.main().to_string());
                    entry.nav_seq += 1;
                    entry.url = url.clone();
                }
                None => return,
            }
            relay.check_committed_url(tab, &url);
        }
        Ok(Err(DriverError::Closed(reason))) => relay.direct_tab_closed(tab, &reason),
        _ => {}
    }
}

/// Follows a driver's browser-wide events: popups of agent tabs, tabs closing, the browser going away.
async fn pump(relay: Arc<Relay>, entry: Arc<DriverEntry>, mut events: broadcast::Receiver<BrowserEvent>) {
    loop {
        match events.recv().await {
            Ok(BrowserEvent::TabOpened { lent: true, .. }) if entry.owner.is_pane() => {}
            Ok(BrowserEvent::TabOpened { target, opener: Some(opener), .. }) => relay.adopt_direct_popup(&entry, target, opener),
            Ok(BrowserEvent::TabOpened { target, opener: None, lent: true, .. }) => relay.adopt_direct_lent(&entry, target),
            Ok(BrowserEvent::TabOpened { .. }) => {}
            Ok(BrowserEvent::TabClosed { target }) => {
                let tab = relay.st().table_for(entry.owner).values().find(|t| is_entry(t, &entry) && t.target_id() == target.as_str()).map(Tab::id);
                if let Some(tab) = tab {
                    relay.direct_tab_closed(tab, &CloseReason::Closed);
                }
            }
            Ok(BrowserEvent::Disconnected) | Err(broadcast::error::RecvError::Closed) => {
                relay.driver_gone(&entry, "browser-disconnected");
                return;
            }
            Err(broadcast::error::RecvError::Lagged(_)) => relay.probe_direct_tabs(&entry).await,
        }
    }
}

/// A direct tab's URL and title, read in browse's isolated world without changing the cached page.
pub(crate) async fn direct_page_info(relay: &Relay, tab: i64) -> (Option<String>, Option<String>) {
    let found = {
        let st = relay.st();
        let from_tree = matches!(TabOwner::of(tab), TabOwner::Pane(pane) if st.panes.get(&pane).is_some_and(|p| p.driver.url_from_frame_tree()));
        st.table_of(tab).get(&tab).and_then(|t| Some((t.direct()?.raw_driver.clone(), t.main_frame.clone()?, from_tree)))
    };
    let Some((raw, main, from_tree)) = found else { return (None, None) };
    let realm = Realm { frame: browse_core::FrameId::from(main), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
    let info = browse_page::packaged::TAB_INFO.call(&[]);
    let read = async {
        let Ok(Ok(Ok(Evaluated::Json(Value::Array(values))))) = tokio::time::timeout(Duration::from_secs(2), raw.evaluate(&realm, &info, opts)).await else {
            return (None, None);
        };
        (values.first().and_then(Value::as_str).map(str::to_string), values.get(1).and_then(Value::as_str).map(str::to_string))
    };
    if !from_tree {
        return read.await;
    }
    let (frames, (_, title)) = tokio::join!(tokio::time::timeout(Duration::from_secs(2), raw.frames()), read);
    let top = frames.ok().and_then(Result::ok).and_then(|frames| frames.into_iter().next());
    (top.map(|f| f.url).filter(|url| !url.is_empty()), title)
}

async fn refresh_title(relay: &Arc<Relay>, tab: i64) {
    let (url, title) = direct_page_info(relay, tab).await;
    if let Some(entry) = relay.st().table_of_mut(tab).get_mut(&tab) {
        if let Some(url) = url {
            entry.set_url(url);
        }
        if let Some(title) = title {
            entry.title = title;
        }
    }
}

/// The `tabs` list's refresh for direct tabs.
pub(crate) async fn refresh_direct_titles(relay: &Arc<Relay>, caller: &crate::relay::Caller, browser_key: Option<&str>) {
    let tabs: Vec<i64> = relay
        .st()
        .visible_tables(caller)
        .flat_map(|table| table.values())
        .filter(|t| t.is_direct() && browser_key.is_none_or(|key| t.link_key() == key))
        .map(Tab::id)
        .collect();
    futures_util::future::join_all(tabs.into_iter().map(|tab| refresh_title(relay, tab))).await;
}

fn failure(status: StatusCode, code: &str, error: String) -> (StatusCode, Value) {
    (status, json!({ "error": error, "code": code }))
}

/// The endpoint a `/drivers/connect` body names, checked: its session URL, host and port.
fn endpoint(raw: &str) -> Result<(String, String, u16), String> {
    let url = url::Url::parse(raw.trim()).map_err(|error| format!("url is not a valid URL ({error})"))?;
    if url.scheme() != "ws" {
        return Err("url must be a ws:// URL (a WebDriver BiDi endpoint, like ws://127.0.0.1:9222)".into());
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err("url must not have credentials, a query or a fragment".into());
    }
    let host = url.host_str().filter(|h| !h.is_empty()).ok_or("url has no host")?.to_string();
    let port = url.port_or_known_default().ok_or("url has no port")?;
    let path = match url.path() {
        "" | "/" => "/session",
        path => path,
    };
    Ok((format!("ws://{host}:{port}{path}"), host, port))
}

/// `POST /drivers/connect`: connects a WebDriver BiDi browser and registers it. The connection and its session run in
/// a task of their own, so a client that gives up never leaves a session behind in the browser.
pub(crate) async fn connect(relay: &Arc<Relay>, body: &Value) -> (StatusCode, Value) {
    let protocol = body.get("protocol").and_then(Value::as_str).unwrap_or("");
    if protocol != "webdriver-bidi" {
        return failure(StatusCode::BAD_REQUEST, "invalid-request", format!("protocol must be \"webdriver-bidi\", not {protocol:?}"));
    }
    let Some(raw) = body.get("url").and_then(Value::as_str) else {
        return failure(StatusCode::BAD_REQUEST, "invalid-request", "url is required".into());
    };
    let (url, host, port) = match endpoint(raw) {
        Ok(parts) => parts,
        Err(error) => return failure(StatusCode::BAD_REQUEST, "invalid-request", error),
    };
    let key = match body.get("key") {
        None | Some(Value::Null) => format!("driver:bidi:{host}:{port}"),
        Some(Value::String(key)) if !key.trim().is_empty() && key.len() <= 512 && !key.chars().any(char::is_control) => {
            let key = key.trim();
            let lower = key.to_ascii_lowercase();
            if lower.starts_with(crate::config::IN_APP_KEY) || lower.starts_with(crate::ffext::KEY_PREFIX) {
                return failure(StatusCode::BAD_REQUEST, "invalid-request", format!("key {key:?} is reserved"));
            }
            if key.starts_with("driver:") { key.to_string() } else { format!("driver:bidi:{key}") }
        }
        Some(_) => return failure(StatusCode::BAD_REQUEST, "invalid-request", "key must be a non-empty string of at most 512 characters".into()),
    };
    let name = body.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
    let allow_remote = crate::guardrails::env_on("OPENCODE_BROWSER_ALLOW_REMOTE_DRIVERS");
    {
        let mut st = relay.st();
        if let Some(existing) = st.drivers.iter().find(|d| d.key == key && d.connected()) {
            return (StatusCode::OK, json!({ "connected": true, "existing": true, "browser": entry_json(existing) }));
        }
        if st.connecting.contains_key(&key) {
            return failure(StatusCode::CONFLICT, "driver-connecting", format!("browse is already connecting to {url}; try again in a moment"));
        }
        if st.drivers.len() + st.connecting.len() >= MAX_DRIVERS {
            return failure(StatusCode::CONFLICT, "driver-limit", format!("browse already drives {MAX_DRIVERS} browsers; disconnect one first"));
        }
        st.connecting.insert(key.clone(), PendingDriver { display: name.clone().unwrap_or_else(|| "Firefox".into()), url: Some(url.clone()) });
    }
    let (done, answer) = oneshot::channel();
    let task_relay = relay.clone();
    tokio::spawn(async move {
        let relay = task_relay;
        let outcome = connect_now(&relay, &url, &host, port, key.clone(), name, allow_remote).await;
        relay.st().connecting.remove(&key);
        relay.browsers_changed();
        let _ = done.send(outcome);
    });
    answer.await.unwrap_or_else(|_| failure(StatusCode::INTERNAL_SERVER_ERROR, "driver-connect-failed", "the connection task ended".into()))
}

/// Resolves, checks the peer is loopback (before any WebSocket byte), starts the session and registers it.
async fn connect_now(relay: &Arc<Relay>, url: &str, host: &str, port: u16, key: String, name: Option<String>, allow_remote: bool) -> (StatusCode, Value) {
    let not_local = || {
        failure(
            StatusCode::FORBIDDEN,
            "driver-not-local",
            format!("{url} is not on this computer: browse connects only to loopback WebDriver BiDi endpoints unless the relay runs with OPENCODE_BROWSER_ALLOW_REMOTE_DRIVERS=1"),
        )
    };
    let lookup = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host(format!("{host}:{port}"))).await;
    let addresses: Vec<std::net::SocketAddr> = match lookup {
        Ok(Ok(addresses)) => addresses.collect(),
        _ => Vec::new(),
    };
    if addresses.is_empty() {
        return failure(StatusCode::BAD_GATEWAY, "driver-connect-failed", format!("couldn't resolve {host}"));
    }
    if !allow_remote && !addresses.iter().all(|a| a.ip().is_loopback()) {
        return not_local();
    }
    let stream = match tokio::time::timeout(Duration::from_secs(10), tokio::net::TcpStream::connect(&addresses[..])).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return failure(StatusCode::BAD_GATEWAY, "driver-connect-failed", format!("couldn't connect to {url}: {error}")),
        Err(_) => return failure(StatusCode::GATEWAY_TIMEOUT, "driver-connect-failed", format!("{url} didn't answer within 10 s")),
    };
    let local = stream.peer_addr().map(|peer| peer.ip().is_loopback()).unwrap_or(false);
    if !local && !allow_remote {
        return not_local();
    }
    let driver = match browse_bidi::BiDiBrowserDriver::connect_stream(url, stream).await {
        Ok(driver) => driver,
        Err(error) => {
            let message = error.to_string();
            let busy = message.contains("Maximum number of active sessions") || message.contains("is busy") || message.contains("refused a WebDriver BiDi session");
            return if busy {
                failure(
                    StatusCode::CONFLICT,
                    "driver-session-busy",
                    format!("The browser at {url} already has a WebDriver BiDi session (another client holds it, or one wasn't ended). Close that client or restart Firefox, then connect again. ({message})"),
                )
            } else {
                failure(StatusCode::BAD_GATEWAY, "driver-connect-failed", message)
            };
        }
    };
    let capabilities = driver.capabilities();
    let name = name.unwrap_or_else(|| browser_name(capabilities.get("browserName").and_then(Value::as_str).unwrap_or("Firefox")));
    let version = capabilities.get("browserVersion").and_then(Value::as_str).map(str::to_string);
    let driver: Arc<dyn BrowserDriver> = driver;
    match relay.register_driver(driver, key, name, version, Some(url.to_string()), local).await {
        Ok(entry) => (StatusCode::OK, json!({ "connected": true, "browser": entry_json(&entry) })),
        Err(error) if relay.is_stopping() => failure(StatusCode::SERVICE_UNAVAILABLE, "relay-restarting", error.to_string()),
        Err(error) => failure(StatusCode::CONFLICT, "driver-connect-failed", error.to_string()),
    }
}

/// `POST /drivers/disconnect`: `{ "browser": "<id | name | endpoint>", "quit"?: true }`.
pub(crate) async fn disconnect(relay: &Arc<Relay>, body: &Value) -> (StatusCode, Value) {
    let Some(browser) = body.get("browser").and_then(Value::as_str).map(str::trim).filter(|b| !b.is_empty()) else {
        return failure(StatusCode::BAD_REQUEST, "invalid-request", "browser is required".into());
    };
    let quit = body.get("quit").and_then(Value::as_bool).unwrap_or(false);
    let entry = relay.st().driver_by_name(browser);
    match entry {
        Some(entry) => {
            relay.disconnect_driver(&entry, quit).await;
            (StatusCode::OK, json!({ "disconnected": true, "browser": entry.id, "quit": quit }))
        }
        None => (StatusCode::OK, json!({ "disconnected": false })),
    }
}
