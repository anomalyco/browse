//! The relay's shared state and its links to browsers. Tab ids are the relay's own: a browser's tab keeps its Chrome
//! id unless another connected browser already has a tab with it, and every command and event is translated at the
//! link's edge (cli/src/relay/browser-links.ts).

mod attach;
mod calls;
mod tab_ids;
mod tab_table;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant};

use browse_cdp::CdpEvent;
use browse_core::wire_error::NextStep;
use browse_core::{HandoffInfo, TabOptions, TabState, Tool, WireError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, oneshot};

use crate::browser::BrowserRef;
use crate::link::{Link, RpcError, Timeouts};
use crate::paths::Paths;
use crate::protocol::NOT_CONNECTED;
use crate::registry::PersistedTab;

pub use attach::{
    AttachEffect, AttachEvent, AttachState, BlockCause, DetachCause, ExtAttribution, ext_id_from_url, log_attach_effect,
    navigate_detached_message, protected_ui_message, resolve_ext_id, step_attach, unattachable_message,
};
pub use calls::CallTracker;
pub use tab_ids::TabIdMap;
pub use tab_table::{ChosenClaim, ChosenId, CloseToken, PublishError, ReserveChosen, StartHandoffError, TabInit, TabKey, TabTable};

pub(crate) fn chosen_lost_error(id: &str) -> anyhow::Error {
    anyhow::anyhow!("`{id}` could not be claimed because its reservation expired or another tab took it. Try again.")
}

pub type AutoUpdateStatus = Arc<dyn Fn() -> Value + Send + Sync>;

/// Who a tab belongs to: browse opened it for agents (Relay), or the user lent it (User) and gets it back on close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Relay,
    User,
}

impl Owner {
    pub fn name(self) -> &'static str {
        match self {
            Owner::Relay => "relay",
            Owner::User => "user",
        }
    }
}

/// Collision-remapped relay tab ids start here, above Chrome's `i32` tab ids and below `DIRECT_TAB_BASE`.
pub const SYNTHETIC_TAB_BASE: i64 = 1_000_000_000;
/// Tab ids of direct-driver tabs start here, above Chrome's `i32` tab ids and the relay's own collision range.
pub const DIRECT_TAB_BASE: i64 = 3_000_000_000;

/// Extension-specific debugger/CDP state for a tab driven through the Chrome extension.
pub struct ExtensionTab {
    pub events: broadcast::Sender<CdpEvent>,
    pub children: HashMap<String, Child>,
    pub suppressed: HashSet<String>,
    /// Closed-ADT debugger attachment, block, focus, epoch, and background-reattach state.
    pub attach: AttachState,
    /// Serializes `Emulation.setFocusEmulationEnabled` commands for this tab so a queued navigation re-assertion
    /// cannot land after `release_focus` or a handoff disables focus emulation.
    pub focus_lock: Arc<tokio::sync::Mutex<()>>,
    /// Completion signal while `Emulation.setFocusEmulationEnabled(true)` is in flight so concurrent senders wait for
    /// it instead of overtaking the command that triggered focus.
    pub(crate) focus_enabling: Option<tokio::sync::watch::Receiver<crate::presentation::FocusEnable>>,
    /// Child frames showing a restricted/extension document (`frame_id -> sanitized ext_id`); their events are hidden
    /// from tools without blocking the tab unless Chrome itself refuses a command.
    pub passive_frames: HashMap<String, Option<String>>,
    /// Serializes on-demand reattach / explicit eviction attempts so concurrent CDP commands (such as `TabPage::attach`)
    /// only evict and reattach once.
    pub reattach_lock: Arc<tokio::sync::Mutex<()>>,
    /// Child frames seen attaching (with a parent), so a navigation intent can be told apart from the main frame's.
    pub child_frames: HashSet<String>,
    /// A `Page.getFrameTree` is asking for the main frame after an event named a frame nobody announced.
    pub frame_lookup: bool,
    /// The one unscoped CDP handle tools get for this attachment (always `eviction: None`).
    pub cdp: Option<Arc<crate::cdp::TabCdp>>,
    /// Bumped when the tab's last call ends, so a later call cancels the pending "idle" presentation.
    pub idle_epoch: u64,
}

impl ExtensionTab {
    pub fn new(events: broadcast::Sender<CdpEvent>, cdp: Option<Arc<crate::cdp::TabCdp>>) -> Self {
        Self {
            events,
            children: HashMap::new(),
            suppressed: HashSet::new(),
            attach: AttachState::default(),
            focus_lock: Arc::new(tokio::sync::Mutex::new(())),
            focus_enabling: None,
            passive_frames: HashMap::new(),
            reattach_lock: Arc::new(tokio::sync::Mutex::new(())),
            child_frames: HashSet::new(),
            frame_lookup: false,
            cdp,
            idle_epoch: 0,
        }
    }

    pub fn apply_attach(&mut self, event: AttachEvent) -> Option<AttachEffect> {
        let (next, effect) = step_attach(std::mem::take(&mut self.attach), event);
        self.attach = next;
        effect
    }

    pub fn cdp(&mut self, relay: &Arc<Relay>, tab: i64) -> Arc<crate::cdp::TabCdp> {
        self.cdp
            .get_or_insert_with(|| {
                Arc::new(crate::cdp::TabCdp { relay: relay.clone(), tab, events: self.events.downgrade(), eviction: None })
            })
            .clone()
    }
}

/// Direct-driver state for a tab driven without the extension (WebDriver BiDi / Firefox).
pub struct DirectTab {
    pub entry: Arc<DriverEntry>,
    /// Unguarded driver: the relay's own enforcement (blanking an off-list page, even in a read-only tab) goes through it.
    pub raw_driver: Arc<dyn browse_core::TabDriver>,
    /// Page-event observer task for this tab.
    pub observer: Option<tokio::task::AbortHandle>,
}

/// How browse reaches a tab: through the Chrome extension's link, or a direct protocol driver (WebDriver BiDi).
pub enum TabTransport {
    Extension(Box<ExtensionTab>),
    Direct(DirectTab),
}

/// Window ids for a directly driven browser's tabs: each protocol window id (WebDriver BiDi's `clientWindow`) gets a
/// stable positive integer, like the extension's own window ids, for `tabs` to show.
#[derive(Default)]
pub struct DirectWindows {
    ids: HashMap<String, i64>,
    next_id: i64,
    /// The remembered agent window's `clientWindow` (OPENCODE_BROWSER_AGENT_WINDOW=separate).
    agent_window: Option<String>,
}

static NEXT_DRIVER_REG_ID: AtomicU64 = AtomicU64::new(1);

/// A browser the relay drives directly (`POST /drivers/connect`), next to the extension's links.
pub struct DriverEntry {
    /// Unique registration identity distinguishing replacement connections that share the same profile `key`.
    pub(crate) reg_id: u64,
    /// Stable key (`driver:bidi:127.0.0.1:<port>`, or the caller's), which browsers.json and tabs' `link_key` use.
    pub key: String,
    /// The browser's id agents pass as `browser` (a slug of its base name, so an update doesn't rename it).
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub protocol: String,
    pub transport: String,
    pub endpoint: Option<String>,
    pub local: bool,
    pub driver: Arc<dyn browse_core::BrowserDriver>,
    /// The window ids `tabs` shows for its tabs, and the window agent tabs were put in (the "separate" setting).
    pub(crate) windows: Mutex<DirectWindows>,
    /// Serializes choosing and making the separate agent window, so two tabs opened at once share one window.
    pub(crate) open_lock: tokio::sync::Mutex<()>,
    pub(crate) connected: AtomicBool,
    pub(crate) pump: Mutex<Option<tokio::task::AbortHandle>>,
    /// Targets being attached to as popups or lent tabs, not registered yet: a browser can announce a tab twice
    /// (Firefox does for a popup without an opener once it's subscribed to), and the second must not adopt it again.
    pub(crate) adopting: Mutex<HashSet<String>>,
    /// In-memory Desktop-open session set and `preferInApp` flag (only set for the `in-app` driver).
    pub(crate) in_app_sessions: Option<Arc<RwLock<crate::in_app::InAppSessions>>>,
}

impl DriverEntry {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        key: String,
        id: String,
        name: String,
        version: Option<String>,
        endpoint: Option<String>,
        local: bool,
        driver: Arc<dyn browse_core::BrowserDriver>,
        in_app_sessions: Option<Arc<RwLock<crate::in_app::InAppSessions>>>,
    ) -> Self {
        let info = driver.info();
        Self {
            reg_id: NEXT_DRIVER_REG_ID.fetch_add(1, Ordering::Relaxed),
            key,
            id,
            name,
            version,
            protocol: info.protocol.clone(),
            transport: info.transport.clone(),
            endpoint,
            local,
            connected: AtomicBool::new(true),
            pump: Mutex::new(None),
            adopting: Mutex::default(),
            windows: Mutex::new(DirectWindows::default()),
            open_lock: tokio::sync::Mutex::new(()),
            driver,
            in_app_sessions,
        }
    }

    /// Claims `target` for adoption; false when it's already being adopted.
    pub(crate) fn begin_adopt(&self, target: &str) -> bool {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(target.to_string())
    }

    /// Whether `target` is being adopted.
    pub(crate) fn adopting_has(&self, target: &str) -> bool {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(target)
    }

    /// Ends `target`'s adoption, once it's registered or given up.
    pub(crate) fn end_adopt(&self, target: &str) {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(target);
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Whether this driver is OpenCode Desktop's embedded in-app browser.
    pub fn is_in_app(&self) -> bool {
        self.key == crate::in_app::IN_APP_KEY
    }

    /// Whether this driver may open/navigate to `file://` URLs (Desktop confines them to the workspace).
    pub fn allows_file_urls(&self) -> bool {
        self.is_in_app()
    }

    /// Whether the current caller may see and target this driver (`in-app` requires an OpenCode
    /// session currently synced as open in OpenCode Desktop; fails closed when empty).
    pub fn visible_to_caller(&self) -> bool {
        if !self.is_in_app() {
            return true;
        }
        let Some(session_id) = crate::serve::caller_session_id() else {
            return false;
        };
        self.in_app_sessions
            .as_ref()
            .is_some_and(|state| state.read().unwrap_or_else(|p| p.into_inner()).sessions.contains(&session_id))
    }

    /// Whether OpenCode Desktop asked to prefer `in-app` as the default for its open sessions.
    pub fn prefer_in_app(&self) -> bool {
        self.is_in_app()
            && self
                .in_app_sessions
                .as_ref()
                .is_some_and(|state| state.read().unwrap_or_else(|p| p.into_inner()).prefer_in_app)
    }

    /// The tool-facing window id for a `clientWindow`, the same one every time (ids start at 1, like Chrome's).
    pub(crate) fn window_id(&self, client_window: &str) -> i64 {
        let mut windows = self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(id) = windows.ids.get(client_window) {
            return *id;
        }
        windows.next_id += 1;
        let id = windows.next_id;
        windows.ids.insert(client_window.to_string(), id);
        id
    }

    /// The window agent tabs were put in, while it is the one to keep using.
    pub(crate) fn agent_window(&self) -> Option<String> {
        self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).agent_window.clone()
    }

    /// Remembers (or forgets) the window agent tabs go in when the browser opens agent tabs separately.
    pub(crate) fn set_agent_window(&self, window: Option<String>) {
        self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).agent_window = window;
    }

    /// Marks the driver gone and stops its event pump.
    pub(crate) fn disconnect(&self) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(pump) = self.pump.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            pump.abort();
        }
    }
}

#[derive(Debug, Clone)]
pub struct Child {
    pub target_id: String,
    pub kind: String,
    pub url: String,
}

/// Page-metadata fields `observe` borrows alongside [`ExtensionTab`].
pub(crate) struct TabMeta<'a> {
    pub target_id: &'a str,
    pub url: &'a mut String,
    pub title: &'a mut String,
    pub nav_seq: &'a mut u64,
    pub main_frame: &'a mut Option<String>,
}

/// Extension-tab state carried across a same-target reattach.
pub(crate) struct ExtensionCarry {
    pub ext: Box<ExtensionTab>,
    pub driver: Option<Arc<dyn browse_core::TabDriver>>,
    pub state: Arc<TabState>,
    pub busy_keys: HashSet<String>,
    pub warnings: Vec<String>,
}

pub struct Tab {
    pub(in crate::relay) id: i64,
    pub(in crate::relay) link_key: String,
    pub(in crate::relay) target_id: String,
    pub url: String,
    pub title: String,
    pub owner: Owner,
    /// The caller-chosen id (`work-mail`), when `tabs new` was given one.
    pub(in crate::relay) chosen: Option<String>,
    /// How an agent tab was opened (normalized allowlist; `browser` unset: `link_key` says which); default for a lent
    /// tab.
    pub options: TabOptions,
    /// The tab whose page opened this one.
    pub opener: Option<i64>,
    /// What tools keep for the tab (refs, captures, emulation); it follows the tab across reattaches and reconnects.
    pub state: Arc<TabState>,
    /// Background work tools reported (`Browser::set_busy`: "network", "recording").
    pub busy_keys: HashSet<String>,
    /// News for the next call that uses the tab (an allowlist stop, a replaced tab), shown as warnings.
    pub warnings: Vec<String>,
    pub created_at: String,
    /// Fresh for each attachment, even when a reconnect restores the same target and tool state.
    pub attachment_epoch: u64,
    /// Main-frame navigations (including reloads) and URL changes discovered by polling.
    pub nav_seq: u64,
    pub main_frame: Option<String>,
    pub last_used: Instant,
    /// `last_used` as ISO 8601, for the `tabs` list.
    pub last_used_at: String,
    pub fresh_popup: bool,
    /// The one protocol-agnostic TabDriver tools get for this attachment.
    pub driver: Option<Arc<dyn browse_core::TabDriver>>,
    /// Backend-specific transport state (Chrome extension debugger vs. direct driver).
    pub(in crate::relay) transport: TabTransport,
}

impl Tab {
    pub fn id(&self) -> i64 { self.id }
    pub fn link_key(&self) -> &str { &self.link_key }
    pub fn target_id(&self) -> &str { &self.target_id }
    pub fn chosen(&self) -> Option<&str> { self.chosen.as_deref() }

    pub(crate) fn extension_and_meta_mut(&mut self) -> Option<(&mut ExtensionTab, TabMeta<'_>)> {
        let TabTransport::Extension(ext) = &mut self.transport else { return None };
        Some((ext, TabMeta { target_id: &self.target_id, url: &mut self.url, title: &mut self.title, nav_seq: &mut self.nav_seq, main_frame: &mut self.main_frame }))
    }

    pub(crate) fn into_extension_parts(self) -> Option<ExtensionCarry> {
        let TabTransport::Extension(ext) = self.transport else { return None };
        Some(ExtensionCarry { ext, driver: self.driver, state: self.state, busy_keys: self.busy_keys, warnings: self.warnings })
    }

    /// A refresh only signals navigation if the URL changed. Navigation events count even at the same URL.
    pub fn set_url(&mut self, url: String) {
        if self.url != url {
            self.nav_seq += 1;
            self.url = url;
        }
    }

    pub fn is_direct(&self) -> bool {
        matches!(self.transport, TabTransport::Direct(_))
    }

    /// Whether the current caller may see and use this tab (`in-app` tabs are OpenCode-only).
    pub fn visible_to_caller(&self) -> bool {
        self.direct().is_none_or(|d| d.entry.visible_to_caller())
    }

    pub fn extension(&self) -> Option<&ExtensionTab> {
        match &self.transport {
            TabTransport::Extension(ext) => Some(ext),
            TabTransport::Direct(_) => None,
        }
    }

    pub fn extension_mut(&mut self) -> Option<&mut ExtensionTab> {
        match &mut self.transport {
            TabTransport::Extension(ext) => Some(ext),
            TabTransport::Direct(_) => None,
        }
    }

    pub fn direct(&self) -> Option<&DirectTab> {
        match &self.transport {
            TabTransport::Direct(direct) => Some(direct),
            TabTransport::Extension(_) => None,
        }
    }

    pub fn direct_mut(&mut self) -> Option<&mut DirectTab> {
        match &mut self.transport {
            TabTransport::Direct(direct) => Some(direct),
            TabTransport::Extension(_) => None,
        }
    }

    pub fn is_focused(&self) -> bool {
        self.extension().is_some_and(|ext| ext.attach.is_focused())
    }
    pub fn add_warning(&mut self, warning: String) {
        if !self.warnings.contains(&warning) && self.warnings.len() < 10 {
            self.warnings.push(warning);
        }
    }

    /// An agent command used the tab: idle cleanup and the `tabs` list both read this.
    pub fn touch(&mut self) {
        self.last_used = Instant::now();
        self.last_used_at = browse_core::time::now_iso();
    }
}

/// A tab browse remembers while its browser reconnects: who owned it and what its tools kept.
#[derive(Clone)]
pub struct KnownOwner {
    /// The relay's id for the tab, so a reconnecting browser that doesn't announce it again can get it back.
    pub tab: i64,
    pub owner: Owner,
    pub browser: String,
    pub options: TabOptions,
    pub opener: Option<i64>,
    pub state: Arc<TabState>,
    pub created_at: String,
    /// The caller-chosen id, if the tab has one.
    pub chosen: Option<String>,
}

/// A tab that went away, kept a little while: calls naming it hear why, and a capture that ended with it can still
/// be collected from its state.
pub struct GoneTab {
    pub tab: i64,
    pub chosen: Option<String>,
    pub why: String,
    pub state: Arc<TabState>,
}

/// How many finished-handoff events are retained for cursor/replay queries.
pub(crate) const HANDOFF_EVENT_CAP: usize = 256;

#[derive(Debug, Clone, Serialize)]
pub struct HandoffEvent {
    pub seq: u64,
    pub cursor: String,
    pub event_id: String,
    pub handoff_id: String,
    pub tab: i64,
    pub outcome: String,
    pub recorded_at_ms: u64,
    pub timestamp: String,
}

impl HandoffEvent {
    pub fn to_json(&self) -> Value {
        json!({
            "eventId": self.event_id,
            "name": "handoff.finished",
            "timestamp": self.timestamp,
            "cursor": self.cursor,
            "data": {
                "handoffId": self.handoff_id,
                "tab": self.tab,
                "outcome": self.outcome,
            },
        })
    }
}

pub struct Handoff {
    pub id: String,
    pub tab: i64,
    pub target_id: String,
    pub message: String,
    pub started_at: String,
    /// The process whose call waits for it.
    pub pid: Option<u32>,
    pub done: Option<oneshot::Sender<&'static str>>,
    /// Single-winner terminal outcome so at most one `handoff.finished` event is ever published per handoff.
    pub terminal: Arc<std::sync::OnceLock<&'static str>>,
}

impl Handoff {
    /// How a tab's info shows it: what the user is asked to do, and since when.
    pub fn info(&self) -> HandoffInfo {
        HandoffInfo { handoff_id: self.id.clone(), message: self.message.clone(), started_at: self.started_at.clone() }
    }
}

#[derive(Default)]
pub struct Presented {
    pub dirty: bool,
    pub busy: bool,
    pub epoch: u64,
    pub worker: u64,
    pub status: Option<Value>,
    pub badge: Option<Value>,
    pub group: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnownBrowser {
    pub id: String,
    pub name: String,
}

#[derive(Default)]
pub struct HandshakeStats {
    pub pairing_failures: u32,
    pub last_unpaired: Option<Instant>,
    pub last_refused: Option<Instant>,
    pub mismatch: Option<(Option<i64>, Option<String>)>,
}

pub struct State {
    pub links: Vec<Arc<Link>>,
    /// Browsers driven directly (WebDriver BiDi), connected ones only.
    pub drivers: Vec<Arc<DriverEntry>>,
    /// Auto-attach probes and queued attempts do not count against the driver limit.
    pub(crate) probing: HashMap<String, crate::drivers::PendingDriver>,
    pub(crate) connecting: HashMap<String, crate::drivers::PendingDriver>,
    pub generation: u64,
    pub ids: TabIdMap,
    next_epoch: u64,
    pub known: BTreeMap<String, KnownBrowser>,
    pub tabs: TabTable,
    pub calls: CallTracker,
    /// Monotonic sequence number for finished handoff events (0 = none emitted yet).
    pub handoff_event_seq: u64,
    /// Bounded ring buffer of finished handoff events (cap HANDOFF_EVENT_CAP).
    pub handoff_events: VecDeque<HandoffEvent>,
    pub handshake: HandshakeStats,
    pub last_activity: Instant,
    pub last_connected: Option<Instant>,
    /// Disconnect times by profile or driver key, and by endpoint for drivers addressed by URL.
    pub last_disconnected: HashMap<String, Instant>,
    /// A newer browse the extension's pages mention (`update.notice`): summary and command.
    pub update_notice: Option<(String, String)>,
    /// `install` is polling for a browser to pair; the extension's probe hears `installWaiting` until then.
    pub install_waiting_until: Option<Instant>,
    /// The browser to use when a new tab doesn't name one, even if it is currently offline.
    pub preferred_browser: Option<String>,
}

impl State {
    pub fn link(&self, key: &str) -> Option<Arc<Link>> {
        self.links.iter().find(|l| l.key == key).cloned()
    }

    /// Whether `link` is still the active connection object in `self.links` (not replaced or closed).
    pub fn is_current_link(&self, link: &Arc<Link>) -> bool {
        self.links.iter().any(|l| Arc::ptr_eq(l, link))
    }

    /// The browser-local tab id for `tab` when it belongs to `link.key`.
    pub fn local_tab_for(&self, link: &Link, tab: i64) -> Option<i64> {
        let (key, local) = self.ids.lookup(tab)?;
        (key == link.key).then_some(local)
    }

    /// Direct drivers visible to the current caller (`in-app` is hidden from non-OpenCode clients).
    pub fn visible_drivers(&self) -> impl Iterator<Item = &Arc<DriverEntry>> {
        self.drivers.iter().filter(|d| d.visible_to_caller())
    }

    /// Whether a live, connected `in-app` driver is visible to the current caller's session.
    pub fn in_app_visible_to_caller(&self) -> bool {
        self.drivers.iter().any(|d| d.is_in_app() && d.connected() && d.visible_to_caller())
    }

    /// The live `in-app` driver when visible to the current caller and Desktop set `preferInApp: true`.
    pub fn preferred_in_app_for_caller(&self) -> Option<&Arc<DriverEntry>> {
        self.visible_drivers().find(|d| d.connected() && d.prefer_in_app())
    }

    /// The configured preferred browser, omitting `in-app` when it is not visible to the caller.
    pub fn effective_preferred_browser(&self) -> Option<&str> {
        self.preferred_browser
            .as_deref()
            .filter(|name| !crate::in_app::is_in_app_name(name) || self.in_app_visible_to_caller())
    }

    /// An exact id wins even while its browser is offline: another browser may use it as a display name.
    pub fn browser_by_name(&self, wanted: &str) -> Option<BrowserRef> {
        let lower = wanted.trim().to_lowercase();
        if let Some(link) = self.links.iter().find(|l| l.id == lower) {
            return Some(BrowserRef::Extension(link.clone()));
        }
        if let Some(driver) = self.visible_drivers().find(|d| d.id == lower) {
            return Some(BrowserRef::Direct(driver.clone()));
        }
        if let Some(key) = self.exact_browser_key(wanted) {
            return self.link(key).map(BrowserRef::Extension)
                .or_else(|| self.visible_drivers().find(|d| d.key == key).cloned().map(BrowserRef::Direct));
        }
        self.links.iter().filter(|l| l.name.to_lowercase() == lower).cloned().map(BrowserRef::Extension)
            .chain(self.visible_drivers().filter(|d| d.name.to_lowercase() == lower).cloned().map(BrowserRef::Direct))
            .min_by_key(|browser| !browser.connected())
            .or_else(|| self.visible_drivers().find(|d| d.endpoint.as_deref() == Some(wanted)).cloned().map(BrowserRef::Direct))
    }

    /// Only ids and keys are unique. Revoked profiles can share a name with their replacements.
    pub fn exact_browser_key(&self, name: &str) -> Option<&str> {
        let lower = name.to_lowercase();
        self.known.iter().find(|(_, k)| k.id == lower)
            .or_else(|| self.known.get_key_value(name))
            .map(|(key, _)| key.as_str())
    }

    pub fn known_browser_keys(&self, name: &str) -> impl Iterator<Item = &str> {
        let exact = self.exact_browser_key(name);
        let lower = name.to_lowercase();
        self.known.iter().filter_map(move |(key, browser)| {
            let matches = exact.map_or_else(|| browser.name.to_lowercase() == lower, |wanted| wanted == key);
            matches.then_some(key.as_str())
        })
    }

    pub fn default_browser(&self) -> Option<BrowserRef> {
        if let Some(name) = self.effective_preferred_browser() {
            return self.browser_by_name(name);
        }
        if let Some(in_app) = self.preferred_in_app_for_caller() {
            return Some(BrowserRef::Direct(in_app.clone()));
        }
        self.links.iter().find(|l| l.connected()).cloned().map(BrowserRef::Extension)
            .or_else(|| self.visible_drivers().find(|d| d.connected() && !d.is_in_app()).cloned().map(BrowserRef::Direct))
            .or_else(|| self.visible_drivers().find(|d| d.connected() && d.is_in_app()).cloned().map(BrowserRef::Direct))
    }

    pub fn default_link(&self) -> Option<Arc<Link>> {
        match self.default_browser() {
            Some(BrowserRef::Extension(link)) => Some(link),
            _ => None,
        }
    }

    pub fn connected_browsers(&self) -> String {
        let browsers = self.links.iter().filter(|l| l.connected()).map(|l| format!("{} ({})", l.id, l.name))
            .chain(self.visible_drivers().filter(|d| d.connected()).map(|d| format!("{} ({})", d.id, d.name)))
            .collect::<Vec<_>>();
        if browsers.is_empty() { "No browser is connected.".into() } else { format!("Connected: {}.", browsers.join(", ")) }
    }

    pub fn link_by_name(&self, wanted: &str) -> Option<Arc<Link>> {
        let wanted = wanted.trim().to_lowercase();
        self.links.iter().find(|l| l.id == wanted).or_else(|| self.links.iter().find(|l| l.name.to_lowercase() == wanted)).cloned()
    }

    pub fn connected(&self) -> bool {
        self.links.iter().any(|l| l.connected())
    }

    /// A connected browser driven directly, by id, name, endpoint or key.
    pub fn driver_by_name(&self, wanted: &str) -> Option<Arc<DriverEntry>> {
        let wanted = wanted.trim();
        let lower = wanted.to_lowercase();
        self.drivers
            .iter()
            .find(|d| d.id == lower)
            .or_else(|| self.drivers.iter().find(|d| d.name.to_lowercase() == lower))
            .or_else(|| self.drivers.iter().find(|d| d.endpoint.as_deref() == Some(wanted) || d.key == wanted))
            .cloned()
    }

    /// Any browser visible to the current caller is connected: an extension link or a direct driver.
    /// (`connected` is the extension's alone.)
    pub fn any_connected(&self) -> bool {
        self.connected() || self.visible_drivers().any(|d| d.connected())
    }

    /// Any external browser (Chrome extension, Firefox extension, or BiDi driver — excluding `in-app`) is connected.
    pub fn any_external_connected(&self) -> bool {
        self.connected() || self.drivers.iter().any(|d| d.connected() && !d.is_in_app())
    }

    /// A new id for a direct tab, never one a Chrome tab has or will be given, nor one an earlier relay handed out.
    pub fn alloc_direct_tab_id(&mut self, key: &str) -> i64 {
        self.ids.alloc_direct(key, &self.tabs)
    }

    /// Lets a direct tab's id go once the tab is gone (ids only grow, so it isn't handed out again).
    pub fn release_direct_tab_id(&mut self, id: i64) {
        self.ids.release_direct(id);
    }

    /// The id agents see for the browser a tab is in.
    pub fn browser_id_of(&self, tab: &Tab) -> Option<String> {
        match &tab.transport {
            TabTransport::Direct(direct) => Some(direct.entry.id.clone()),
            TabTransport::Extension(_) => self.link(&tab.link_key).map(|l| l.id.clone()),
        }
    }

    /// The relay's id for a browser's tab, assigned the first time it's seen.
    pub fn relay_tab_id(&mut self, key: &str, tab: i64) -> i64 {
        self.ids.relay_tab_id(key, tab)
    }

    pub fn owner_key(&self, tab: i64) -> Option<&str> {
        self.ids.owner_key(tab)
    }

    /// Allocates a fresh non-zero epoch for tab attachments, presentation writes and workers.
    pub fn next_epoch(&mut self) -> u64 {
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.wrapping_add(1).max(1);
        epoch
    }

    /// The Chrome-local tab id for a persisted tab: explicit `local_tab` when remapped, else `tab` itself when unremapped.
    fn persisted_local_tab(entry: &PersistedTab) -> Option<i64> {
        entry.local_tab.or_else(|| (entry.tab < SYNTHETIC_TAB_BASE).then_some(entry.tab))
    }

    /// Loads tabs saved by a previous relay, pre-seeding `(browser_key, local_tab) <-> relay_tab` mappings so
    /// multiple browsers with colliding Chrome tab ids keep their original relay ids regardless of reconnect order.
    pub fn load_restorable(&mut self, entries: Vec<PersistedTab>) {
        for entry in entries {
            let local = Self::persisted_local_tab(&entry);
            self.ids.seed(entry.tab, &entry.browser_key, local);
            self.tabs.insert_restorable(entry);
        }
    }

    /// Drops `restorable` entries for `browser_key` (except `keep_tabs`) and releases any pre-seeded id mappings for
    /// `browser_key` that are not backed by a live tab, reconnect record, or `keep_tabs`.
    pub fn drop_unrestored(&mut self, browser_key: &str, keep_tabs: &HashSet<i64>) {
        self.tabs.retain_restorable(|held| held.browser_key != browser_key || keep_tabs.contains(&held.tab));
        let tabs = &self.tabs;
        self.ids.drop_stale_seeded(browser_key, |tab| {
            tabs.contains_key(&tab) || keep_tabs.contains(&tab) || tabs.has_reconnect_owner(tab)
        });
    }

    /// Releases a single pre-seeded id mapping (and any `restorable` entry) for a tab that failed inventory setup.
    pub fn release_seeded_tab(&mut self, tab: i64) {
        self.tabs.remove_restorable_tab(tab);
        let live = self.tabs.contains_key(&tab);
        self.ids.release_seeded(tab, live);
    }


    /// The connected browser a relay tab id belongs to, and the tab's id there.
    pub fn browser_tab(&self, tab: i64) -> Option<(Arc<Link>, i64)> {
        let (key, local) = self.ids.lookup(tab)?;
        Some((self.link(key)?, local))
    }

    /// The browser's id and name for a profile: the id it had, else a new slug of its name unique among known
    /// browsers. A `fallback` name (the computer's address, when its name couldn't be looked up) never replaces the
    /// one the browser already has.
    pub fn identify(&mut self, paths: &Paths, key: &str, name: &str, fallback: bool) -> (String, String) {
        if let Some(previous) = self.known.get(key).filter(|k| k.name == name || fallback) {
            return (previous.id.clone(), previous.name.clone());
        }
        let mut taken: HashSet<String> = self.known.iter().filter(|(k, _)| *k != key).map(|(_, v)| v.id.clone()).collect();
        if key != crate::in_app::IN_APP_KEY {
            taken.insert(crate::in_app::IN_APP_ID.to_string());
        }
        let base = browser_slug(name);
        let mut id = base.clone();
        let mut n = 2;
        while taken.contains(&id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        self.known.insert(key.to_string(), KnownBrowser { id: id.clone(), name: name.to_string() });
        let _ = crate::paths::write_private_json(&paths.browsers(), &self.known);
        (id, name.to_string())
    }
}

thread_local! {
    /// The relays whose state lock this thread holds, and where it took them.
    static HELD: RefCell<Vec<(usize, &'static Location<'static>)>> = const { RefCell::new(Vec::new()) };
}

/// Who holds the state lock: where it was taken, since when, on which thread.
#[derive(Debug, Clone, Copy)]
pub struct Holder {
    pub at: &'static Location<'static>,
    pub since: Instant,
    pub thread: std::thread::ThreadId,
}

/// The state lock, held. Not `Send`, so it can't be held across an `.await` in a spawned task.
pub struct StateGuard<'a> {
    guard: MutexGuard<'a, State>,
    relay: &'a Relay,
}

impl Deref for StateGuard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        &self.guard
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.guard
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        let me = self.relay as *const Relay as usize;
        *self.relay.holder.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(index) = held.iter().rposition(|(relay, _)| *relay == me) {
                held.remove(index);
            }
        });
    }
}

/// A tool call in flight, for the log when the relay has to be ended.
#[derive(Debug, Clone)]
pub struct InFlight {
    pub tool: String,
    pub tab: Option<i64>,
    pub since: Instant,
}

/// "Chrome on Dax's MacBook Pro" -> "chrome-daxs-macbook-pro".
pub fn browser_slug(name: &str) -> String {
    let lower = name.to_lowercase().replace(['\'', '’'], "");
    let words: Vec<&str> = lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty() && *w != "on").collect();
    let mut slug = words.join("-");
    slug.truncate(40);
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() { "browser".into() } else { slug }
}

pub struct Relay {
    me: Weak<Relay>,
    pub paths: Paths,
    pub configured_port: u16,
    pub port: u16,
    pub host: String,
    pub instance_id: String,
    pub started_at: String,
    pub started: Instant,
    /// Test-only: extra age added to `started`, so tests can leave the cold-start window without sleeping through it.
    #[cfg(test)]
    pub(crate) started_ago: AtomicU64,
    pub version: String,
    pub build_id: String,
    pub token: String,
    pub timeouts: Timeouts,
    pub origins: HashSet<String>,
    pub file_roots: Vec<PathBuf>,
    pub auto_update: Option<AutoUpdateStatus>,
    /// Idle cleanup for directly driven tabs, or a lent tab on an extension too old to report its setting
    /// (OPENCODE_BROWSER_IDLE_TAB_TTL_MS, the idle close setting's 10 minute default when unset; None: never).
    /// Lent extension tabs follow their browser's idleMinutes setting (`serve::reap_idle`); agent-opened extension
    /// tabs are closed by the extension's own `TabCleanup` alarm.
    pub idle_tab_ttl: Option<Duration>,
    pub state: Mutex<State>,
    pub changed: Notify,
    pub persist: Notify,
    /// Serializes tab registry writes and records the shutdown's final write: a persist queued behind it does nothing.
    pub persist_lock: Mutex<bool>,
    /// Serializes `config.json` writes and matching in-memory config updates so disk and memory never diverge.
    pub config_lock: Mutex<()>,
    pub stopping: AtomicBool,
    pub stopped: Notify,
    pub tools: RwLock<Vec<Arc<dyn Tool>>>,
    pub next_call: AtomicU64,
    pub ready: AtomicBool,
    /// Who holds `state`, for the watchdog.
    pub holder: Mutex<Option<Holder>>,
    /// Tool calls in flight by call id, for the log.
    pub inflight: Mutex<HashMap<u64, InFlight>>,
    /// Bumped every second by a task on the runtime; the watchdog ends a relay whose runtime stopped running it.
    pub heartbeat: AtomicU64,
    /// The relay's tasks ended (it closed, or its runtime is gone): the watchdog stops watching.
    pub finished: AtomicBool,
    /// Where to look for Firefox-family apps for `nextStep`; None looks nowhere (tests).
    pub firefox: Option<crate::firefox::Discovery>,
    /// The Chrome-family browsers here with browse enabled, to name a browser that only says it is Chrome.
    pub installed: Option<InstalledBrowsers>,
    /// The name of the local browser profile a browse key belongs to (the Labs "profile names" feature).
    pub profile_names: Option<ProfileNames>,
    /// When the relay last tried to attach each recorded Firefox profile, by driver key.
    pub(crate) auto_attached: Mutex<HashMap<String, Instant>>,
    /// Driver keys of recorded profiles whose WebDriver BiDi session another client holds.
    pub(crate) firefox_busy: Mutex<Vec<String>>,
    /// Active Firefox WebExtension transports bound strictly to their `DriverEntry::reg_id`.
    pub(crate) ffext_transports: Mutex<HashMap<u64, Weak<browse_ffext::FfExtTransport>>>,
    /// Per-profile async lock serializing Firefox WebExtension replacement and revocation.
    pub(crate) ffext_profile_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Active in-app driver transports bound strictly to their `DriverEntry::reg_id`.
    pub(crate) in_app_transports: Mutex<HashMap<u64, Weak<crate::in_app::InAppTransport>>>,
    /// Serializes in-app driver registration, replacement, and user disconnect.
    pub(crate) in_app_lock: tokio::sync::Mutex<()>,
    /// Wakes long-polling `GET /events/handoff` readers to inspect the ordered ring buffer.
    pub handoff_events_notify: Notify,
}

pub struct RelayConfig {
    pub paths: Paths,
    pub configured_port: u16,
    pub port: u16,
    pub host: String,
    pub version: String,
    pub build_id: String,
    pub auto_update: Option<AutoUpdateStatus>,
    /// Where to look for Firefox-family apps (`crate::firefox::Discovery::system()`); None looks nowhere.
    pub firefox: Option<crate::firefox::Discovery>,
    /// The Chrome-family browsers here with browse enabled; None looks nowhere.
    pub installed: Option<InstalledBrowsers>,
    /// Looks up the name of the local profile a browse key belongs to; None looks nowhere.
    pub profile_names: Option<ProfileNames>,
}

/// Names of the Chrome-family browsers on this computer with a profile that has browse enabled ("Google Chrome",
/// "Helium"), from the `browse` binary's browser list.
pub type InstalledBrowsers = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// The name of the Chrome-family profile on this computer whose browse extension holds the hello's `profileId`, as
/// the browser shows it ("Work"), from the `browse` binary's browser list.
pub type ProfileNames = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The idle close setting's 10 minute default (src/shared/protocol.ts DEFAULT_IDLE_MINUTES): the idle time for tabs
/// no browser setting covers.
const DEFAULT_IDLE_TTL_MS: u64 = 10 * 60_000;

fn env_ms(variable: &str, fallback: u64) -> Option<Duration> {
    let value = std::env::var(variable).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(fallback);
    (value > 0).then(|| Duration::from_millis(value))
}

impl Relay {
    pub fn new(config: RelayConfig) -> anyhow::Result<Arc<Self>> {
        crate::paths::ensure_private_dir(&config.paths.data)?;
        let token = crate::secrets::relay_token(&config.paths)?;
        let known = crate::paths::read_json(&config.paths.browsers()).unwrap_or_default();
        let preferred_browser = crate::config::read_preferred_browser(&config.paths);
        let file_roots = file_roots();
        Ok(Arc::new_cyclic(|me| Relay {
            me: me.clone(),
            paths: config.paths,
            configured_port: config.configured_port,
            port: config.port,
            host: config.host,
            instance_id: browse_core::rand::random_hex(16),
            started_at: browse_core::time::now_iso(),
            started: Instant::now(),
            #[cfg(test)]
            started_ago: AtomicU64::new(0),
            version: config.version,
            build_id: config.build_id,
            token,
            timeouts: Timeouts::from_env(),
            origins: crate::origins::allowed_extension_origins(),
            file_roots,
            auto_update: config.auto_update,
            idle_tab_ttl: env_ms("OPENCODE_BROWSER_IDLE_TAB_TTL_MS", DEFAULT_IDLE_TTL_MS),
            state: Mutex::new(State {
                links: Vec::new(),
                drivers: Vec::new(),
                probing: HashMap::new(),
                connecting: HashMap::new(),
                generation: 0,
                ids: TabIdMap::new(),
                next_epoch: 1,
                known,
                tabs: TabTable::new(),
                calls: CallTracker::default(),
                handoff_event_seq: 0,
                handoff_events: VecDeque::new(),
                handshake: HandshakeStats::default(),
                last_activity: Instant::now(),
                last_connected: None,
                last_disconnected: HashMap::new(),
                update_notice: None,
                install_waiting_until: None,
                preferred_browser,
            }),
            changed: Notify::new(),
            persist: Notify::new(),
            persist_lock: Mutex::new(false),
            config_lock: Mutex::new(()),
            stopping: AtomicBool::new(false),
            stopped: Notify::new(),
            tools: RwLock::new(Vec::new()),
            next_call: AtomicU64::new(1),
            ready: AtomicBool::new(false),
            holder: Mutex::new(None),
            inflight: Mutex::new(HashMap::new()),
            heartbeat: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            firefox: config.firefox,
            installed: config.installed,
            profile_names: config.profile_names,
            auto_attached: Mutex::new(HashMap::new()),
            firefox_busy: Mutex::new(Vec::new()),
            ffext_transports: Mutex::new(HashMap::new()),
            ffext_profile_locks: Mutex::new(HashMap::new()),
            in_app_transports: Mutex::new(HashMap::new()),
            in_app_lock: tokio::sync::Mutex::new(()),
            handoff_events_notify: Notify::new(),
        }))
    }

    pub fn me(&self) -> Arc<Relay> {
        self.me.upgrade().expect("the relay outlives its work")
    }

    /// The configured preferred browser id or name, if any.
    pub fn preferred_browser(&self) -> Option<String> {
        self.st().preferred_browser.clone()
    }

    /// Persists and applies the preferred browser live without interrupting existing tabs or connections.
    pub fn set_preferred_browser(&self, browser: Option<String>) -> anyhow::Result<Option<String>> {
        let _guard = self.config_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let normalized = crate::config::write_preferred_browser(&self.paths, browser.as_deref())?;
        self.st().preferred_browser = normalized.clone();
        self.changed.notify_waiters();
        crate::rlog!("config.preferred_browser", browser = normalized.clone());
        Ok(normalized)
    }

    /// The relay's state. The lock is not re-entrant: taking it again on a thread that holds it panics instead of
    /// deadlocking (a temporary guard in an `if let`/`match` scrutinee lives for the whole block). Whoever holds it
    /// is recorded for the watchdog, which ends a relay whose lock stays held.
    #[track_caller]
    pub fn st(&self) -> StateGuard<'_> {
        let at = Location::caller();
        let me = self as *const Relay as usize;
        let held = HELD.with(|held| held.borrow().iter().find(|(relay, _)| *relay == me).map(|(_, at)| *at));
        if let Some(held) = held {
            crate::rlog!("relay.lock.reentrant", at = at.to_string(), heldAt = held.to_string());
            panic!("browse relay: the state lock is already held on this thread (taken at {held}, again at {at}); that would deadlock");
        }
        let guard = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *self.holder.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Holder { at, since: Instant::now(), thread: std::thread::current().id() });
        HELD.with(|held| held.borrow_mut().push((me, at)));
        StateGuard { guard, relay: self }
    }

    pub fn browsers_changed(&self) {
        self.changed.notify_waiters();
    }

    pub fn stop(&self) {
        if !self.stopping.swap(true, Ordering::SeqCst) {
            self.stopped.notify_waiters();
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Resolves an extension tab to its active link and local tab id under one lock; `Ok(None)` means a direct tab.
    fn extension_target(&self, tab: i64) -> Result<Option<(Arc<Link>, i64)>, RpcError> {
        let st = self.st();
        if tab >= DIRECT_TAB_BASE || st.tabs.get(&tab).is_some_and(Tab::is_direct) {
            return Ok(None);
        }
        st.browser_tab(tab).map(Some).ok_or_else(|| RpcError::NotConnected(NOT_CONNECTED.into()))
    }

    /// Sends a command for a relay tab to the browser that owns it, translating the tab id both ways.
    pub async fn ext_tab(&self, tab: i64, method: &str, params: Value) -> Result<Value, RpcError> {
        // A direct tab has no extension to show or group it: those calls do nothing.
        let Some((link, local)) = self.extension_target(tab)? else { return Ok(Value::Null) };
        self.ext_tab_on(&link, tab, local, method, params).await
    }

    /// Sends a close/release command pinned to `close_token` so a delayed `MissingTab` cannot remove a replacement tab
    /// on the same link.
    pub(crate) async fn ext_tab_closing(&self, tab: i64, close_token: CloseToken, method: &str, params: Value) -> Result<Value, RpcError> {
        let (link, local) = {
            let st = self.st();
            if !st.tabs.is_closing_with(tab, close_token) || tab >= DIRECT_TAB_BASE || st.tabs.get(&tab).is_some_and(Tab::is_direct) {
                return Ok(Value::Null);
            }
            st.browser_tab(tab).ok_or_else(|| RpcError::NotConnected(NOT_CONNECTED.into()))?
        };
        self.ext_tab_on_inner(&link, tab, local, Some(close_token), None, method, params, |_| true).await.map(|v| v.unwrap_or(Value::Null))
    }

    /// Sends a tab command pinned to `link` so a replacement socket can never receive a stale call or lose its tab.
    pub(crate) async fn ext_tab_on(
        &self,
        link: &Arc<Link>,
        tab: i64,
        local: i64,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.ext_tab_on_inner(link, tab, local, None, None, method, params, |_| true).await.map(|v| v.unwrap_or(Value::Null))
    }

    /// Sends a tab command pinned to `link` and `attachment_epoch` so neither a replacement socket nor a newer
    /// attachment on the same socket receives a stale call or is dropped by a delayed `MissingTab`.
    pub(crate) async fn ext_tab_on_fenced(
        &self, link: &Arc<Link>, tab: i64, local: i64, attachment_epoch: u64, method: &str, params: Value,
    ) -> Result<Value, RpcError> {
        self.ext_tab_on_inner(link, tab, local, None, Some(attachment_epoch), method, params, |_| true).await.map(|v| v.unwrap_or(Value::Null))
    }

    /// Like [`Self::ext_tab_on_fenced`], skipping enqueue (returning `Ok(None)`) if `allow` returns `false` under the `State` lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn ext_tab_on_fenced_if(
        &self, link: &Arc<Link>, tab: i64, local: i64, attachment_epoch: u64, method: &str, params: Value, allow: impl FnOnce(&State) -> bool,
    ) -> Result<Option<Value>, RpcError> {
        self.ext_tab_on_inner(link, tab, local, None, Some(attachment_epoch), method, params, allow).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn ext_tab_on_inner(
        &self,
        link: &Arc<Link>,
        tab: i64,
        local: i64,
        expected_close: Option<CloseToken>,
        expected_epoch: Option<u64>,
        method: &str,
        mut params: Value,
        allow: impl FnOnce(&State) -> bool,
    ) -> Result<Option<Value>, RpcError> {
        params["tabId"] = local.into();
        // Validate the link/epoch/close/caller fence and enqueue under one `State` lock so a replacement cannot slip in.
        let (expected_target, call) = {
            let st = self.st();
            if !st.is_current_link(link) {
                return Err(RpcError::NotConnected(NOT_CONNECTED.into()));
            }
            if expected_epoch.is_some_and(|epoch| !crate::observe::same_extension_attachment(&st, link, tab, local, epoch)) {
                return Err(RpcError::Closed { message: format!("Tab {tab} attachment changed before {method}"), cause: crate::link::CloseCause::TargetClosed, interrupted: false });
            }
            if expected_close.is_some_and(|token| !st.tabs.is_closing_with(tab, token)) || !allow(&st) {
                return Ok(None);
            }
            (st.tabs.get(&tab).map(|t| t.target_id.clone()), link.enqueue(method, params, None)?)
        };
        let mut result = call.wait().await;
        if let Ok(value) = &mut result
            && let Some(reply_local) = value.get("tabId").and_then(Value::as_i64)
        {
            value["tabId"] = self.st().relay_tab_id(&link.key, reply_local).into();
        }
        if matches!(result, Err(RpcError::Wire { kind: WireError::MissingTab, .. })) {
            if let Some(epoch) = expected_epoch {
                self.me().forget_missing_tab_fenced(link, tab, local, epoch, method);
            } else if let Some(target_id) = expected_target.as_deref() {
                self.me().forget_missing_tab_on(link, expected_close, Some(target_id), tab, method);
            }
        }
        result.map(Some)
    }

    /// Best-effort `tabs.remove` for a freshly created tab that was never published, skipping it if another tab now
    /// occupies `tab` on `link` and never forgetting a later replacement on a delayed `MissingTab`.
    pub(crate) fn remove_untracked_tab_on(&self, link: &Arc<Link>, tab: i64, local: i64) {
        let relay = self.me();
        let link = link.clone();
        tokio::spawn(async move {
            {
                let st = relay.st();
                if !st.is_current_link(&link) || st.tabs.contains_key(&tab) {
                    return;
                }
            }
            let _ = relay.ext_link_raw(&link, "tabs.remove", json!({ "tabId": local }), None).await;
        });
    }

    /// The tab is driven directly (it may be gone already: ids in the direct range are never extension tabs).
    pub fn is_direct_tab(&self, tab: i64) -> bool {
        tab >= DIRECT_TAB_BASE || self.st().tabs.get(&tab).is_some_and(Tab::is_direct)
    }

    pub async fn ext_link(&self, link: &Arc<Link>, method: &str, params: Value) -> Result<Value, RpcError> {
        self.ext_link_raw(link, method, params, None).await
    }

    async fn ext_link_raw(&self, link: &Arc<Link>, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, RpcError> {
        let mut result = link.call(method, params, timeout).await?;
        if let Some(local) = result.get("tabId").and_then(Value::as_i64) {
            result["tabId"] = self.st().relay_tab_id(&link.key, local).into();
        }
        Ok(result)
    }

    pub fn ext_best_effort(&self, tab: i64, method: &'static str, params: Value) {
        if let Ok(Some((link, local))) = self.extension_target(tab) {
            self.ext_best_effort_on(&link, tab, local, method, params);
        }
    }

    pub(crate) fn ext_best_effort_on(&self, link: &Arc<Link>, tab: i64, local: i64, method: &'static str, params: Value) {
        let relay = self.me();
        let link = link.clone();
        tokio::spawn(async move {
            let _ = relay.ext_tab_on(&link, tab, local, method, params).await;
        });
    }

    /// A CDP command for a tab (or one of its child sessions) through chrome.debugger.
    pub async fn debugger(&self, tab: i64, session: Option<&str>, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, RpcError> {
        self.debugger_ordered(tab, session, method, params, timeout, None, false).await
    }

    /// Like [`Self::debugger`], dropping `on_enqueue` once the frame is queued and before awaiting its reply,
    /// and optionally refusing to enqueue while a handoff is active under the same `State` lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn debugger_ordered(
        &self, tab: i64, session: Option<&str>, method: &str, params: Value, timeout: Option<Duration>,
        on_enqueue: Option<crate::presentation::FocusOrderGuard<'_>>, block_in_handoff: bool,
    ) -> Result<Value, RpcError> {
        let Some((link, local)) = self.extension_target(tab)? else {
            return Err(RpcError::remote(format!("Tab {tab} is not a CDP extension tab")));
        };
        self.debugger_on_inner(&link, tab, local, None, session, method, params, timeout, on_enqueue, block_in_handoff).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn debugger_on(
        &self, link: &Arc<Link>, tab: i64, local: i64, session: Option<&str>, method: &str, params: Value, timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        self.debugger_on_fenced(link, tab, local, None, session, method, params, timeout).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn debugger_on_fenced(
        &self, link: &Arc<Link>, tab: i64, local: i64, expected_epoch: Option<u64>, session: Option<&str>, method: &str, params: Value, timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        self.debugger_on_inner(link, tab, local, expected_epoch, session, method, params, timeout, None, false).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn debugger_on_inner(
        &self, link: &Arc<Link>, tab: i64, local: i64, expected_epoch: Option<u64>, session: Option<&str>, method: &str, params: Value, timeout: Option<Duration>,
        on_enqueue: Option<crate::presentation::FocusOrderGuard<'_>>, block_in_handoff: bool,
    ) -> Result<Value, RpcError> {
        let top_level_navigate = method == "Page.navigate" && session.is_none() && params.get("frameId").is_none();
        let mut wire = json!({ "tabId": local, "method": method, "params": if params.is_null() { json!({}) } else { params } });
        if let Some(session) = session { wire["sessionId"] = session.into(); }
        // Validate the link/epoch/handoff fence and enqueue under one `State` lock so a concurrent change cannot slip in.
        let (sent_epoch, call) = {
            let st = self.st();
            if !st.is_current_link(link) { return Err(RpcError::NotConnected(NOT_CONNECTED.into())); }
            if block_in_handoff && st.tabs.has_handoff(tab) {
                return Err(RpcError::remote(crate::browser::handoff_blocked_message(method)));
            }
            let epoch = match expected_epoch {
                Some(epoch) if !crate::observe::same_extension_attachment(&st, link, tab, local, epoch) => {
                    return Err(RpcError::Closed { message: format!("Tab {tab} attachment changed before {method}"), cause: crate::link::CloseCause::TargetClosed, interrupted: false });
                }
                Some(epoch) => Some(epoch),
                None => st.tabs.get(&tab).filter(|_| st.local_tab_for(link, tab).is_none_or(|cur| cur == local)).map(|t| t.attachment_epoch),
            };
            (epoch, link.enqueue("debugger.sendCommand", wire, None)?)
        };
        drop(on_enqueue);
        let same_attachment = |st: &State| match expected_epoch {
            Some(epoch) => crate::observe::same_extension_attachment(st, link, tab, local, epoch),
            None => st.is_current_link(link) && st.local_tab_for(link, tab).is_none_or(|cur| cur == local) && st.tabs.get(&tab).map(|t| t.attachment_epoch) == sent_epoch,
        };
        let result = match timeout {
            Some(limit) => match tokio::time::timeout(limit, call.wait()).await {
                Ok(result) => result,
                Err(_) => {
                    let ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
                    Err(RpcError::Timeout { message: format!("{method} did not answer within {ms} ms on tab {tab}"), ms: Some(ms) })
                }
            },
            None => call.wait().await,
        };
        match &result {
            // Behind another extension's popup Chrome can stop answering at all; say why rather than time out.
            Err(RpcError::Timeout { .. }) => {
                let st = self.st();
                if same_attachment(&st)
                    && let Some(entry) = st.tabs.get(&tab)
                    && let Some(ext) = entry.extension().filter(|e| e.attach.is_protected_ui())
                {
                    return Err(RpcError::protected_ui(protected_ui_message(tab, &entry.url, ext.attach.blocking_ext_id(), NextStep::CheckFirst), true));
                }
            }
            Err(RpcError::Wire { kind: WireError::MissingTab, .. }) => {
                if let Some(epoch) = sent_epoch { self.me().forget_missing_tab_fenced(link, tab, local, epoch, method); }
            }
            Err(RpcError::Wire { kind: WireError::NavDetached { url, cause }, .. }) if top_level_navigate => {
                let cause_ext = match cause.as_deref() {
                    Some(WireError::ProtectedUi { ext_id, .. }) => Some(ext_id.as_deref()),
                    _ => None,
                };
                let check_url = crate::tabs::real_url(url);
                let navigating = if check_url { self.navigate_call_ids() } else { Vec::new() };
                let (current, matched, protected_msg, violation) = {
                    let mut st = self.st();
                    if !st.is_current_link(link) {
                        (false, false, None, None)
                    } else if !same_attachment(&st) {
                        (true, false, None, None)
                    } else if let Some(entry) = st.tabs.get_mut(&tab) {
                        let epoch = entry.attachment_epoch;
                        entry.nav_seq += 1;
                        if !url.is_empty() {
                            entry.url = url.clone();
                        }
                        let entry_url = entry.url.clone();
                        let msg = entry.extension_mut().and_then(|ext| {
                            let protected = if let Some(raw_ext) = cause_ext {
                                let ext_id = resolve_ext_id(raw_ext, &ext.passive_frames);
                                let effect = ext.apply_attach(AttachEvent::Detached(DetachCause::Blocked(BlockCause::ProtectedUi { ext_id })));
                                log_attach_effect(tab, effect, Some(method), None, "");
                                true
                            } else {
                                ext.attach.is_protected_ui()
                            };
                            protected.then(|| protected_ui_message(tab, &entry_url, ext.attach.blocking_ext_id(), NextStep::CheckFirst))
                        });
                        let violation = check_url
                            .then(|| Self::check_committed_url_locked(&mut st, &navigating, tab, url))
                            .flatten()
                            .map(|popup| (popup, epoch));
                        (true, true, msg, violation)
                    } else {
                        let msg = cause_ext.map(|raw| {
                            let ext_id = raw.and_then(attach::sanitize_ext_id);
                            protected_ui_message(tab, url, ext_id.as_deref(), NextStep::CheckFirst)
                        });
                        (true, true, msg, None)
                    }
                };
                if !current {
                    return Err(RpcError::NotConnected(NOT_CONNECTED.into()));
                }
                if !matched {
                    return Err(RpcError::remote(navigate_detached_message(url)));
                }
                if let Some((popup, epoch)) = violation {
                    self.me().spawn_allowlist_remediation(tab, url, popup, Some((link.clone(), local, epoch)));
                    return Err(RpcError::remote(crate::tabs::allowlist_blocked_message(tab, url)));
                }
                if let Some(msg) = protected_msg {
                    return Err(RpcError::protected_ui(msg, true));
                }
                return Err(RpcError::remote(navigate_detached_message(url)));
            }
            Err(RpcError::Wire { kind: WireError::ProtectedUi { interrupted, ext_id }, .. }) => {
                let next = if *interrupted { NextStep::CheckFirst } else { NextStep::Retry };
                let msg = {
                    let mut st = self.st();
                    if same_attachment(&st)
                        && let Some(entry) = st.tabs.get_mut(&tab)
                    {
                        let url = entry.url.clone();
                        let blocking = entry.extension_mut().and_then(|ext| {
                            let resolved = resolve_ext_id(ext_id.as_deref(), &ext.passive_frames);
                            let effect = ext.apply_attach(AttachEvent::Blocked(BlockCause::ProtectedUi { ext_id: resolved }));
                            log_attach_effect(tab, effect, Some(method), None, "");
                            ext.attach.blocking_ext_id().map(str::to_string)
                        });
                        protected_ui_message(tab, &url, blocking.as_deref(), next)
                    } else {
                        protected_ui_message(tab, "", None, next)
                    }
                };
                return Err(RpcError::protected_ui(msg, *interrupted));
            }
            Err(RpcError::Wire { kind: WireError::Unattachable { interrupted }, .. }) => {
                let interrupted = *interrupted;
                let url = {
                    let mut st = self.st();
                    if !st.is_current_link(link) {
                        return Err(RpcError::NotConnected(NOT_CONNECTED.into()));
                    }
                    if sent_epoch.is_none() || !st.tabs.contains_key(&tab) {
                        return result;
                    }
                    if same_attachment(&st)
                        && let Some(entry) = st.tabs.get_mut(&tab)
                    {
                        let url = entry.url.clone();
                        if let Some(ext) = entry.extension_mut() {
                            let effect = ext.apply_attach(AttachEvent::Blocked(BlockCause::Unattachable));
                            log_attach_effect(tab, effect, Some(method), None, &url);
                        }
                        url
                    } else {
                        String::new()
                    }
                };
                return Err(RpcError::unattachable(unattachable_message(tab, &url), interrupted));
            }
            Err(RpcError::Wire { kind: WireError::NotAttached, .. }) => {
                let st = self.st();
                if same_attachment(&st)
                    && let Some(entry) = st.tabs.get(&tab)
                    && let Some(ext) = entry.extension()
                {
                    if ext.attach.is_protected_ui() {
                        return Err(RpcError::protected_ui(protected_ui_message(tab, &entry.url, ext.attach.blocking_ext_id(), NextStep::Retry), false));
                    }
                    if ext.attach.is_unattachable() {
                        return Err(RpcError::unattachable(unattachable_message(tab, &entry.url), false));
                    }
                }
            }
            // Skip clearing `Blocked` on a `Page.navigate` fallback reply (`{ frameId }` without `loaderId`);
            // `Detached` is already preserved by `step_attach(_, CommandSucceeded)`.
            Ok(value) if session.is_none() && !(top_level_navigate && value.get("loaderId").is_none()) => {
                let mut st = self.st();
                if same_attachment(&st)
                    && let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut)
                {
                    let effect = ext.apply_attach(AttachEvent::CommandSucceeded);
                    log_attach_effect(tab, effect, Some(method), None, "");
                }
            }
            _ => {}
        }
        result
    }

    pub fn debugger_best_effort(&self, tab: i64, session: Option<String>, method: &'static str, params: Value) {
        if let Ok(Some((link, local))) = self.extension_target(tab) {
            self.debugger_best_effort_on(&link, tab, local, session, method, params);
        }
    }

    pub(crate) fn debugger_best_effort_on(
        &self,
        link: &Arc<Link>,
        tab: i64,
        local: i64,
        session: Option<String>,
        method: &'static str,
        params: Value,
    ) {
        let relay = self.me();
        let link = link.clone();
        tokio::spawn(async move {
            let _ = relay.debugger_on(&link, tab, local, session.as_deref(), method, params, Some(Duration::from_secs(5))).await;
        });
    }

    /// Waits until `ready` holds (re-checked whenever browsers change), the relay stops, or `limit` passes.
    pub async fn wait_until(&self, limit: Duration, ready: impl Fn(&State) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        let stopped = self.stopped.notified();
        tokio::pin!(stopped);
        stopped.as_mut().enable();
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&self.st()) {
                return true;
            }
            if self.is_stopping() {
                return false;
            }
            tokio::select! {
                _ = &mut stopped => return ready(&self.st()),
                res = tokio::time::timeout_at(deadline, notified) => {
                    if res.is_err() {
                        return ready(&self.st());
                    }
                }
            }
        }
    }

    pub fn schedule_persist(&self) {
        self.persist.notify_one();
    }

    /// Writes the tab registry now: the tabs attached (agent and lent), those of a browser that is reconnecting, and
    /// those of the previous relay not announced again yet. They are keyed by target id, so a reconnecting browser's
    /// tabs keep their ids.
    pub fn persist_now(&self) {
        self.persist(false);
    }

    /// The shutdown's last registry write. It happens before relay.json goes, and once it has run a persist still queued
    /// in a blocking task does nothing, so clients that wait for relay.json to go know no later write recreates it.
    pub fn persist_final(&self) {
        self.persist(true);
    }

    fn persist(&self, last: bool) {
        // A persister task's blocking write can outlive the task's abort, so the finalized flag and the write share one
        // lock: a queued write either runs before the final one or finds the flag set and does nothing.
        let mut finalized = self.persist_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if *finalized {
            return;
        }
        if last {
            *finalized = true;
        }
        let entries: Vec<PersistedTab> = {
            let st = self.st();
            st.tabs.persisted_entries(&st.ids)
        };
        if let Err(error) = crate::registry::save(&self.paths.tab_registry(self.configured_port), &entries) {
            crate::rlog!("tabs.registry.write_failed", error = error.to_string());
        }
    }

    pub fn note_activity(&self) {
        self.st().last_activity = Instant::now();
    }

    pub(crate) fn evict_authorized(&self, tab: i64, budget: &browse_core::EvictionBudget) -> bool {
        if !budget.allows(tab) {
            return false;
        }
        let st = self.st();
        !st.tabs.has_handoff(tab)
            && st.tabs.get_open(tab).is_some_and(|entry| !entry.options.read_only && entry.extension().is_some())
    }

    pub fn protected_ui_message_for(&self, tab: i64, next: NextStep) -> String {
        let (url, ext_id) = self
            .st()
            .tabs
            .get(&tab)
            .map(|entry| (entry.url.clone(), entry.extension().and_then(|e| e.attach.blocking_ext_id().map(str::to_string))))
            .unwrap_or_default();
        protected_ui_message(tab, &url, ext_id.as_deref(), next)
    }
}

#[cfg(test)]
pub use browse_core::wire_error::NAVIGATE_DETACHED_PREFIX as NAVIGATE_DETACHED;

/// Folders tools may read and write: the temp folders and OPENCODE_BROWSER_FILE_ROOTS (path-list separated).
pub fn file_roots() -> Vec<PathBuf> {
    let mut roots = vec![std::env::temp_dir()];
    if cfg!(unix) {
        roots.push(PathBuf::from("/tmp"));
    }
    if let Some(extra) = std::env::var_os("OPENCODE_BROWSER_FILE_ROOTS") {
        roots.extend(std::env::split_paths(&extra).filter(|p| p.is_absolute()));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for root in roots {
        let resolved = std::fs::canonicalize(&root).unwrap_or(root);
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn slugs() {
        assert_eq!(super::browser_slug("Chrome on Dax's MacBook Pro"), "chrome-daxs-macbook-pro");
        assert_eq!(super::browser_slug("!!!"), "browser");
    }
}
