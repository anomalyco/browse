//! State for a browser the relay drives directly (WebDriver BiDi, Firefox WebExtension, or an embedded host).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

use browse_core::{ScopeId, UrlSource};

use crate::serve::Caller;

/// In-memory visibility scope for a tab, its `GoneTab` tombstone, and its `HandoffEvent`s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TabScope {
    /// Visible to every caller (Chrome extension, Firefox, WebDriver BiDi).
    #[default]
    Shared,
    /// Visible only to an OpenCode caller whose live embedded-host session resolves to this scope.
    Scoped(ScopeId),
}

/// Priority tier of the best browser currently available to a caller (higher wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BrowserTier {
    None,
    EmbeddedFallback,
    ExternalDirect,
    Extension,
    Preferred,
}

/// Closed ADT distinguishing how a direct browser is hosted and governed.
pub(crate) enum DriverKind {
    /// Standalone WebDriver BiDi browser (`POST /drivers/connect`).
    Bidi,
    /// Paired Firefox WebExtension (`/firefox-extension`).
    FirefoxWebExt,
    /// Local-token-authenticated embedded host browser (`/in-app`).
    Embedded {
        transport: Weak<crate::in_app::InAppTransport>,
        sessions: Arc<RwLock<crate::in_app::InAppSessions>>,
        url_source: UrlSource,
        allow_file_urls: bool,
    },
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

/// A browser the relay drives directly, next to the extension's links.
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
    pub(crate) kind: DriverKind,
    /// The window ids `tabs` shows for its tabs, and the window agent tabs were put in (the "separate" setting).
    pub(crate) windows: Mutex<DirectWindows>,
    /// Serializes choosing and making the separate agent window, so two tabs opened at once share one window.
    pub(crate) open_lock: tokio::sync::Mutex<()>,
    pub(crate) connected: AtomicBool,
    pub(crate) pump: Mutex<Option<tokio::task::AbortHandle>>,
    /// Targets being attached to as popups or lent tabs, not registered yet: a browser can announce a tab twice
    /// (Firefox does for a popup without an opener once it's subscribed to), and the second must not adopt it again.
    pub(crate) adopting: Mutex<HashSet<String>>,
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
        kind: DriverKind,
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
            kind,
            connected: AtomicBool::new(true),
            pump: Mutex::new(None),
            adopting: Mutex::default(),
            windows: Mutex::new(DirectWindows::default()),
            open_lock: tokio::sync::Mutex::new(()),
            driver,
        }
    }

    pub(crate) fn begin_adopt(&self, target: &str) -> bool {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(target.to_string())
    }

    pub(crate) fn adopting_has(&self, target: &str) -> bool {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(target)
    }

    pub(crate) fn end_adopt(&self, target: &str) {
        self.adopting.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(target);
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Whether this driver is an embedded host browser (manages its own socket and session-scoped visibility).
    pub(crate) fn is_embedded(&self) -> bool {
        matches!(self.kind, DriverKind::Embedded { .. })
    }

    /// Whether this driver may open/navigate to `file://` URLs (the host confines them itself).
    pub fn allows_file_urls(&self) -> bool {
        matches!(self.kind, DriverKind::Embedded { allow_file_urls: true, .. })
    }

    /// Authoritative source for this driver's displayed tab URLs.
    pub(crate) fn url_source(&self) -> UrlSource {
        match self.kind {
            DriverKind::Embedded { url_source, .. } => url_source,
            DriverKind::Bidi | DriverKind::FirefoxWebExt => UrlSource::LocationHref,
        }
    }

    /// The caller's resolved scope when this is an embedded driver and the caller's session is live in it.
    pub(crate) fn caller_scope(&self, caller: &Caller) -> Option<ScopeId> {
        let DriverKind::Embedded { sessions, .. } = &self.kind else { return None };
        let session_id = caller.session_id()?;
        let state = sessions.read().unwrap_or_else(|p| p.into_inner());
        (!state.closed).then(|| state.sessions.get(session_id).cloned()).flatten()
    }

    /// Whether `caller` may see and target this driver (embedded drivers fail closed when empty).
    pub(crate) fn visible_to(&self, caller: &Caller) -> bool {
        match self.kind {
            DriverKind::Bidi | DriverKind::FirefoxWebExt => true,
            DriverKind::Embedded { .. } => self.caller_scope(caller).is_some(),
        }
    }

    /// Whether `caller` may see and use a tab with `scope` on this driver.
    /// Embedded tabs must be `TabScope::Scoped` matching the caller's live scope (fails closed on `Shared`).
    pub(crate) fn tab_visible_to(&self, caller: &Caller, scope: &TabScope) -> bool {
        match (&self.kind, scope) {
            (DriverKind::Bidi | DriverKind::FirefoxWebExt, TabScope::Shared) => true,
            (DriverKind::Embedded { .. }, TabScope::Scoped(expected)) => {
                self.caller_scope(caller).as_ref() == Some(expected)
            }
            _ => false,
        }
    }

    /// Whether an embedded host asked to be preferred as the default for its open sessions.
    pub(crate) fn prefer_in_app(&self) -> bool {
        let DriverKind::Embedded { sessions, .. } = &self.kind else { return false };
        let state = sessions.read().unwrap_or_else(|p| p.into_inner());
        !state.closed && state.prefer_in_app
    }

    /// Closes the embedded driver's bound WebSocket transport, if still alive.
    pub(crate) fn close_embedded(&self, code: u16, reason: &str) {
        if let DriverKind::Embedded { transport, .. } = &self.kind
            && let Some(transport) = transport.upgrade()
        {
            transport.close(code, reason);
        }
    }

    /// The embedded driver's bound transport, for tests.
    #[cfg(test)]
    pub(crate) fn embedded_transport(&self) -> Option<Arc<crate::in_app::InAppTransport>> {
        match &self.kind {
            DriverKind::Embedded { transport, .. } => transport.upgrade(),
            _ => None,
        }
    }

    /// The embedded driver's live session table, for tests.
    #[cfg(test)]
    pub(crate) fn embedded_sessions(&self) -> Option<&Arc<RwLock<crate::in_app::InAppSessions>>> {
        match &self.kind {
            DriverKind::Embedded { sessions, .. } => Some(sessions),
            _ => None,
        }
    }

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

    pub(crate) fn agent_window(&self) -> Option<String> {
        self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).agent_window.clone()
    }

    pub(crate) fn set_agent_window(&self, window: Option<String>) {
        self.windows.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).agent_window = window;
    }

    pub(crate) fn disconnect(&self) {
        self.connected.store(false, Ordering::SeqCst);
        if let Some(pump) = self.pump.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            pump.abort();
        }
    }
}
