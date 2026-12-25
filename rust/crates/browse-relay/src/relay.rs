//! The relay's shared state and its links to browsers. Tab ids are the relay's own: a browser's tab keeps its Chrome
//! id unless another connected browser already has a tab with it, and every command and event is translated at the
//! link's edge (cli/src/relay/browser-links.ts).

mod attach;
mod tab_ids;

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
use crate::registry::{PersistedTab, RunningCall};

pub use attach::{
    AttachEffect, AttachEvent, AttachState, BlockCause, DetachCause, ExtAttribution, ext_id_from_url, log_attach_effect, resolve_ext_id,
    step_attach,
};
pub use tab_ids::TabIdMap;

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
    /// Child frames showing a restricted/extension document (`frame_id -> sanitized ext_id`); their events are hidden
    /// from tools without blocking the tab unless Chrome itself refuses a command.
    pub passive_frames: HashMap<String, Option<String>>,
    /// Serializes on-demand reattach / explicit eviction attempts so concurrent CDP commands (such as `TabPage::attach`)
    /// only evict and reattach once.
    pub reattach_lock: Arc<tokio::sync::Mutex<()>>,
    /// Child frames seen attaching (with a parent), so a navigation intent can be told apart from the main frame's.
    pub child_frames: HashSet<String>,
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
            passive_frames: HashMap::new(),
            reattach_lock: Arc::new(tokio::sync::Mutex::new(())),
            child_frames: HashSet::new(),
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
}

impl DriverEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(key: String, id: String, name: String, version: Option<String>, endpoint: Option<String>, local: bool, driver: Arc<dyn browse_core::BrowserDriver>) -> Self {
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
            windows: Mutex::new(DirectWindows::default()),
            open_lock: tokio::sync::Mutex::new(()),
            driver,
        }
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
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

pub struct Tab {
    pub id: i64,
    pub link_key: String,
    pub target_id: String,
    pub url: String,
    pub title: String,
    pub owner: Owner,
    /// The caller-chosen id (`work-mail`), when `tabs new` was given one.
    pub chosen: Option<String>,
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
    pub crashed: bool,
    /// Fresh for each attachment, even when a reconnect restores the same target and tool state.
    pub attachment_epoch: u64,
    /// Main-frame navigations (including reloads) and URL changes discovered by polling.
    pub nav_seq: u64,
    pub main_frame: Option<String>,
    pub last_used: Instant,
    /// `last_used` as ISO 8601, for the `tabs` list.
    pub last_used_at: String,
    pub fresh_popup: bool,
    /// browse is closing it (an agent asked): its going away is no news to the agent.
    pub closing: bool,
    /// The one protocol-agnostic TabDriver tools get for this attachment.
    pub driver: Option<Arc<dyn browse_core::TabDriver>>,
    /// Backend-specific transport state (Chrome extension debugger vs. direct driver).
    pub transport: TabTransport,
}

impl Tab {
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

/// How many gone tabs are remembered.
const GONE_KEPT: usize = 64;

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
        HandoffInfo { message: self.message.clone(), started_at: self.started_at.clone() }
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

/// Active tool calls, client PIDs, pre-arrival cancellations, and chosen-id call reservations.
#[derive(Default)]
pub struct CallTracker {
    /// Tool calls running, by call id.
    pub running: HashMap<u64, RunningCall>,
    /// Why running calls were stopped (the toolbar button, their client exiting), by call id.
    pub stopped: HashMap<u64, String>,
    /// Keys of calls cancelled before they reached the relay (POST /tools/cancel won the race), and when.
    pub cancelled: HashMap<String, Instant>,
    /// Every client process that has called (OpenCode-Browser-Client-Pid), while it lives.
    pub clients: HashSet<u32>,
    /// Chosen ids (`work-mail`) a `tabs new` is opening right now, so two calls can't open two tabs for one id.
    pub reserved_chosen: HashMap<String, Instant>,
    /// The chosen-id tabs running calls hold, by call id: a second call on one gets a busy error instead of interleaving.
    pub chosen: HashMap<u64, i64>,
}

impl CallTracker {
    pub fn stop_ids(&mut self, ids: &[u64], message: &str) -> usize {
        for id in ids {
            self.stopped.insert(*id, message.to_string());
            self.running[id].abort.abort();
        }
        ids.len()
    }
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
    pub tabs: HashMap<i64, Tab>,
    pub calls: CallTracker,
    /// One handoff per tab.
    pub handoffs: HashMap<i64, Handoff>,
    /// Monotonic sequence number for finished handoff events (0 = none emitted yet).
    pub handoff_event_seq: u64,
    /// Bounded ring buffer of finished handoff events (cap HANDOFF_EVENT_CAP).
    pub handoff_events: VecDeque<HandoffEvent>,
    /// Tabs of a browser that disconnected, by target id, until it reconnects.
    pub reconnect_owners: HashMap<String, KnownOwner>,
    /// Agent tabs from the registry of the relay before this one, by target id, until their browser announces them.
    pub restorable: HashMap<String, PersistedTab>,
    pub gone: VecDeque<GoneTab>,
    pub tombstones: HashMap<String, String>,
    pub handshake: HandshakeStats,
    pub presented: HashMap<i64, Presented>,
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
    /// Ends the running calls among `ids` that work in `tab`, with `message` as their error; returns how many.
    pub fn stop_calls_with_ids(&mut self, ids: &[u64], tab: i64, message: &str) -> usize {
        let picked: Vec<u64> = ids.iter().copied().filter(|id| self.calls.running.get(id).is_some_and(|call| call.tabs.contains(&tab))).collect();
        self.calls.stop_ids(&picked, message)
    }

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

    /// An exact id wins even while its browser is offline: another browser may use it as a display name.
    pub fn browser_by_name(&self, wanted: &str) -> Option<BrowserRef> {
        let lower = wanted.trim().to_lowercase();
        if let Some(link) = self.links.iter().find(|l| l.id == lower) {
            return Some(BrowserRef::Extension(link.clone()));
        }
        if let Some(driver) = self.drivers.iter().find(|d| d.id == lower) {
            return Some(BrowserRef::Direct(driver.clone()));
        }
        if let Some(key) = self.exact_browser_key(wanted) {
            return self.link(key).map(BrowserRef::Extension)
                .or_else(|| self.drivers.iter().find(|d| d.key == key).cloned().map(BrowserRef::Direct));
        }
        self.links.iter().filter(|l| l.name.to_lowercase() == lower).cloned().map(BrowserRef::Extension)
            .chain(self.drivers.iter().filter(|d| d.name.to_lowercase() == lower).cloned().map(BrowserRef::Direct))
            .min_by_key(|browser| !browser.connected())
            .or_else(|| self.drivers.iter().find(|d| d.endpoint.as_deref() == Some(wanted)).cloned().map(BrowserRef::Direct))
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
        if let Some(name) = &self.preferred_browser {
            return self.browser_by_name(name);
        }
        self.links.iter().find(|l| l.connected()).cloned().map(BrowserRef::Extension)
            .or_else(|| self.drivers.iter().find(|d| d.connected()).cloned().map(BrowserRef::Direct))
    }

    pub fn default_link(&self) -> Option<Arc<Link>> {
        match self.default_browser() {
            Some(BrowserRef::Extension(link)) => Some(link),
            _ => None,
        }
    }

    pub fn connected_browsers(&self) -> String {
        let browsers = self.links.iter().filter(|l| l.connected()).map(|l| format!("{} ({})", l.id, l.name))
            .chain(self.drivers.iter().filter(|d| d.connected()).map(|d| format!("{} ({})", d.id, d.name)))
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

    /// Any browser is connected: an extension link or a direct driver. (`connected` is the extension's alone.)
    pub fn any_connected(&self) -> bool {
        self.connected() || self.drivers.iter().any(|d| d.connected())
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

    pub fn local_tab_id(&self, tab: i64) -> Option<i64> {
        self.ids.local_tab_id(tab)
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
            self.restorable.insert(entry.target_id.clone(), entry);
        }
    }

    /// Drops `restorable` entries for `browser_key` (except `keep_tabs`) and releases any pre-seeded id mappings for
    /// `browser_key` that are not backed by a live tab, reconnect record, or `keep_tabs`.
    pub fn drop_unrestored(&mut self, browser_key: &str, keep_tabs: &HashSet<i64>) {
        self.restorable.retain(|_, held| held.browser_key != browser_key || keep_tabs.contains(&held.tab));
        let tabs = &self.tabs;
        let reconnect_owners = &self.reconnect_owners;
        self.ids.drop_stale_seeded(browser_key, |tab| {
            tabs.contains_key(&tab) || keep_tabs.contains(&tab) || reconnect_owners.values().any(|k| k.tab == tab)
        });
    }

    /// Releases a single pre-seeded id mapping (and any `restorable` entry) for a tab that failed inventory setup.
    pub fn release_seeded_tab(&mut self, tab: i64) {
        self.restorable.retain(|_, held| held.tab != tab);
        let live = self.tabs.contains_key(&tab);
        self.ids.release_seeded(tab, live);
    }

    /// The attached tab with this caller-chosen id.
    pub fn tab_by_chosen(&self, chosen: &str) -> Option<i64> {
        self.tabs.values().find(|t| !t.closing && t.chosen.as_deref() == Some(chosen)).map(|t| t.id)
    }

    /// A tab with this caller-chosen id whose browser is away (disconnected, or between relays).
    pub fn away_tab_by_chosen(&self, chosen: &str) -> Option<i64> {
        self.reconnect_owners
            .values()
            .find(|k| k.chosen.as_deref() == Some(chosen))
            .map(|k| k.tab)
            .or_else(|| self.restorable.values().find(|r| r.chosen.as_deref() == Some(chosen)).map(|r| r.tab))
    }

    /// Marks a chosen id as being opened, unless another call is doing that (or it is attached already).
    pub fn reserve_chosen(&mut self, chosen: &str) -> bool {
        self.calls.reserved_chosen.retain(|_, at| at.elapsed() < Duration::from_secs(120));
        if self.tab_by_chosen(chosen).is_some() {
            return false;
        }
        self.calls.reserved_chosen.insert(chosen.to_string(), Instant::now()).is_none()
    }

    pub fn release_chosen(&mut self, chosen: &str) {
        self.calls.reserved_chosen.remove(chosen);
    }

    /// A chosen id is opening (a `tabs new` is between its check and its tab being attached).
    pub fn chosen_reserved(&self, chosen: &str) -> bool {
        self.calls.reserved_chosen.get(chosen).is_some_and(|at| at.elapsed() < Duration::from_secs(120))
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
        let taken: HashSet<String> = self.known.iter().filter(|(k, _)| *k != key).map(|(_, v)| v.id.clone()).collect();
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

    pub fn handoff_for_tab(&self, tab: i64) -> Option<&Handoff> {
        self.handoffs.get(&tab)
    }

    /// A call is running in the tab.
    pub fn tab_call_busy(&self, tab: i64) -> bool {
        self.calls.running.values().any(|c| c.tabs.contains(&tab)) || self.calls.chosen.values().any(|held| *held == tab)
    }

    /// A call is running in the tab, or a capture or recording.
    pub fn tab_busy(&self, tab: i64) -> bool {
        self.tabs.get(&tab).is_some_and(|t| !t.busy_keys.is_empty()) || self.tab_call_busy(tab)
    }

    /// Background work or another call is using the tab. The chosen-id hold a running call takes on its own tab is
    /// not counted, so a tool can still decide whether that tab is idle.
    pub fn tab_work_busy(&self, tab: i64) -> bool {
        self.tabs.get(&tab).is_some_and(|t| !t.busy_keys.is_empty()) || self.calls.running.values().any(|call| call.tabs.contains(&tab))
    }

    pub fn busy(&self) -> bool {
        !self.calls.running.is_empty() || self.tabs.values().any(|t| !t.busy_keys.is_empty())
    }

    /// Remembers a tab that went away, and why.
    pub fn remember_gone(&mut self, tab: i64, chosen: Option<String>, why: String, state: Arc<TabState>) {
        self.gone.retain(|g| g.tab != tab);
        self.gone.push_back(GoneTab { tab, chosen, why, state });
        while self.gone.len() > GONE_KEPT {
            self.gone.pop_front();
        }
    }

    pub fn gone_tab(&self, tab: i64) -> Option<&GoneTab> {
        self.gone.iter().rev().find(|g| g.tab == tab)
    }

    /// The newest gone tab that had this caller-chosen id.
    pub fn gone_tab_by_chosen(&self, chosen: &str) -> Option<&GoneTab> {
        self.gone.iter().rev().find(|g| g.chosen.as_deref() == Some(chosen))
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
                tabs: HashMap::new(),
                calls: CallTracker::default(),
                handoffs: HashMap::new(),
                handoff_event_seq: 0,
                handoff_events: VecDeque::new(),
                reconnect_owners: HashMap::new(),
                restorable: HashMap::new(),
                gone: VecDeque::new(),
                tombstones: HashMap::new(),
                handshake: HandshakeStats::default(),
                presented: HashMap::new(),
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

    /// Sends a tab command pinned to `link` so a replacement socket can never receive a stale call or lose its tab.
    pub(crate) async fn ext_tab_on(
        &self,
        link: &Arc<Link>,
        tab: i64,
        local: i64,
        method: &str,
        mut params: Value,
    ) -> Result<Value, RpcError> {
        if !self.st().is_current_link(link) {
            return Err(RpcError::NotConnected(NOT_CONNECTED.into()));
        }
        params["tabId"] = local.into();
        let result = self.ext_link_raw(link, method, params, None).await;
        if matches!(result, Err(RpcError::Wire { kind: WireError::MissingTab, .. })) {
            self.me().forget_missing_tab_on(link, tab, method);
        }
        result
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
        let Some((link, local)) = self.extension_target(tab)? else {
            return Err(RpcError::remote(format!("Tab {tab} is not a CDP extension tab")));
        };
        self.debugger_on(&link, tab, local, session, method, params, timeout).await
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
        let top_level_navigate = method == "Page.navigate" && session.is_none() && params.get("frameId").is_none();
        let mut wire = json!({ "tabId": local, "method": method, "params": if params.is_null() { json!({}) } else { params } });
        if let Some(session) = session { wire["sessionId"] = session.into(); }
        // Validate the link/epoch fence and enqueue under one `State` lock so a concurrent replacement cannot slip in.
        let (sent_epoch, call) = {
            let st = self.st();
            if !st.is_current_link(link) { return Err(RpcError::NotConnected(NOT_CONNECTED.into())); }
            let epoch = match expected_epoch {
                Some(epoch) if !crate::observe::same_extension_attachment(&st, link, tab, local, epoch) => {
                    return Err(RpcError::Closed { message: format!("Tab {tab} attachment changed before {method}"), cause: crate::link::CloseCause::TargetClosed, interrupted: false });
                }
                Some(epoch) => Some(epoch),
                None => st.tabs.get(&tab).filter(|_| st.local_tab_for(link, tab).is_none_or(|cur| cur == local)).map(|t| t.attachment_epoch),
            };
            (epoch, link.enqueue("debugger.sendCommand", wire, None)?)
        };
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

    /// Waits until `ready` holds (re-checked whenever browsers change) or `limit` passes.
    pub async fn wait_until(&self, limit: Duration, ready: impl Fn(&State) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready(&self.st()) {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return ready(&self.st());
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
            let mut entries: Vec<PersistedTab> = st
                .tabs
                .values()
                // A direct tab's context id doesn't outlive its session, so a later relay can't give it back.
                .filter(|t| !t.closing && !t.is_direct())
                .map(|t| PersistedTab {
                    tab: t.id,
                    local_tab: st.local_tab_id(t.id).filter(|&local| local != t.id || t.id >= SYNTHETIC_TAB_BASE),
                    target_id: t.target_id.clone(),
                    browser_key: t.link_key.clone(),
                    opener: t.opener,
                    options: t.options.clone(),
                    created_at: t.created_at.clone(),
                    chosen: t.chosen.clone(),
                    lent: t.owner == Owner::User,
                })
                .collect();
            entries.extend(st.reconnect_owners.iter().map(|(target, k)| PersistedTab {
                tab: k.tab,
                local_tab: st.local_tab_id(k.tab).filter(|&local| local != k.tab || k.tab >= SYNTHETIC_TAB_BASE),
                target_id: target.clone(),
                browser_key: k.browser.clone(),
                opener: k.opener,
                options: k.options.clone(),
                created_at: k.created_at.clone(),
                chosen: k.chosen.clone(),
                lent: k.owner == Owner::User,
            }));
            entries.extend(st.restorable.values().cloned());
            entries.sort_by_key(|e| e.tab);
            entries.dedup_by(|a, b| a.target_id == b.target_id);
            entries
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
        !st.handoffs.contains_key(&tab)
            && st.tabs.get(&tab).is_some_and(|entry| !entry.closing && !entry.options.read_only && entry.extension().is_some())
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

pub fn protected_ui_message(tab: i64, url: &str, ext_id: Option<&str>, next: NextStep) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    let who = match ext_id {
        Some(id) => format!("extension {id}; a password manager or passkey prompt, maybe"),
        None => "a password manager or passkey prompt, maybe".to_string(),
    };
    let step = next.clause();
    format!(
        "Another extension's popup ({who}) is covering the page in tab {tab}{page}, and Chrome blocks browse from the tab while it's open. Use the handoff tool if the user needs to complete it (such as a passkey or sign-in), or press Escape (without a ref or selector) to dismiss an unwanted autofill popup{step}: when that Escape dismisses a popup, the page doesn't receive it. The tab is still yours."
    )
}

pub fn unattachable_message(tab: i64, url: &str) -> String {
    let page = if url.is_empty() { String::new() } else { format!(" ({})", crate::protocol::short_url(url)) };
    format!(
        "Tab {tab} is stuck on a Chrome error page{page}: its last load failed (blocked by the browser or another extension), and Chrome doesn't let browse into that page. Close it with the tabs tool and open another with navigate (without tab). A tab the user lent has to be navigated by the user."
    )
}

#[cfg(test)]
pub use browse_core::wire_error::NAVIGATE_DETACHED_PREFIX as NAVIGATE_DETACHED;

pub fn navigate_detached_message(url: &str) -> String {
    let page = if url.is_empty() { String::new() } else { format!(", leaving it at {}", crate::protocol::short_url(url)) };
    format!(
        "Chrome detached browse from the tab while it navigated{page}: another extension or Chrome itself probably blocked the page (an extension's block page or a Chrome error page). Try another URL, or ask the user what blocks this one."
    )
}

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
