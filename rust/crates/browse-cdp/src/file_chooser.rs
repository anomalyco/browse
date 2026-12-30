//! Native file chooser interception across the main frame and out-of-process iframes.

use std::time::{Duration, Instant};

use browse_core::{DocumentId, DriverError, DriverResult, FileChooser, FileChooserArm, FrameId, RemoteRef, World};
use serde_json::json;

use crate::wire::{CdpError, map_cdp_error};
use crate::{CdpTabDriver, DriverState, Shared, str_of};

/// The frame a chooser event belongs to, but only when the event came from that frame's own session.
pub(crate) fn file_chooser_frame(st: &DriverState, named: &str, session: &Option<String>) -> Option<(FrameId, DocumentId)> {
    let named = FrameId::from(named);
    let frame = if !named.as_str().is_empty() {
        Some(named)
    } else if let Some(session) = session.as_ref() {
        st.sessions.get(session).cloned()
    } else {
        st.main_frame.clone()
    }?;
    let entry = st.frames.get(&frame)?;
    (entry.session.as_deref() == session.as_deref()).then(|| (frame.clone(), entry.frame.document))
}

/// Errors that just mean the child session went away while it was being armed.
pub(crate) fn file_chooser_session_gone(error: &CdpError) -> bool {
    match error {
        CdpError::TargetClosed | CdpError::Disconnected | CdpError::Detached(_) | CdpError::Interrupted { .. } => true,
        CdpError::Protocol(message) => [
            "No session with given id",
            "Session closed",
            "Target closed",
            "No target with given id",
            "Detached while handling command",
        ]
        .iter()
        .any(|needle| message.contains(needle)),
        CdpError::ProtectedUi { .. } | CdpError::Unattachable(_) | CdpError::Timeout(_) => false,
    }
}

pub(crate) struct PendingFileChooser {
    pub(crate) frame: FrameId,
    /// The frame's document when the chooser opened; a later document makes the node stale.
    pub(crate) document: DocumentId,
    pub(crate) backend_node_id: Option<i64>,
}

impl Shared {
    /// The element behind a file chooser, as a handle in its frame's isolated world.
    pub(crate) async fn resolve_backend_node(&self, chooser: &PendingFileChooser, backend_node_id: i64) -> DriverResult<RemoteRef> {
        let current = self
            .state
            .lock()
            .unwrap()
            .frames
            .get(&chooser.frame)
            .map(|entry| entry.frame.document);
        if current != Some(chooser.document) {
            return Err(DriverError::Stale);
        }
        let attachment = self.attachment();
        let (context, document, session) = self.isolated_context(self.cdp.as_ref(), &chooser.frame).await?;
        if document != chooser.document {
            return Err(DriverError::Stale);
        }
        let resolved = self
            .cdp
            .send(
                "DOM.resolveNode",
                json!({ "backendNodeId": backend_node_id, "executionContextId": context }),
                session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the file input behind the file chooser".into()));
        }
        Ok(Shared::remote_ref(attachment, chooser.frame.clone(), World::Isolated, document, &object_id))
    }
}

impl CdpTabDriver {
    pub(crate) async fn set_chooser_dialog(&self, enabled: bool, session: Option<&str>) -> Result<(), CdpError> {
        self.shared
            .cdp
            .send("Page.setInterceptFileChooserDialog", json!({ "enabled": enabled }), session)
            .await
            .map(|_| ())
    }

    pub(crate) fn reset_file_chooser_arm(&self, arm: FileChooserArm) {
        let mut st = self.shared.state.lock().unwrap();
        if st.file_chooser_generation == arm.0 {
            st.intercept_file_chooser = false;
            st.file_chooser = None;
        }
    }

    pub(crate) async fn disable_chooser_root(&self) {
        if let Err(error) = self.set_chooser_dialog(false, None).await {
            eprintln!("browse: turning off file chooser interception failed ({error}); retrying once");
            if let Err(error) = self.set_chooser_dialog(false, None).await {
                eprintln!("browse: turning off file chooser interception failed again ({error})");
            }
        }
    }

    pub(crate) async fn disable_chooser_child(&self, session: &str) {
        let Err(error) = self.set_chooser_dialog(false, Some(session)).await else { return };
        if file_chooser_session_gone(&error) {
            return;
        }
        eprintln!("browse: turning off file chooser interception in a child frame failed ({error}); retrying once");
        if let Err(error) = self.set_chooser_dialog(false, Some(session)).await
            && !file_chooser_session_gone(&error)
        {
            eprintln!("browse: turning off file chooser interception in a child frame failed again ({error})");
        }
    }

    pub(crate) fn prepare_file_chooser(&self) -> FileChooserArm {
        let mut st = self.shared.state.lock().unwrap();
        let generation = st.file_chooser_generation.wrapping_add(1).max(1);
        st.file_chooser_generation = generation;
        st.file_chooser = None;
        FileChooserArm(generation)
    }

    pub(crate) async fn arm_file_chooser(&self, arm: FileChooserArm) -> DriverResult<()> {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        let _transition = self.shared.file_chooser_lock.lock().await;
        {
            let mut st = self.shared.state.lock().unwrap();
            if st.file_chooser_generation != arm.0 {
                return Err(DriverError::Refused("a newer file chooser interception replaced this arm".into()));
            }
            st.intercept_file_chooser = true;
            st.file_chooser = None;
        }
        if let Err(error) = self.set_chooser_dialog(true, None).await {
            self.reset_file_chooser_arm(arm);
            return Err(map_cdp_error(error));
        }
        let children: Vec<String> = {
            let st = self.shared.state.lock().unwrap();
            st.sessions.keys().filter(|session| st.ready_sessions.contains(*session)).cloned().collect()
        };
        let mut armed = Vec::new();
        for child in children {
            match self.set_chooser_dialog(true, Some(&child)).await {
                Ok(()) => armed.push(child),
                // The session went away between listing and sending; it can no longer open a chooser.
                Err(error) if file_chooser_session_gone(&error) => {}
                Err(error) => {
                    self.disable_chooser_root().await;
                    for child in &armed {
                        self.disable_chooser_child(child).await;
                    }
                    self.reset_file_chooser_arm(arm);
                    return Err(map_cdp_error(error));
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn disarm_file_chooser(&self, arm: FileChooserArm) {
        let _transition = self.shared.file_chooser_lock.lock().await;
        let children: Vec<String> = {
            let mut st = self.shared.state.lock().unwrap();
            if st.file_chooser_generation != arm.0 {
                // A newer arm owns interception now; this delayed disable must leave it alone.
                return;
            }
            st.intercept_file_chooser = false;
            st.file_chooser = None;
            st.sessions.keys().cloned().collect()
        };
        self.disable_chooser_root().await;
        for child in children {
            self.disable_chooser_child(&child).await;
        }
        // Bump only after the disables went out, so a dropped disarm can be retried with the same arm; a newer
        // prepare during the sends keeps its own generation.
        let mut st = self.shared.state.lock().unwrap();
        if st.file_chooser_generation == arm.0 {
            st.file_chooser_generation = st.file_chooser_generation.wrapping_add(1).max(1);
        }
    }

    pub(crate) async fn take_file_chooser_inner(&self, timeout: Duration) -> DriverResult<Option<FileChooser>> {
        let deadline = Instant::now() + timeout;
        let mut changed = self.shared.file_chooser_watch.subscribe();
        loop {
            let pending = self.shared.state.lock().unwrap().file_chooser.take();
            if let Some(pending) = pending {
                let input = match pending.backend_node_id {
                    Some(backend_node_id) => Some(self.shared.resolve_backend_node(&pending, backend_node_id).await?),
                    None => None,
                };
                return Ok(Some(FileChooser { frame: pending.frame, input }));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match tokio::time::timeout(remaining, changed.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use browse_core::Frame;

    use super::*;
    use crate::FrameEntry;

    fn entry(id: &str, session: Option<&str>, document: u64) -> FrameEntry {
        FrameEntry {
            frame: Frame {
                id: FrameId::from(id),
                parent: None,
                url: String::new(),
                name: String::new(),
                document: DocumentId(document),
            },
            loader_id: String::new(),
            session: session.map(str::to_string),
        }
    }

    #[test]
    fn chooser_events_only_match_their_own_session() {
        let mut st = DriverState { main_frame: Some(FrameId::from("main")), ..DriverState::default() };
        st.frames.insert(FrameId::from("main"), entry("main", None, 1));
        st.frames.insert(FrameId::from("child"), entry("child", Some("s1"), 2));
        st.sessions.insert("s1".into(), FrameId::from("child"));

        assert_eq!(file_chooser_frame(&st, "", &None), Some((FrameId::from("main"), DocumentId(1))));
        assert_eq!(file_chooser_frame(&st, "", &Some("s1".into())), Some((FrameId::from("child"), DocumentId(2))));
        assert_eq!(file_chooser_frame(&st, "child", &Some("s1".into())), Some((FrameId::from("child"), DocumentId(2))));
        // An OOPIF frame id reported on the root session belongs to another session's DOM: ignore it.
        assert_eq!(file_chooser_frame(&st, "child", &None), None);
        assert_eq!(file_chooser_frame(&st, "", &Some("gone".into())), None);
    }
}
