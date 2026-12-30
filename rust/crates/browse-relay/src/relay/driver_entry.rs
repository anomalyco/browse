//! A browser the relay drives directly, and the window ids it hands out for that browser's tabs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
    /// Whose tables its tabs live in.
    pub(crate) owner: super::panes::TabOwner,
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
            adopting: Mutex::default(),
            windows: Mutex::new(DirectWindows::default()),
            open_lock: tokio::sync::Mutex::new(()),
            driver,
            owner: super::panes::TabOwner::Shared,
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
