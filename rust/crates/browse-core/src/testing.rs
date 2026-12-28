//! Shared test helpers (single-tab `Browser` double and live-browser discovery) behind the `testing` Cargo feature.

use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;

use crate::{Browser, HandoffResult, TabDriver, TabId, TabInfo, TabOptions, TabState};

/// A single-tab `Browser` test double (tab 1) with configurable flags for unit and live-driver tests.
pub struct SingleTabBrowser {
    pub driver: Arc<dyn TabDriver>,
    pub state: Arc<TabState>,
    pub human: bool,
    pub read_only: bool,
    pub connected_locally: bool,
    pub labs: bool,
    pub busy: Arc<Mutex<HashMap<String, bool>>>,
}

impl SingleTabBrowser {
    pub fn new(driver: Arc<dyn TabDriver>) -> Self {
        Self {
            driver,
            state: Arc::new(TabState::default()),
            human: true,
            read_only: false,
            connected_locally: false,
            labs: false,
            busy: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_state(mut self, state: Arc<TabState>) -> Self {
        self.state = state;
        self
    }

    pub fn with_human(mut self, human: bool) -> Self {
        self.human = human;
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_connected_locally(mut self, connected_locally: bool) -> Self {
        self.connected_locally = connected_locally;
        self
    }

    pub fn with_labs(mut self, labs: bool) -> Self {
        self.labs = labs;
        self
    }

    pub fn with_busy(mut self, busy: Arc<Mutex<HashMap<String, bool>>>) -> Self {
        self.busy = busy;
        self
    }
}

#[async_trait]
impl Browser for SingleTabBrowser {
    async fn open_tab(&self, _url: Option<&str>, _options: &TabOptions) -> anyhow::Result<TabInfo> {
        anyhow::bail!("not in tests")
    }

    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
        let mut info = TabInfo::simple(1);
        info.options.read_only = self.read_only;
        Ok(vec![info])
    }

    async fn close_tab(&self, _tab: TabId) -> anyhow::Result<()> {
        Ok(())
    }

    async fn tab_driver(&self, _tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
        Ok(self.driver.clone())
    }

    async fn state(&self, _tab: TabId) -> anyhow::Result<Arc<TabState>> {
        Ok(self.state.clone())
    }

    async fn handoff(&self, _tab: TabId, _message: &str) -> anyhow::Result<HandoffResult> {
        anyhow::bail!("not in tests")
    }

    async fn human_input(&self, _tab: TabId) -> bool {
        self.human
    }

    async fn connected_locally(&self, _tab: TabId) -> bool {
        self.connected_locally
    }

    async fn lab_enabled(&self, _tab: TabId, _lab: &str) -> bool {
        self.labs
    }

    async fn read_only(&self, _tab: TabId) -> bool {
        self.read_only
    }

    fn set_busy(&self, _tab: TabId, key: &str, busy: bool) {
        self.busy.lock().unwrap().insert(key.to_string(), busy);
    }
}

const TEST_PORT_START: u16 = 20_000;
const TEST_PORT_COUNT: u16 = 10_000;

struct PortAllocator {
    next: u16,
    used: HashSet<u16>,
}

impl PortAllocator {
    fn new(start: u16) -> Self {
        Self { next: start % TEST_PORT_COUNT, used: HashSet::new() }
    }

    fn allocate(&mut self, mut can_bind: impl FnMut(u16) -> bool, mut fallback: impl FnMut() -> u16) -> u16 {
        for _ in 0..TEST_PORT_COUNT {
            let port = TEST_PORT_START + self.next;
            self.next = (self.next + 1) % TEST_PORT_COUNT;
            if self.used.contains(&port) {
                continue;
            }
            if can_bind(port) {
                self.used.insert(port);
                return port;
            }
        }
        for _ in 0..1024 {
            let port = fallback();
            if self.used.insert(port) {
                return port;
            }
        }
        panic!("no unused loopback TCP port available");
    }
}

/// Picks a loopback TCP port that is free right now and has not been handed out earlier in this process.
///
/// Draws from `20_000..30_000` (above browse's `19988..19997` defaults and below the OS ephemeral ranges on Linux,
/// macOS, and Windows) starting at a random offset, so neither `bind(0)` nor outgoing `connect()` calls in sibling
/// tests collide with it. Falls back to `127.0.0.1:0` (still deduplicated) only if the whole range is unavailable.
pub fn free_port() -> u16 {
    static PORTS: OnceLock<Mutex<PortAllocator>> = OnceLock::new();
    let mutex = PORTS.get_or_init(|| {
        let start = u16::from_le_bytes(crate::rand::random_bytes::<2>());
        Mutex::new(PortAllocator::new(start))
    });
    let mut state = mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    state.allocate(
        |port| TcpListener::bind(("127.0.0.1", port)).is_ok(),
        || TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port").local_addr().unwrap().port(),
    )
}

/// How long live-browser tests wait for Chromium to print its DevTools WebSocket URL.
///
/// Cold concurrent launches on CI runners can spend ~20 s paging in the binary before emitting stderr, so 30 s is too
/// tight.
pub const CHROMIUM_LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Chromium flags shared by live-browser test launchers to skip OS keyring/D-Bus probes and background traffic.
pub const CHROMIUM_EXTRA_ARGS: &[&str] = &[
    "--password-store=basic",
    "--disable-background-networking",
    "--disable-component-update",
];

/// Formats why a spawned browser never announced its debugging endpoint (timeout vs EOF, plus `try_wait` status).
pub fn launch_failure_reason(
    timed_out: bool,
    timeout: Duration,
    status: std::io::Result<Option<std::process::ExitStatus>>,
) -> String {
    let state = match status {
        Ok(Some(status)) => format!("exited with {status}"),
        Ok(None) => "still running".to_string(),
        Err(error) => format!("status unknown: {error}"),
    };
    if timed_out {
        format!("timed out after {}s ({state})", timeout.as_secs())
    } else {
        format!("stderr closed ({state})")
    }
}

/// A discovered Chromium executable and whether it is the standalone headless shell.
#[derive(Clone, Debug)]
pub struct ChromiumBinary {
    pub path: PathBuf,
    pub headless_shell: bool,
}

/// Whether tests are running in CI (`CI` is set and not empty, `0`, or `false`).
pub fn in_ci() -> bool {
    std::env::var_os("CI").is_some_and(|raw| {
        let value = raw.to_string_lossy();
        let value = value.trim();
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// Whether a live-browser test must fail instead of skipping when its browser is missing or fails to start.
pub fn browser_required(env_var: &str) -> bool {
    std::env::var_os(env_var).is_some() || in_ci()
}

/// Where Playwright keeps its browsers on this OS.
fn playwright_caches() -> Vec<PathBuf> {
    let mut caches = Vec::new();
    if let Some(path) = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH") {
        caches.push(PathBuf::from(path));
    }
    if let Some(home) = crate::files::home_dir() {
        caches.push(home.join("Library/Caches/ms-playwright"));
        caches.push(home.join(".cache/ms-playwright"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        caches.push(PathBuf::from(local).join("ms-playwright"));
    }
    caches
}

/// `<cache>/<prefix><revision>/<one of inner>`, newest revision first.
fn playwright_builds(prefix: &str, inner: &[&str]) -> Vec<PathBuf> {
    let mut found: Vec<(u64, PathBuf)> = Vec::new();
    for cache in playwright_caches() {
        let Ok(entries) = std::fs::read_dir(&cache) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(revision) = name.strip_prefix(prefix).and_then(|r| r.parse::<u64>().ok()) else { continue };
            for path in inner {
                let candidate = entry.path().join(path);
                if candidate.is_file() {
                    found.push((revision, candidate));
                }
            }
        }
    }
    found.sort_by_key(|(revision, _)| std::cmp::Reverse(*revision));
    found.into_iter().map(|(_, path)| path).collect()
}

/// Finds a Chromium executable for live tests and whether it is the standalone headless shell.
///
/// Order: `BROWSE_TEST_CHROME`, newest Playwright `chromium-*` build, standard macOS/Windows installs, `PATH`, then
/// newest Playwright `chromium_headless_shell-*` build.
pub fn chromium_binary() -> Option<ChromiumBinary> {
    if let Some(path) = std::env::var_os("BROWSE_TEST_CHROME") {
        let path = PathBuf::from(path);
        let headless_shell = path.file_name().is_some_and(|n| n.to_string_lossy().contains("headless-shell"));
        return Some(ChromiumBinary { path, headless_shell });
    }
    let testing = playwright_builds(
        "chromium-",
        &[
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
            "chrome-linux64/chrome",
            "chrome-linux/chrome",
            "chrome-win64/chrome.exe",
            "chrome-win/chrome.exe",
        ],
    );
    if let Some(path) = testing.into_iter().next() {
        return Some(ChromiumBinary { path, headless_shell: false });
    }
    let system = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    if let Some(path) = system.iter().map(PathBuf::from).find(|p| p.is_file()) {
        return Some(ChromiumBinary { path, headless_shell: false });
    }
    let names: &[&str] = if cfg!(windows) {
        &["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "chrome"]
    } else {
        &["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]
    };
    if let Some(path) = crate::sys::first_on_path(names) {
        return Some(ChromiumBinary { path, headless_shell: false });
    }
    let shell = playwright_builds(
        "chromium_headless_shell-",
        &[
            "chrome-headless-shell-mac-arm64/chrome-headless-shell",
            "chrome-headless-shell-mac-x64/chrome-headless-shell",
            "chrome-headless-shell-linux64/chrome-headless-shell",
            "chrome-headless-shell-win64/chrome-headless-shell.exe",
        ],
    );
    shell.into_iter().next().map(|path| ChromiumBinary { path, headless_shell: true })
}

/// Finds a Firefox executable for live tests: `BROWSE_TEST_FIREFOX`, standard macOS/Windows installs, then `PATH`.
pub fn firefox_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BROWSE_TEST_FIREFOX") {
        return Some(PathBuf::from(path));
    }
    let system = [
        "/Applications/Firefox.app/Contents/MacOS/firefox",
        r"C:\Program Files\Mozilla Firefox\firefox.exe",
        r"C:\Program Files (x86)\Mozilla Firefox\firefox.exe",
    ];
    if let Some(path) = system.iter().map(PathBuf::from).find(|p| p.is_file()) {
        return Some(path);
    }
    crate::sys::first_on_path(&["firefox"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_port_returns_distinct_ports_concurrently() {
        let ports: Vec<u16> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| (0..8).map(|_| free_port()).collect::<Vec<_>>()))
                .collect();
            handles.into_iter().flat_map(|handle| handle.join().unwrap()).collect()
        });
        assert_eq!(ports.len(), 64);
        let unique: HashSet<u16> = ports.iter().copied().collect();
        assert_eq!(unique.len(), 64, "duplicate ports returned: {ports:?}");
    }

    #[test]
    fn port_allocator_prefers_range_and_deduplicates_fallback() {
        let mut allocator = PortAllocator::new(TEST_PORT_COUNT - 1);
        let preferred = TEST_PORT_START..TEST_PORT_START + TEST_PORT_COUNT;
        let available = [TEST_PORT_START + TEST_PORT_COUNT - 1, TEST_PORT_START + 1];
        let mut fallback_ports = [TEST_PORT_START + 1, 45_000, 45_000, 45_001].into_iter();

        let first = allocator.allocate(
            |port| {
                assert!(preferred.contains(&port), "probed port {port} outside {preferred:?}");
                available.contains(&port)
            },
            || panic!("unexpected fallback while preferred ports remain"),
        );
        assert_eq!(first, TEST_PORT_START + TEST_PORT_COUNT - 1);

        let second = allocator.allocate(
            |port| {
                assert!(preferred.contains(&port), "probed port {port} outside {preferred:?}");
                assert_ne!(port, first, "re-probed already allocated port");
                available.contains(&port)
            },
            || panic!("unexpected fallback while preferred ports remain"),
        );
        assert_eq!(second, TEST_PORT_START + 1);

        let mut probed = 0usize;
        let third = allocator.allocate(
            |port| {
                assert!(preferred.contains(&port), "probed port {port} outside {preferred:?}");
                probed += 1;
                available.contains(&port)
            },
            || fallback_ports.next().expect("fallback port"),
        );
        assert_eq!(probed, usize::from(TEST_PORT_COUNT) - 2);
        assert_eq!(third, 45_000);

        let fourth = allocator.allocate(|_| false, || fallback_ports.next().expect("fallback port"));
        assert_eq!(fourth, 45_001);
    }
}
