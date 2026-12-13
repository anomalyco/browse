//! Shared single-tab `Browser` test double behind the `testing` Cargo feature.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::{
    Browser, DownloadResult, HandoffResult, InFlightDownload, TabDriver, TabId, TabInfo, TabOptions, TabState,
};

#[derive(Default)]
struct DownloadBook {
    seq: u64,
    completed: Vec<DownloadResult>,
    inflight: Vec<InFlightDownload>,
}

/// In-memory download queue for `SingleTabBrowser` tests across capture, page, and script crates.
pub struct TestDownloads {
    book: Mutex<DownloadBook>,
    notify: watch::Sender<u64>,
}

impl Default for TestDownloads {
    fn default() -> Self {
        let (notify, _) = watch::channel(0);
        Self { book: Mutex::new(DownloadBook::default()), notify }
    }
}

impl TestDownloads {
    pub fn start(&self, item: InFlightDownload) {
        let mut book = self.book.lock().unwrap();
        if !book.inflight.iter().any(|existing| existing.id == item.id) {
            book.inflight.push(item);
        }
        let next = self.notify.borrow().wrapping_add(1);
        let _ = self.notify.send(next);
    }

    /// Appends a finished download (assigning the next monotonic `seq` if `result.seq == 0`) and wakes waiters.
    pub fn finish(&self, mut result: DownloadResult) -> DownloadResult {
        let mut book = self.book.lock().unwrap();
        book.inflight.retain(|item| item.id != result.id);
        book.seq += 1;
        if result.seq == 0 {
            result.seq = book.seq;
        } else {
            book.seq = book.seq.max(result.seq);
        }
        book.completed.push(result.clone());
        let next = self.notify.borrow().wrapping_add(1);
        let _ = self.notify.send(next);
        result
    }

    pub fn since(&self, after_seq: u64) -> (u64, Vec<DownloadResult>, Vec<InFlightDownload>) {
        let book = self.book.lock().unwrap();
        let finished = book.completed.iter().filter(|d| d.seq > after_seq).cloned().collect();
        (book.seq, finished, book.inflight.clone())
    }

    pub fn has_activity(&self, after_seq: u64) -> bool {
        let book = self.book.lock().unwrap();
        !book.inflight.is_empty() || book.completed.iter().any(|d| d.seq > after_seq)
    }

    pub async fn wait_for(&self, after_seq: u64, timeout: Duration) -> Option<DownloadResult> {
        let mut rx = self.notify.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(found) = {
                let book = self.book.lock().unwrap();
                book.completed.iter().find(|d| d.seq > after_seq).cloned()
            } {
                return Some(found);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => return None,
            }
        }
    }
}

/// A single-tab `Browser` test double (tab 1) with configurable flags for unit and live-driver tests.
pub struct SingleTabBrowser {
    pub driver: Arc<dyn TabDriver>,
    pub state: Arc<TabState>,
    pub human: bool,
    pub read_only: bool,
    pub connected_locally: bool,
    pub labs: bool,
    pub busy: Arc<Mutex<HashMap<String, bool>>>,
    pub downloads: Arc<TestDownloads>,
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
            downloads: Arc::new(TestDownloads::default()),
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

    pub fn with_downloads(mut self, downloads: Arc<TestDownloads>) -> Self {
        self.downloads = downloads;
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

    async fn downloads_since(&self, _tab: TabId, after_seq: u64) -> (u64, Vec<DownloadResult>, Vec<InFlightDownload>) {
        self.downloads.since(after_seq)
    }

    async fn wait_for_download(
        &self,
        _tab: TabId,
        after_seq: u64,
        timeout: Duration,
    ) -> anyhow::Result<Option<DownloadResult>> {
        Ok(self.downloads.wait_for(after_seq, timeout).await)
    }

    async fn has_download_activity(&self, _tab: TabId, after_seq: u64) -> bool {
        self.downloads.has_activity(after_seq)
    }
}