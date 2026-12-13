//! Per-tab download tracking and verified copy into browse's private agent-files directory.
//!
//! The extension sends `downloads.started` and `downloads.completed` events over the authenticated WebSocket when the
//! user enables the `downloads` Labs toggle. Completed local downloads are copied via `browse_core::files::copy_verified`
//! into `downloads/<rand>-<safe_basename>` under the relay's `file_roots`; the browser's original `sourcePath` is never
//! stored in `DownloadResult` or returned in any error message.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::{DownloadResult, DownloadStatus, InFlightDownload, TabId, files};
use serde_json::Value;
use tokio::sync::watch;

const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_PER_TAB: usize = 50;
const RETRY_FLUSH_DELAY: Duration = Duration::from_millis(50);
const REMOTE_BROWSER_ERROR: &str =
    "Browser is connected remotely; browse can only copy downloads from a browser on this machine.";
const MISSING_SOURCE_ERROR: &str = "Browser did not report a saved file for the completed download.";

fn max_download_bytes() -> u64 {
    std::env::var("OPENCODE_BROWSER_MAX_DOWNLOAD_BYTES")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(DEFAULT_MAX_DOWNLOAD_BYTES)
}

struct TabDownloads {
    seq: u64,
    start_seq: u64,
    cleared_epoch: u64,
    version: u64,
    completed: VecDeque<(u64, DownloadResult)>,
    inflight: HashMap<String, (u64, InFlightDownload)>,
    notify: watch::Sender<u64>,
}

impl Default for TabDownloads {
    fn default() -> Self {
        let (notify, _) = watch::channel(0);
        Self {
            seq: 0,
            start_seq: 0,
            cleared_epoch: 0,
            version: 0,
            completed: VecDeque::new(),
            inflight: HashMap::new(),
            notify,
        }
    }
}

impl TabDownloads {
    fn bump(&mut self) {
        self.version = self.version.wrapping_add(1);
        let _ = self.notify.send(self.version);
    }
}

/// Shared per-tab store of in-flight and completed downloads for a relay instance.
#[derive(Default)]
pub struct Store {
    tabs: Mutex<HashMap<TabId, TabDownloads>>,
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a `downloads.started` event from the extension and wakes waiters on `tab`.
    pub fn on_started(&self, tab: TabId, params: &Value) {
        let Some(id) = params.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let suggested_filename = params
            .get("suggestedFilename")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let url = params.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);

        let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        let entry = tabs.entry(tab).or_default();
        let started_seq = if let Some((existing_seq, _)) = entry.inflight.get(id) {
            *existing_seq
        } else {
            entry.start_seq += 1;
            entry.start_seq
        };
        entry
            .inflight
            .insert(id.to_string(), (started_seq, InFlightDownload { id: id.to_string(), suggested_filename, url }));
        entry.bump();
    }

    /// Processes a `downloads.completed` event asynchronously so file I/O never blocks the WebSocket event loop.
    pub fn on_completed(self: Arc<Self>, tab: TabId, local: bool, file_roots: Vec<PathBuf>, params: Value) {
        tokio::spawn(async move {
            self.finish(tab, local, file_roots, params).await;
        });
    }

    async fn finish(&self, tab: TabId, local: bool, file_roots: Vec<PathBuf>, params: Value) {
        let Some(id) = params.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) else {
            return;
        };
        let raw_status = params.get("status").and_then(Value::as_str).unwrap_or("failed");
        let mut status = match raw_status {
            "completed" => DownloadStatus::Completed,
            "cancelled" => DownloadStatus::Cancelled,
            _ => DownloadStatus::Failed,
        };
        let suggested_filename = params
            .get("suggestedFilename")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();
        let source_path = params
            .get("sourcePath")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let mut bytes = params.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let expected_file_size = params.get("fileSize").and_then(Value::as_u64);
        let mime = params.get("mime").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let url = params.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let mut error = params.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        let mut path: Option<String> = None;

        if status == DownloadStatus::Completed {
            if !local {
                status = DownloadStatus::Failed;
                error = Some(REMOTE_BROWSER_ERROR.to_string());
            } else if let Some(source) = source_path {
                let safe = files::sanitize_download_name(&suggested_filename);
                let rel = format!("downloads/{}-{safe}", browse_core::rand::random_hex(6));
                let max_bytes = max_download_bytes();
                match copy_with_flush_retry(file_roots, source, rel, expected_file_size, max_bytes).await {
                    Ok((dest, copied)) => {
                        bytes = copied;
                        path = Some(dest.display().to_string());
                        error = None;
                    }
                    Err(err) => {
                        status = DownloadStatus::Failed;
                        path = None;
                        error = Some(err.to_string());
                    }
                }
            } else {
                status = DownloadStatus::Failed;
                error = Some(MISSING_SOURCE_ERROR.to_string());
            }
        }

        let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        let entry = tabs.entry(tab).or_default();
        let started_seq = entry.inflight.remove(&id).map(|(s, _)| s).unwrap_or_else(|| {
            entry.start_seq += 1;
            entry.start_seq
        });
        entry.seq += 1;
        let result = DownloadResult {
            id,
            seq: entry.seq,
            tab,
            status,
            suggested_filename,
            bytes,
            path,
            mime,
            url,
            error,
        };
        entry.completed.push_back((started_seq, result));
        while entry.completed.len() > MAX_PER_TAB {
            entry.completed.pop_front();
        }
        entry.bump();
    }

    /// Clears outstanding in-flight downloads for `tab_ids` (e.g. when Labs `downloads` is disabled or revoked)
    /// and wakes any waiters so subsequent actions are never blocked by stale state.
    pub fn clear_tabs(&self, tab_ids: &[TabId]) {
        let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        for &tab in tab_ids {
            if let Some(entry) = tabs.get_mut(&tab) {
                entry.inflight.clear();
                entry.cleared_epoch = entry.cleared_epoch.wrapping_add(1);
                entry.bump();
            }
        }
    }

    /// Monotonic download-start sequence number for `tab`.
    pub fn start_seq(&self, tab: TabId) -> u64 {
        let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        tabs.get(&tab).map_or(0, |entry| entry.start_seq)
    }

    /// Finished downloads on `tab` with `seq > after_seq`, plus the tab's current sequence number and in-flight downloads.
    pub fn since(&self, tab: TabId, after_seq: u64) -> (u64, Vec<DownloadResult>, Vec<InFlightDownload>) {
        let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = tabs.get(&tab) else {
            return (0, Vec::new(), Vec::new());
        };
        let finished = entry.completed.iter().filter(|(_, d)| d.seq > after_seq).map(|(_, d)| d.clone()).collect();
        let inflight = entry.inflight.values().map(|(_, d)| d.clone()).collect();
        (entry.seq, finished, inflight)
    }

    /// Completed and in-flight downloads on `tab` that started after `after_start_seq`.
    pub fn started_since(&self, tab: TabId, after_start_seq: u64) -> (Vec<DownloadResult>, Vec<InFlightDownload>) {
        let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = tabs.get(&tab) else {
            return (Vec::new(), Vec::new());
        };
        let finished = entry.completed.iter().filter(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()).collect();
        let inflight = entry.inflight.values().filter(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()).collect();
        (finished, inflight)
    }

    /// Whether any download started after `after_start_seq` is currently in flight or has finished on `tab`.
    pub fn has_activity(&self, tab: TabId, after_start_seq: u64) -> bool {
        let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        tabs.get(&tab).is_some_and(|entry| {
            entry.inflight.values().any(|(s, _)| *s > after_start_seq)
                || entry.completed.iter().any(|(s, _)| *s > after_start_seq)
        })
    }

    /// Waits up to `timeout` for a finished download on `tab` with `seq > after_seq`.
    pub async fn wait_for(&self, tab: TabId, after_seq: u64, timeout: Duration) -> Option<DownloadResult> {
        let (initial_cleared, mut rx) = {
            let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
            let entry = tabs.entry(tab).or_default();
            if let Some(found) = entry.completed.iter().find(|(_, d)| d.seq > after_seq).map(|(_, d)| d.clone()) {
                return Some(found);
            }
            (entry.cleared_epoch, entry.notify.subscribe())
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {
                    let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
                    let entry = tabs.get(&tab)?;
                    if let Some(found) = entry.completed.iter().find(|(_, d)| d.seq > after_seq).map(|(_, d)| d.clone()) {
                        return Some(found);
                    }
                    if entry.cleared_epoch != initial_cleared {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }

    /// Waits up to `timeout` for a download on `tab` that started after `after_start_seq` to finish.
    pub async fn wait_for_started_since(
        &self,
        tab: TabId,
        after_start_seq: u64,
        timeout: Duration,
    ) -> Option<DownloadResult> {
        let (initial_cleared, mut rx) = {
            let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
            let entry = tabs.entry(tab).or_default();
            if let Some(found) = entry.completed.iter().find(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()) {
                return Some(found);
            }
            (entry.cleared_epoch, entry.notify.subscribe())
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {
                    let tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
                    let entry = tabs.get(&tab)?;
                    if let Some(found) = entry.completed.iter().find(|(s, _)| *s > after_start_seq).map(|(_, d)| d.clone()) {
                        return Some(found);
                    }
                    if entry.cleared_epoch != initial_cleared {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }

    /// Drops tracking for a closed tab once no downloads are in flight and no waiters are listening.
    pub fn forget_tab(&self, tab: TabId) {
        let mut tabs = self.tabs.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = tabs.get(&tab)
            && entry.inflight.is_empty()
            && entry.notify.receiver_count() == 0
        {
            tabs.remove(&tab);
        }
    }
}

async fn copy_with_flush_retry(
    roots: Vec<PathBuf>,
    source: PathBuf,
    rel: String,
    expected_bytes: Option<u64>,
    max_bytes: u64,
) -> anyhow::Result<(PathBuf, u64)> {
    let attempt = |roots: Vec<PathBuf>, source: PathBuf, rel: String| async move {
        tokio::task::spawn_blocking(move || {
            let dest = files::output_path(&roots, &rel, "download")?;
            let copied = files::copy_verified(&roots, &source, &dest, expected_bytes, max_bytes, "download")?;
            Ok::<(PathBuf, u64), anyhow::Error>((dest, copied))
        })
        .await
        .map_err(|error| anyhow::anyhow!("download copy task failed: {error}"))?
    };

    match attempt(roots.clone(), source.clone(), rel.clone()).await {
        Ok(ok) => Ok(ok),
        Err(first_err) => {
            let msg = first_err.to_string();
            if msg.contains("not readable") || msg.contains("size verification failed") {
                tokio::time::sleep(RETRY_FLUSH_DELAY).await;
                attempt(roots, source, rel).await
            } else {
                Err(first_err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("browse-relay-dl-{}-{name}", browse_core::rand::random_hex(4)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::canonicalize(root).unwrap()
    }

    #[tokio::test]
    async fn copies_local_download_and_refuses_remote_without_leaking_path() {
        let root = temp_root("root");
        let personal = temp_root("personal-downloads-private");
        let src = personal.join("report.csv");
        std::fs::write(&src, b"a,b\n1,2\n").unwrap();

        let store = Arc::new(Store::new());
        store.on_started(10, &json!({ "id": "g1", "suggestedFilename": "report.csv", "url": "https://example.com/r" }));
        assert!(store.has_activity(10, 0));

        store.clone().on_completed(
            10,
            true,
            vec![root.clone()],
            json!({
                "id": "g1",
                "status": "completed",
                "suggestedFilename": "report.csv",
                "sourcePath": src.to_string_lossy(),
                "bytes": 8,
                "fileSize": 8,
                "mime": "text/csv",
                "url": "https://example.com/r"
            }),
        );
        let result = store.wait_for(10, 0, Duration::from_secs(2)).await.unwrap();
        assert_eq!(result.status, DownloadStatus::Completed);
        assert_eq!(result.bytes, 8);
        assert_eq!(result.suggested_filename, "report.csv");
        let copied_path = PathBuf::from(result.path.as_ref().unwrap());
        assert!(copied_path.starts_with(&root));
        assert!(!copied_path.to_string_lossy().contains("personal-downloads-private"));
        assert_eq!(std::fs::read(&copied_path).unwrap(), b"a,b\n1,2\n");

        // Remote link fails without touching disk or leaking sourcePath.
        store.clone().on_completed(
            10,
            false,
            vec![root.clone()],
            json!({
                "id": "g2",
                "status": "completed",
                "suggestedFilename": "secret.csv",
                "sourcePath": src.to_string_lossy(),
                "bytes": 8,
                "fileSize": 8
            }),
        );
        let remote = store.wait_for(10, result.seq, Duration::from_secs(2)).await.unwrap();
        assert_eq!(remote.status, DownloadStatus::Failed);
        assert!(remote.path.is_none());
        let err = remote.error.as_deref().unwrap();
        assert!(err.contains("remotely"), "{err}");
        assert!(!err.contains("personal-downloads-private"), "leaked sourcePath: {err}");

        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(personal).unwrap();
    }
}