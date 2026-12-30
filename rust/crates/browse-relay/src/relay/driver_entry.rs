//! State for a browser the relay drives directly (WebDriver BiDi, Firefox WebExtension, or `in-app`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// In-memory visibility scope for a tab, its `GoneTab` tombstone, and its `HandoffEvent`s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TabScope {
    /// Visible to every caller (Chrome extension, Firefox, WebDriver BiDi).
    #[default]
    Shared,
    /// Visible only to an OpenCode caller whose live Desktop-synced session resolves to this root ID.
    Scoped(String),
}

fn has_scheme_prefix(url: &str, prefix: &str) -> bool {
    url.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Whether `url` uses OpenCode Desktop's internal isolated preview scheme (`oc-preview://`).
pub(crate) fn is_oc_preview_url(url: &str) -> bool {
    has_scheme_prefix(url, "oc-preview://")
}

/// Whether `url` is a scrubbed display URL for an in-app preview (`file://`, `workspace://`, `artifact://`).
fn is_scrubbed_preview_url(url: &str) -> bool {
    has_scheme_prefix(url, "file://") || has_scheme_prefix(url, "workspace://") || has_scheme_prefix(url, "artifact://")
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

/// A browser the relay drives directly (`POST /drivers/connect`, `/firefox-extension`, or `/in-app`),
/// next to the extension's links.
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

    /// The current caller's resolved root session ID when this is `in-app` and the caller's session
    /// is currently synced as open in OpenCode Desktop.
    pub(crate) fn caller_root(&self) -> Option<String> {
        if !self.is_in_app() {
            return None;
        }
        let session_id = crate::serve::caller_session_id()?;
        let state = self.in_app_sessions.as_ref()?.read().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return None;
        }
        state.sessions.get(&session_id).cloned()
    }

    /// Whether the current caller may see and target this driver (`in-app` requires an OpenCode
    /// session currently synced as open in OpenCode Desktop; fails closed when empty).
    pub fn visible_to_caller(&self) -> bool {
        !self.is_in_app() || self.caller_root().is_some()
    }

    /// Whether the current caller may see and use a tab with `scope` on this driver.
    /// For `in-app`, requires `TabScope::Scoped(root)` matching the caller's live root (fails closed on `Shared`).
    pub(crate) fn tab_visible_to_caller(&self, scope: &TabScope) -> bool {
        if !self.is_in_app() {
            return matches!(scope, TabScope::Shared);
        }
        match scope {
            TabScope::Shared => false,
            TabScope::Scoped(root) => self.caller_root().as_deref() == Some(root.as_str()),
        }
    }

    /// Whether an in-app tab should keep its current scrubbed preview display URL (`file://`,
    /// `workspace://`, `artifact://`) instead of replacing it with `oc-preview://`. Never pins `http(s)://`.
    pub(crate) fn keeps_display_url(&self, current: &str, incoming: &str) -> bool {
        self.is_in_app() && is_oc_preview_url(incoming) && is_scrubbed_preview_url(current)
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
