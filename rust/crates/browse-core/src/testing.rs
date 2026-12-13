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
    start_seq: u64,
    cleared_epoch: u64,
    completed: Vec<(u64, DownloadResult)>,
    inflight: Vec<(u64, InFlightDownload)>,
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
        if !book.inflight.iter().any(|(_, existing)| existing.id == item.id) {
            book.start_seq += 1;
            let s = book.start_seq;
            book.inflight.push((s, item));
        }
        let next = self.notify.borrow().wrapping_add(1);
        let _ = self.notify.send(next);
    }

    /// Appends a finished download (assigning the next monotonic `seq` if `result.seq == 0`) and wakes waiters.
    pub fn finish(&self, mut result: DownloadResult) -> DownloadResult {
        let mut book = self.book.lock().unwrap();
        let started_seq = if let Some(pos) = book.inflight.iter().position(|(_, item)| item.id == result.id) {
            book.inflight.remove(pos).0
        } else {
            book.start_seq += 1;
            book.start_seq
        };
        book.seq += 1;
        if result.seq == 0 {
            result.seq = book.seq;
        } else {
            book.seq = book.seq.max(result.seq);
        }
        book.completed.push((started_seq, result.clone()));
        let next = self.notify.borrow().wrapping_add(1);
        let _ = self.notify.send(next);
        result
    }

    pub fn clear_inflight(&self) {
        let mut book = self.book.lock().unwrap();
        book.inflight.clear();
        book.cleared_epoch = book.cleared_epoch.wrapping_add(1);
        let next = self.notify.borrow().wrapping_add(1);
        let _ = self.notify.send(next);
    }

    pub fn start_seq(&self) -> u64 {
        self.book.lock().unwrap().start_seq
    }

    pub fn since(&self, after_seq: u64) -> (u64, Vec<DownloadResult>, Vec<InFlightDownload>) {
        let book = self.book.lock().unwrap();
        let finished = book.completed.iter().filter(|(_, d)| d.seq > after_seq).map(|(_, d)| d.clone()).collect();
        let inflight = book.inflight.iter().map(|(_, d)| d.clone()).collect();
        (book.seq, finished, inflight)
    }

    pub fn started_since(&self, after_start_seq: u64) -> (Vec<DownloadResult>, Vec<InFlightDownload>) {
        let book = self.book.lock().unwrap();
        let finished = book.completed.iter().filter(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()).collect();
        let inflight = book.inflight.iter().filter(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()).collect();
        (finished, inflight)
    }

    pub fn has_activity(&self, after_start_seq: u64) -> bool {
        let book = self.book.lock().unwrap();
        book.inflight.iter().any(|(s, _)| *s > after_start_seq)
            || book.completed.iter().any(|(s, _)| *s > after_start_seq)
    }

    pub async fn wait_for(&self, after_seq: u64, timeout: Duration) -> Option<DownloadResult> {
        let initial_cleared = self.book.lock().unwrap().cleared_epoch;
        let mut rx = self.notify.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let book = self.book.lock().unwrap();
                if let Some(found) = book.completed.iter().find(|(_, d)| d.seq > after_seq).map(|(_, d)| d.clone()) {
                    return Some(found);
                }
                if book.cleared_epoch != initial_cleared {
                    return None;
                }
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

    pub async fn wait_for_started_since(&self, after_start_seq: u64, timeout: Duration) -> Option<DownloadResult> {
        let initial_cleared = self.book.lock().unwrap().cleared_epoch;
        let mut rx = self.notify.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let book = self.book.lock().unwrap();
                if let Some(found) = book.completed.iter().find(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()) {
                    return Some(found);
                }
                if book.cleared_epoch != initial_cleared {
                    return None;
                }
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

    async fn download_start_seq(&self, _tab: TabId) -> u64 {
        self.downloads.start_seq()
    }

    async fn downloads_started_since(
        &self,
        _tab: TabId,
        after_start_seq: u64,
    ) -> (Vec<DownloadResult>, Vec<InFlightDownload>) {
        self.downloads.started_since(after_start_seq)
    }

    async fn wait_for_download_started_since(
        &self,
        _tab: TabId,
        after_start_seq: u64,
        timeout: Duration,
    ) -> anyhow::Result<Option<DownloadResult>> {
        Ok(self.downloads.wait_for_started_since(after_start_seq, timeout).await)
    }

    async fn has_download_activity(&self, _tab: TabId, after_start_seq: u64) -> bool {
        self.downloads.has_activity(after_start_seq)
    }
}