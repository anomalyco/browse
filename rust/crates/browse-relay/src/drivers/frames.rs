//! Which frame is a direct tab's main frame, and cleanup of a newly opened target when opening is cut short.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use browse_core::{DriverError, Frame, FrameId, PageEvent, TabDriver, TargetId};

use crate::relay::{DriverEntry, Relay};

/// Follows a tab's main frame across swaps: some browsers detach the old main frame and commit the next page in a
/// new top-level one.
#[derive(Default)]
pub(crate) struct MainFrameTracker {
    main: String,
    main_gone: bool,
    children: HashSet<String>,
}

impl MainFrameTracker {
    pub(crate) fn new(fallback: &str, frames: &[Frame]) -> Self {
        Self {
            main: frames.first().map_or_else(|| fallback.to_string(), |f| f.id.to_string()),
            main_gone: false,
            children: frames.iter().filter(|f| f.parent.is_some()).map(|f| f.id.to_string()).collect(),
        }
    }

    pub(crate) fn main(&self) -> &str {
        &self.main
    }

    pub(crate) fn is_main(&self, frame: &FrameId) -> bool {
        self.main == frame.as_str()
    }

    /// Applies `event`; true when it committed a document in the main frame (adopting a swapped one).
    pub(crate) fn track(&mut self, event: &PageEvent) -> bool {
        match event {
            PageEvent::FrameAttached(frame) => {
                if frame.parent.is_some() {
                    self.children.insert(frame.id.to_string());
                } else if self.is_main(&frame.id) {
                    self.main_gone = false;
                }
                false
            }
            PageEvent::FrameDetached(frame) => {
                self.children.remove(frame.as_str());
                if self.is_main(frame) {
                    self.main_gone = true;
                }
                false
            }
            PageEvent::Committed { frame, .. } => {
                if self.is_main(frame) || (self.main_gone && !self.children.contains(frame.as_str())) {
                    self.main = frame.to_string();
                    self.main_gone = false;
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

const FRAMES_TIMEOUT: Duration = Duration::from_secs(5);
const FRAMES_RETRY: Duration = Duration::from_millis(100);

/// The frames of a tab about to be published. An in-app tab's main frame has an id of its own, so without a real
/// root its commits would go unnoticed: a brief failure is retried once, and then the tab is refused. Elsewhere only
/// a closed tab stops it.
pub(super) async fn first_frames(entry: &DriverEntry, raw: &dyn TabDriver) -> anyhow::Result<Vec<Frame>> {
    let refused = |why: &dyn std::fmt::Display| anyhow::anyhow!("Couldn't attach to the new tab in {}: {why}", entry.name);
    let mut retried = false;
    loop {
        let read = tokio::time::timeout(FRAMES_TIMEOUT, raw.frames()).await;
        if let Ok(Err(error @ DriverError::Closed(_))) = &read {
            return Err(refused(error));
        }
        if !entry.owner.is_pane() {
            return Ok(read.ok().and_then(Result::ok).unwrap_or_default());
        }
        let failure = match read {
            Ok(Ok(frames)) if frames.first().is_some_and(|root| root.parent.is_none() && !root.id.as_str().is_empty()) => return Ok(frames),
            Ok(Ok(_)) => "the page reported no main frame".to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => return Err(refused(&DriverError::Timeout(FRAMES_TIMEOUT))),
        };
        if std::mem::replace(&mut retried, true) {
            return Err(refused(&failure));
        }
        tokio::time::sleep(FRAMES_RETRY).await;
    }
}

enum Orphan {
    Target(Arc<DriverEntry>, TargetId),
    Tab(i64),
    Kept,
}

/// Closes a target just opened unless opening it finished: when the opener is dropped midway.
pub(crate) struct OpenTargetGuard {
    relay: Arc<Relay>,
    orphan: Orphan,
}

impl OpenTargetGuard {
    pub(crate) fn new(relay: &Arc<Relay>, entry: &Arc<DriverEntry>, target: &TargetId) -> Self {
        Self { relay: relay.clone(), orphan: Orphan::Target(entry.clone(), target.clone()) }
    }

    pub(crate) fn published(&mut self, tab: i64) {
        self.orphan = Orphan::Tab(tab);
    }

    pub(crate) fn keep(mut self) {
        self.orphan = Orphan::Kept;
    }

    /// Cleans up now; the cleanup finishes even if the caller stops waiting.
    pub(crate) async fn abandon(mut self) {
        let orphan = std::mem::replace(&mut self.orphan, Orphan::Kept);
        let _ = tokio::spawn(clean_up(self.relay.clone(), orphan)).await;
    }
}

async fn clean_up(relay: Arc<Relay>, orphan: Orphan) {
    match orphan {
        Orphan::Target(entry, target) => {
            let _ = tokio::time::timeout(Duration::from_secs(5), entry.driver.close(&target)).await;
        }
        Orphan::Tab(tab) => relay.abandon_direct_tab(tab).await,
        Orphan::Kept => {}
    }
}

impl Drop for OpenTargetGuard {
    fn drop(&mut self) {
        let orphan = std::mem::replace(&mut self.orphan, Orphan::Kept);
        if !matches!(orphan, Orphan::Kept)
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(clean_up(self.relay.clone(), orphan));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use browse_core::DocumentId;

    fn frame(id: &str, parent: Option<&str>) -> Frame {
        Frame { id: id.into(), parent: parent.map(FrameId::from), url: String::new(), name: String::new(), document: DocumentId(1) }
    }
    fn commit(id: &str) -> PageEvent {
        PageEvent::Committed { frame: id.into(), document: DocumentId(1), navigation: None, url: String::new(), name: String::new() }
    }

    #[test]
    fn a_new_top_level_frame_takes_over_only_once_the_main_one_is_gone() {
        let mut tracker = MainFrameTracker::new("t", &[frame("a", None), frame("kid", Some("a"))]);
        assert!(tracker.track(&commit("a")));
        assert!(!tracker.track(&commit("b")));
        tracker.track(&PageEvent::FrameDetached("a".into()));
        tracker.track(&PageEvent::FrameAttached(frame("other", Some("a"))));
        assert!(!tracker.track(&commit("kid")) && !tracker.track(&commit("other")));
        assert!(tracker.track(&commit("b")));
        assert_eq!(tracker.main(), "b");
        assert!(!tracker.track(&commit("a")));
    }
}
