//! Browser-managed download types shared between `browse-relay`, `browse-capture`, `browse-page`, and `browse-script`.

use serde::{Deserialize, Serialize};

use crate::TabId;

/// Terminal state of a browser-managed download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadStatus {
    Completed,
    Cancelled,
    Failed,
}

/// Completion result for one browser-managed download started by an agent tab.
///
/// Completed files are copied into browse's private agent-files directory; the browser's original
/// download location is never stored or returned here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadResult {
    pub id: String,
    pub seq: u64,
    pub tab: TabId,
    pub status: DownloadStatus,
    pub suggested_filename: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A download that has started on a tab and has not yet reached a terminal state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InFlightDownload {
    pub id: String,
    pub suggested_filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}