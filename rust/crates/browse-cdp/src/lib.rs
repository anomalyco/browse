//! Chrome DevTools Protocol implementation of `browse_core::{TabDriver, CaptureDriver, Screencast}`.
//!
//! All CDP-specific reconciliation lives here so the harness stays protocol-agnostic:
//! - Driver-owned frame tree, `DocumentId` bumping, OOPIF child target auto-attach, and invisible process swaps
//! - Lazy per-(frame, document) `World::Isolated` creation without `Runtime.enable`
//! - Typed `DriverError` mapping (no Chrome error strings leaking upward)
//! - `Network.enable` refcounting shared between network capture and offline emulation
//! - HTML5 drag interception (`Input.setInterceptDrags` / `Input.dragIntercepted` / `Input.dispatchDragEvent`)
//! - Native file chooser interception across the tab and its out-of-process iframes
//! - Dialog scope tracking, DOM key-to-CDP translation, and tiled fallback for oversized screenshots
//! - On-screen screenshot regions cut out of a clip-less viewport capture, so the user's view never resizes

mod console;
mod emulation;
mod eval;
mod file_chooser;
mod frames;
mod input;
mod network;
mod pdf;
mod raster;
mod screencast;
mod ua;
pub mod wire;

pub use wire::{Cdp, CdpError, CdpEvent, DEBUGGER_REATTACHED};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use browse_core::{
    Arg, BodyKind, CallOptions, CaptureDriver, CloseReason, ConsoleEvent, Dialog, DialogKind, DocumentId, DragDelivery,
    DriverError, DriverResult, Emulation, Eval, EvictionBudget, FileChooser, FileChooserArm, Frame, FrameId, Image, KeyEvent,
    LoadState, Modifiers, NavigationError, NavigationErrorKind, NavigationId, NetQuiet, NetQuietDisarm, NetworkEvent, NetworkOptions, PageEvent, PdfOptions,
    PointerEvent, PointerStep, Realm, Receiver, RemoteRef, RequestId, Screencast, ScreencastFrame, ScreencastOptions,
    Screenshot, Subscription, TabDriver, Viewport, World,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::network::{NetworkBodyMap, NetworkDomain};
use crate::file_chooser::{PendingFileChooser, file_chooser_frame, file_chooser_session_gone};
use crate::wire::map_cdp_error;

pub(crate) fn str_of(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

#[derive(Clone)]
pub(crate) struct FrameEntry {
    pub(crate) frame: Frame,
    pub(crate) loader_id: String,
    pub(crate) session: Option<String>,
}

#[derive(Default)]
pub(crate) struct DriverState {
    pub(crate) main_frame: Option<FrameId>,
    pub(crate) frames: HashMap<FrameId, FrameEntry>,
    /// Active child target sessions (`session_id` -> `target_id`).
    pub(crate) sessions: HashMap<String, FrameId>,
    /// Child sessions whose `Page.enable` finished, so chooser interception can be armed on them.
    pub(crate) ready_sessions: HashSet<String>,
    /// Cached isolated world CDP `executionContextId` per `(frame_id, document_id)`.
    pub(crate) isolated_worlds: HashMap<(FrameId, DocumentId), i64>,
    /// Active CDP session scope that opened the current JS dialog.
    pub(crate) dialog_scope: Option<String>,
    /// Whether a JS dialog is currently open (distinct from `dialog_scope`, which is `None` for root-tab dialogs).
    pub(crate) dialog_open: bool,
    /// Incremented whenever a JS dialog opens, debugger reattaches, or a button release commits so late `Down` acks
    /// never restore cleared buttons.
    pub(crate) button_generation: u64,
    /// Pressed mouse buttons bitmask for CDP `Input.dispatchMouseEvent`.
    pub(crate) buttons: i64,
    /// Captured HTML5 drag payload from `Input.dragIntercepted`.
    pub(crate) drag_data: Option<Value>,
    /// The latest native file chooser seen while interception was armed.
    pub(crate) file_chooser: Option<PendingFileChooser>,
    /// Whether file chooser interception is enabled on the tab and every attached child session.
    pub(crate) intercept_file_chooser: bool,
    /// Generation of the current arm; a disarm only acts while its generation is current.
    pub(crate) file_chooser_generation: u64,
    /// Whether `Closed` terminal event has already been emitted.
    pub(crate) closed: bool,
    /// Counts the relay attaching the debugger to the page again: each needs the frame tree and lifecycle events set up
    /// anew.
    pub(crate) reattach_generation: u64,
    /// The newest reattach the driver finished catching up with.
    pub(crate) recovered_generation: u64,
    /// Incremented on root-session navigations and applied frame trees so stale `Page.getFrameTree` replies drop.
    pub(crate) navigation_revision: u64,
    /// The loader and document of each frame a reattach dropped until auto-attach brings it back (cross-origin
    /// iframes): one that comes back with the same loader is the same document, so its snapshot refs still hold.
    pub(crate) reattached_documents: HashMap<FrameId, (String, DocumentId)>,
    /// Coalesced background frame-tree refresh state for unannounced root-session frame IDs.
    pub(crate) frame_refresh: crate::frames::FrameRefresh,
    /// The emulation overrides child target sessions need too.
    pub(crate) emulation: crate::emulation::ChildEmulation,
}

pub(crate) struct Shared {
    pub(crate) cdp: Arc<dyn Cdp>,
    pub(crate) world_name: String,
    pub(crate) state: Mutex<DriverState>,
    pub(crate) events: Mutex<Option<broadcast::Sender<PageEvent>>>,
    pub(crate) drag_watch: watch::Sender<u64>,
    pub(crate) file_chooser_watch: watch::Sender<u64>,
    /// Serializes file chooser interception transitions across the tab and its child sessions.
    pub(crate) file_chooser_lock: tokio::sync::Mutex<()>,
    pub(crate) page_init: tokio::sync::OnceCell<()>,
    /// Serializes catching up after a reattach.
    pub(crate) reattach_lock: tokio::sync::Mutex<()>,
    pub(crate) world_lock: tokio::sync::Mutex<()>,
    /// Orders sending emulation overrides to child sessions, so a child that attaches while `emulate` runs never ends
    /// up with the older value.
    pub(crate) emulation_lock: tokio::sync::Mutex<()>,
    pub(crate) network_domain: Arc<Mutex<NetworkDomain>>,
    pub(crate) network_bodies: Arc<Mutex<NetworkBodyMap>>,
}

impl Shared {
    fn emit(&self, event: PageEvent) {
        if let Some(sender) = self.events.lock().unwrap().as_ref() {
            let _ = sender.send(event);
        }
    }

    fn emit_closed(&self, reason: CloseReason) {
        let should_emit = {
            let mut st = self.state.lock().unwrap();
            if st.closed {
                false
            } else {
                st.closed = true;
                true
            }
        };
        if should_emit {
            self.emit(PageEvent::Closed(reason));
        }
    }

    pub(crate) fn session_for(&self, frame: &FrameId) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .frames
            .get(frame)
            .and_then(|entry| entry.session.clone())
    }

    pub(crate) fn document_for(&self, frame: &FrameId) -> DocumentId {
        self.state
            .lock()
            .unwrap()
            .frames
            .get(frame)
            .map(|entry| entry.frame.document)
            .unwrap_or_default()
    }

    pub(crate) async fn ensure_page_enabled(&self, cdp: &dyn Cdp) -> DriverResult<()> {
        self.page_init
            .get_or_try_init(|| async {
                // Sent together: the session runs them in order, so setup costs two round trips instead of four.
                // Auto-attach still waits for the frame tree, so the tree never overwrites an attached child's session.
                // Focus emulation is intentionally not enabled here: forcing it on a hidden/background tab leaves
                // `document.hidden && document.hasFocus()` true (the relay enables it only on active tabs).
                let enable = cdp.send("Page.enable", json!({}), None);
                let lifecycle = cdp.send("Page.setLifecycleEventsEnabled", json!({ "enabled": true }), None);
                let frames = async {
                    let tree = cdp
                        .send("Page.getFrameTree", json!({}), None)
                        .await
                        .map_err(map_cdp_error)?;
                    self.merge_frame_tree(&tree["frameTree"], None, true, None);
                    let wait_for_debugger = self.wait_for_debugger_on_start();
                    let _ = cdp
                        .send(
                            "Target.setAutoAttach",
                            json!({ "autoAttach": true, "waitForDebuggerOnStart": wait_for_debugger, "flatten": true }),
                            None,
                        )
                        .await;
                    Ok::<_, DriverError>(())
                };
                let (enabled, _, frames) = tokio::join!(enable, lifecycle, frames);
                enabled.map_err(map_cdp_error)?;
                frames
            })
            .await
            .copied()?;
        // A reattach counts as handled only once every step of catching up succeeded: a caller canceled partway (a
        // snapshot's deadline) or failed leaves it for the next, and other callers wait on the lock instead of going
        // ahead of an unfinished catch-up.
        if self.pending_reattach().is_some() {
            let _guard = self.reattach_lock.lock().await;
            while let Some(generation) = self.pending_reattach() {
                if self.catch_up_after_reattach(cdp, generation).await? {
                    // A reattach that came while catching up is handled on the next iteration.
                    let mut st = self.state.lock().unwrap();
                    st.recovered_generation = st.recovered_generation.max(generation);
                }
            }
        }
        Ok(())
    }

    /// The newest reattach the driver hasn't caught up with, if any.
    fn pending_reattach(&self) -> Option<u64> {
        let st = self.state.lock().unwrap();
        (st.reattach_generation > st.recovered_generation).then_some(st.reattach_generation)
    }

    /// Sets up what the driver needs on a new attachment: it has Page enabled again (by the relay), but nothing else.
    /// Returns `Ok(false)` when a newer reattach superseded `generation`.
    async fn catch_up_after_reattach(&self, cdp: &dyn Cdp, generation: u64) -> DriverResult<bool> {
        cdp.send("Page.setLifecycleEventsEnabled", json!({ "enabled": true }), None).await.map_err(map_cdp_error)?;
        if !frames::reconcile_for_reattach(self, cdp, generation).await? {
            return Ok(false);
        }
        let params = json!({ "autoAttach": true, "waitForDebuggerOnStart": self.wait_for_debugger_on_start(), "flatten": true });
        cdp.send("Target.setAutoAttach", params, None).await.map_err(map_cdp_error)?;
        Ok(true)
    }

    /// Reads the page's frame tree again and reports what changed since the driver last knew it: frames gone, frames
    /// new, and documents replaced (the page navigated while the debugger was away, or a prerendered page swapped in).
    /// Returns `Ok(false)` when the reply was empty or dropped because the driver closed or the fence changed.
    pub(crate) async fn reconcile_frame_tree(&self, cdp: &dyn Cdp) -> DriverResult<bool> {
        let fence = frames::tree_fence(&self.state.lock().unwrap());
        let tree = cdp.send("Page.getFrameTree", json!({}), None).await.map_err(map_cdp_error)?;
        let events = {
            let mut st = self.state.lock().unwrap();
            if st.closed || frames::tree_fence(&st) != fence {
                return Ok(false);
            }
            let Some(events) = Self::apply_frame_tree_locked(&mut st, &tree["frameTree"]) else {
                return Ok(false);
            };
            events
        };
        for event in events {
            self.emit(event);
        }
        Ok(true)
    }

    fn apply_frame_tree_locked(st: &mut DriverState, root: &Value) -> Option<Vec<PageEvent>> {
        let mut present = HashSet::new();
        Self::tree_ids(root, &mut present);
        if present.is_empty() {
            return None;
        }
        st.navigation_revision += 1;
        let gone: Vec<FrameId> = st
            .frames
            .values()
            .filter(|e| e.session.is_none() && !present.contains(e.frame.id.as_str()))
            .map(|e| e.frame.id.clone())
            .collect();
        for id in &gone {
            Self::remove_frame_tree(st, id);
        }
        let before: HashMap<FrameId, DocumentId> = st.frames.iter().map(|(id, e)| (id.clone(), e.frame.document)).collect();
        let mut frames = Vec::new();
        Self::merge_node(st, root, None, true, &mut frames);
        let main = st.main_frame.clone();
        let mut events = Vec::new();
        for id in gone {
            events.push(PageEvent::FrameDetached(id));
        }
        for frame in frames {
            let known = before.get(&frame.id).copied();
            if known.is_none() {
                events.push(PageEvent::FrameAttached(frame.clone()));
            }
            let replaced = known.is_some_and(|document| document != frame.document);
            if replaced {
                st.isolated_worlds.retain(|(f, d), _| f != &frame.id || *d == frame.document);
            }
            if replaced || (known.is_none() && main.as_ref() == Some(&frame.id)) {
                events.push(PageEvent::Committed {
                    frame: frame.id.clone(),
                    document: frame.document,
                    navigation: None,
                    url: frame.url,
                    name: frame.name,
                });
            }
            let loader = st.frames.get(&frame.id).map(|e| e.loader_id.as_str()).unwrap_or_default();
            for state in st.frame_refresh.take_lifecycle(&frame.id, loader) {
                events.push(PageEvent::Loaded { frame: frame.id.clone(), document: frame.document, state });
            }
        }
        Some(events)
    }

    fn maybe_refresh_unannounced_frame(self: &Arc<Self>, frame_id: &str) {
        let spawn_generation = {
            let mut st = self.state.lock().unwrap();
            if st.closed || st.main_frame.is_none() || st.reattach_generation > st.recovered_generation {
                return;
            }
            let id = FrameId::from(frame_id);
            if st.frames.contains_key(&id) || st.sessions.values().any(|target| target == &id) {
                return;
            }
            st.frame_refresh.request(id).then_some(st.reattach_generation)
        };
        if let Some(generation) = spawn_generation {
            tokio::spawn(self.clone().refresh_unannounced_frames(generation));
        }
    }

    async fn refresh_unannounced_frames(self: Arc<Self>, generation: u64) {
        loop {
            let (batch, revision) = {
                let mut st = self.state.lock().unwrap();
                if st.closed || st.reattach_generation != generation {
                    return;
                }
                let batch = st.frame_refresh.take_batch();
                if batch.is_empty() {
                    return;
                }
                (batch, st.navigation_revision)
            };
            let tree = tokio::time::timeout(
                Duration::from_secs(5),
                self.cdp.send("Page.getFrameTree", json!({}), None),
            )
            .await;
            let (events, keep_going) = {
                let mut st = self.state.lock().unwrap();
                if st.closed || st.reattach_generation != generation {
                    return;
                }
                if matches!(tree, Ok(Err(CdpError::TargetClosed | CdpError::Disconnected | CdpError::Detached(_)))) {
                    st.frame_refresh.reset();
                    return;
                }
                let (events, outcome) = match tree {
                    Ok(Ok(ref tree)) if st.navigation_revision == revision => {
                        Self::apply_frame_tree_locked(&mut st, &tree["frameTree"])
                            .map_or((Vec::new(), frames::ProbeOutcome::Inconclusive), |e| (e, frames::ProbeOutcome::Observed))
                    }
                    _ => (Vec::new(), frames::ProbeOutcome::Inconclusive),
                };
                let st = &mut *st;
                let keep_going = st.frame_refresh.finish_batch(batch, &st.frames, outcome);
                (events, keep_going)
            };
            for event in events {
                self.emit(event);
            }
            if !keep_going {
                return;
            }
        }
    }

    fn tree_ids(node: &Value, out: &mut HashSet<String>) {
        let id = str_of(&node["frame"], "id");
        if !id.is_empty() {
            out.insert(id);
        }
        for child in node["childFrames"].as_array().into_iter().flatten() {
            Self::tree_ids(child, out);
        }
    }

    fn merge_frame_tree(
        &self,
        node: &Value,
        session: Option<&str>,
        is_root: bool,
        root_parent: Option<(FrameId, FrameId)>,
    ) -> Vec<Frame> {
        let mut st = self.state.lock().unwrap();
        let mut collected = Vec::new();
        Self::merge_node(&mut st, node, session, is_root, &mut collected);
        if let Some((target, parent)) = root_parent
            && let Some(entry) = st.frames.get_mut(&target)
            && entry.frame.parent.is_none()
        {
            entry.frame.parent = Some(parent.clone());
            if let Some(f) = collected.iter_mut().find(|f| f.id == target) {
                f.parent = Some(parent);
            }
        }
        collected
    }

    fn merge_node(
        st: &mut DriverState,
        node: &Value,
        session: Option<&str>,
        is_root: bool,
        out: &mut Vec<Frame>,
    ) {
        let frame_obj = &node["frame"];
        let id_str = str_of(frame_obj, "id");
        if id_str.is_empty() {
            return;
        }
        let id = FrameId::from(id_str);
        if is_root && session.is_none() {
            st.main_frame = Some(id.clone());
        }
        let parent = frame_obj
            .get("parentId")
            .and_then(Value::as_str)
            .map(FrameId::from);
        // A root-session tree never overrides an already-attached OOPIF child session.
        if session.is_none() && !is_root && let Some(entry) = st.frames.get_mut(&id) && entry.session.is_some() {
            if entry.frame.parent.is_none() { entry.frame.parent = parent; }
            return;
        }
        let url = format!("{}{}", str_of(frame_obj, "url"), str_of(frame_obj, "urlFragment"));
        let name = str_of(frame_obj, "name");
        let loader = str_of(frame_obj, "loaderId");
        let (known_loader, known_document) = st.reattached_documents.remove(&id).unwrap_or_default();

        let entry = st.frames.entry(id.clone()).or_insert_with(|| FrameEntry {
            frame: Frame {
                id: id.clone(),
                parent: parent.clone(),
                url: String::new(),
                name: String::new(),
                document: if known_loader.is_empty() { DocumentId::next() } else { known_document },
            },
            loader_id: known_loader,
            session: session.map(str::to_string),
        });
        entry.session = session.map(str::to_string);
        if parent.is_some() {
            entry.frame.parent = parent;
        }
        if entry.loader_id != loader {
            entry.loader_id = loader;
            entry.frame.document = DocumentId::next();
        }
        entry.frame.url = url;
        entry.frame.name = name;
        out.push(entry.frame.clone());

        if let Some(children) = node["childFrames"].as_array() {
            for child in children {
                Self::merge_node(st, child, session, false, out);
            }
        }
    }

    fn ordered_frames(&self) -> Vec<Frame> {
        let st = self.state.lock().unwrap();
        let Some(main) = st.main_frame.clone() else {
            return st.frames.values().map(|e| e.frame.clone()).collect();
        };
        browse_core::order_frames(&st.frames, main, |e| e.frame.parent.as_ref(), |e| e.frame.clone())
    }

    fn remove_frame_tree(st: &mut DriverState, id: &FrameId) {
        let children: Vec<FrameId> = st
            .frames
            .values()
            .filter(|e| e.frame.parent.as_ref() == Some(id))
            .map(|e| e.frame.id.clone())
            .collect();
        for child in children {
            Self::remove_frame_tree(st, &child);
        }
        st.frames.remove(id);
        st.isolated_worlds.retain(|(f, _), _| f != id);
        st.frame_refresh.mark_absent(id.clone());
    }

    fn handle_cdp_event(self: &Arc<Self>, event: CdpEvent) {
        let session = event.session_id.clone();
        let params = &event.params;
        if session.is_none()
            && let Some(frame_id) = frames::unannounced_frame_id(&event.method, params)
        {
            self.maybe_refresh_unannounced_frame(frame_id);
        }
        match event.method.as_str() {
            "Page.frameAttached" => {
                let id = FrameId::from(str_of(params, "frameId"));
                if id.as_str().is_empty() {
                    return;
                }
                let parent = params.get("parentFrameId").and_then(Value::as_str).map(FrameId::from);
                let frame = {
                    let mut st = self.state.lock().unwrap();
                    let entry = st.frames.entry(id.clone()).or_insert_with(|| FrameEntry {
                        frame: Frame {
                            id: id.clone(),
                            parent: parent.clone(),
                            url: String::new(),
                            name: String::new(),
                            document: DocumentId::next(),
                        },
                        loader_id: String::new(),
                        session: session.clone(),
                    });
                    entry.session = session;
                    entry.frame.clone()
                };
                self.emit(PageEvent::FrameAttached(frame));
            }
            "Page.frameNavigated" => {
                let frame_obj = &params["frame"];
                let id = FrameId::from(str_of(frame_obj, "id"));
                if id.as_str().is_empty() {
                    return;
                }
                let unreachable = str_of(frame_obj, "unreachableUrl");
                let url = if unreachable.is_empty() {
                    format!("{}{}", str_of(frame_obj, "url"), str_of(frame_obj, "urlFragment"))
                } else {
                    unreachable
                };
                let name = str_of(frame_obj, "name");
                let parent = frame_obj.get("parentId").and_then(Value::as_str).map(FrameId::from);
                let loader = str_of(frame_obj, "loaderId");
                let is_main = parent.is_none() && session.is_none();

                let (document, removed_children) = {
                    let mut st = self.state.lock().unwrap();
                    st.navigation_revision += u64::from(session.is_none());
                    let mut replaced_main = None;
                    if is_main
                        && let Some(old) = st.main_frame.replace(id.clone())
                        && old != id
                    {
                        Self::remove_frame_tree(&mut st, &old);
                        replaced_main = Some(old);
                    }
                    let entry = st.frames.entry(id.clone()).or_insert_with(|| FrameEntry {
                        frame: Frame {
                            id: id.clone(),
                            parent: parent.clone(),
                            url: String::new(),
                            name: String::new(),
                            document: DocumentId::next(),
                        },
                        loader_id: String::new(),
                        session: session.clone(),
                    });
                    entry.frame.url = url.clone();
                    entry.frame.name = name.clone();
                    entry.session = session.clone();
                    if parent.is_some() {
                        entry.frame.parent = parent;
                    }
                    if entry.loader_id != loader {
                        entry.loader_id = loader.clone();
                        entry.frame.document = DocumentId::next();
                    }
                    let document = entry.frame.document;
                    st.isolated_worlds.retain(|(f, _), _| f != &id);
                    let children: Vec<FrameId> = st
                        .frames
                        .values()
                        .filter(|e| e.frame.parent.as_ref() == Some(&id) && e.session == session)
                        .map(|e| e.frame.id.clone())
                        .collect();
                    for child in &children {
                        Self::remove_frame_tree(&mut st, child);
                    }
                    let mut removed = Vec::with_capacity(children.len() + usize::from(replaced_main.is_some()));
                    removed.extend(replaced_main);
                    removed.extend(children);
                    (document, removed)
                };
                for child in removed_children {
                    self.emit(PageEvent::FrameDetached(child));
                }
                let navigation = (!loader.is_empty()).then(|| NavigationId::from(loader));
                self.emit(PageEvent::Committed { frame: id, document, navigation, url, name });
            }
            "Page.navigatedWithinDocument" => {
                let id = FrameId::from(str_of(params, "frameId"));
                let url = str_of(params, "url");
                {
                    let mut st = self.state.lock().unwrap();
                    if let Some(entry) = st.frames.get_mut(&id) {
                        entry.frame.url = url.clone();
                        st.navigation_revision += u64::from(session.is_none());
                    }
                }
                self.emit(PageEvent::UrlChanged { frame: id, url });
            }
            "Page.frameRequestedNavigation" | "Page.frameStartedNavigating" => {
                if session.is_some() {
                    return;
                }
                let id = FrameId::from(str_of(params, "frameId"));
                let url = str_of(params, "url");
                let kind = str_of(params, "navigationType");
                let disposition = str_of(params, "disposition");
                let elsewhere = !disposition.is_empty() && disposition != "currentTab";
                if elsewhere {
                    return;
                }
                let is_main = {
                    let st = self.state.lock().unwrap();
                    let main_matches = st.main_frame.as_ref() == Some(&id);
                    let current = st.frames.get(&id).map(|e| e.frame.url.clone()).unwrap_or_default();
                    let same_doc = kind == "sameDocument"
                        || kind == "historySameDocument"
                        || (kind.is_empty() && browse_core::is_fragment_change(&current, &url));
                    main_matches && !same_doc
                };
                if is_main {
                    let loader = str_of(params, "loaderId");
                    let navigation = (!loader.is_empty()).then(|| NavigationId::from(loader));
                    self.emit(PageEvent::NavigationStarted { frame: id, navigation, url });
                }
            }
            "Page.frameStoppedLoading" => {
                if session.is_none() {
                    let id = FrameId::from(str_of(params, "frameId"));
                    self.emit(PageEvent::NavigationAborted { frame: id });
                }
            }
            "Page.frameDetached" => {
                let id = FrameId::from(str_of(params, "frameId"));
                let swapped = str_of(params, "reason") == "swap";
                if swapped {
                    // Process swaps are invisible to the harness: only drop the old process's isolated world.
                    self.invalidate_isolated(&id);
                } else {
                    Self::remove_frame_tree(&mut self.state.lock().unwrap(), &id);
                    self.emit(PageEvent::FrameDetached(id));
                }
            }
            "Page.lifecycleEvent" => {
                let id = FrameId::from(str_of(params, "frameId"));
                let name = str_of(params, "name");
                let loader = str_of(params, "loaderId");
                let state = match name.as_str() {
                    "DOMContentLoaded" => Some(LoadState::DomContentLoaded),
                    "load" => Some(LoadState::Load),
                    "networkAlmostIdle" | "networkIdle" => Some(LoadState::NetworkIdle),
                    _ => None,
                };
                let doc = {
                    let mut st = self.state.lock().unwrap();
                    let (doc, changed) = {
                        let Some(entry) = st.frames.get_mut(&id) else {
                            if session.is_none()
                                && let Some(state) = state
                            {
                                st.frame_refresh.record_lifecycle(&id, loader, state);
                            }
                            return;
                        };
                        let changed = name == "init" && !loader.is_empty() && entry.loader_id != loader;
                        if changed {
                            entry.loader_id = loader;
                            entry.frame.document = DocumentId::next();
                        }
                        (entry.frame.document, changed)
                    };
                    if changed {
                        st.isolated_worlds.retain(|(f, _), _| f != &id);
                        st.navigation_revision += u64::from(session.is_none());
                    }
                    doc
                };
                if let Some(state) = state {
                    self.emit(PageEvent::Loaded { frame: id, document: doc, state });
                }
            }
            "Page.domContentEventFired" | "Page.loadEventFired" if session.is_none() => {
                let target = {
                    let st = self.state.lock().unwrap();
                    st.main_frame
                        .as_ref()
                        .and_then(|id| st.frames.get(id).map(|e| (id.clone(), e.frame.document)))
                };
                if let Some((frame, document)) = target {
                    let state = if event.method == "Page.loadEventFired" {
                        LoadState::Load
                    } else {
                        LoadState::DomContentLoaded
                    };
                    self.emit(PageEvent::Loaded { frame, document, state });
                }
            }
            "Page.javascriptDialogOpening" => {
                let dialog = Dialog {
                    kind: DialogKind::from_wire(&str_of(params, "type")),
                    message: str_of(params, "message"),
                    default_prompt: str_of(params, "defaultPrompt"),
                    url: str_of(params, "url"),
                };
                {
                    let mut st = self.state.lock().unwrap();
                    st.dialog_scope = session;
                    st.dialog_open = true;
                    st.button_generation = st.button_generation.wrapping_add(1);
                    // A modal JS dialog interrupts pointer press state in Chromium.
                    st.buttons = 0;
                }
                self.emit(PageEvent::DialogOpened(dialog));
            }
            "Page.javascriptDialogClosed" => {
                let mut st = self.state.lock().unwrap();
                st.dialog_scope = None;
                st.dialog_open = false;
                drop(st);
                let accepted = params["result"].as_bool().unwrap_or(false);
                self.emit(PageEvent::DialogClosed { accepted });
            }
            "Page.windowOpen" => {
                self.emit(PageEvent::PopupOpened { url: str_of(params, "url") });
            }
            "Page.fileChooserOpened" => {
                let mut st = self.state.lock().unwrap();
                if !st.intercept_file_chooser {
                    return;
                }
                let named = str_of(params, "frameId");
                let Some((frame, document)) = file_chooser_frame(&st, &named, &session) else { return };
                st.file_chooser = Some(PendingFileChooser {
                    frame,
                    document,
                    backend_node_id: params.get("backendNodeId").and_then(Value::as_i64),
                });
                drop(st);
                self.file_chooser_watch.send_modify(|n| *n += 1);
            }
            "Input.dragIntercepted" => {
                self.state.lock().unwrap().drag_data = Some(params["data"].clone());
                self.drag_watch.send_modify(|n| *n += 1);
            }
            "Inspector.targetCrashed" | "Target.targetCrashed" if session.is_none() => {
                self.emit_closed(CloseReason::Crashed);
            }
            "Inspector.detached" if session.is_none() => {
                let reason = params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("detached")
                    .to_string();
                self.emit_closed(CloseReason::Detached(reason));
            }
            "Target.attachedToTarget" => {
                let child = str_of(params, "sessionId");
                let info = &params["targetInfo"];
                let kind = str_of(info, "type");
                let target_id = FrameId::from(str_of(info, "targetId"));
                let waiting = params["waitingForDebugger"].as_bool().unwrap_or(false);
                let shared = self.clone();
                if kind == "iframe" {
                    let parent_frame = info.get("parentFrameId").and_then(Value::as_str).map(FrameId::from);
                    self.state.lock().unwrap().sessions.insert(child.clone(), target_id.clone());
                    tokio::spawn(async move {
                        shared.attach_child(child, target_id, parent_frame, waiting).await;
                    });
                } else if waiting {
                    tokio::spawn(async move {
                        shared.wait_for_network_session(&child).await;
                        let _ = shared
                            .cdp
                            .send("Runtime.runIfWaitingForDebugger", json!({}), Some(&child))
                            .await;
                    });
                }
            }
            crate::wire::DEBUGGER_REATTACHED if session.is_none() => {
                // The old attachment's worlds and child sessions died with it; their frames come back with auto-attach.
                let removed = {
                    let mut st = self.state.lock().unwrap();
                    st.isolated_worlds.clear();
                    st.sessions.clear();
                    st.ready_sessions.clear();
                    st.dialog_scope = None;
                    st.dialog_open = false;
                    st.button_generation = st.button_generation.wrapping_add(1);
                    st.buttons = 0;
                    st.file_chooser = None;
                    st.drag_data = None;
                    // The new attachment starts without the tab's emulation overrides, so children don't get them either.
                    st.emulation = Default::default();
                    let ids: Vec<FrameId> = st.frames.values().filter(|e| e.session.is_some()).map(|e| e.frame.id.clone()).collect();
                    st.reattached_documents = st
                        .frames
                        .values()
                        .filter(|e| e.session.is_some() && !e.loader_id.is_empty())
                        .map(|e| (e.frame.id.clone(), (e.loader_id.clone(), e.frame.document)))
                        .collect();
                    for id in &ids {
                        Self::remove_frame_tree(&mut st, id);
                    }
                    st.reattach_generation += 1;
                    st.frame_refresh.reset();
                    ids
                };
                self.network_domain.lock().unwrap().emulating = false;
                for id in removed {
                    self.emit(PageEvent::FrameDetached(id));
                }
            }
            "Target.detachedFromTarget" => {
                let child = str_of(params, "sessionId");
                let removed = {
                    let mut st = self.state.lock().unwrap();
                    st.ready_sessions.remove(&child);
                    if st.sessions.remove(&child).is_some() {
                        let ids: Vec<FrameId> = st
                            .frames
                            .values()
                            .filter(|e| e.session.as_deref() == Some(child.as_str()))
                            .map(|e| e.frame.id.clone())
                            .collect();
                        for id in &ids {
                            st.frames.remove(id);
                            st.isolated_worlds.retain(|(f, _), _| f != id);
                        }
                        ids
                    } else {
                        Vec::new()
                    }
                };
                for id in removed {
                    self.emit(PageEvent::FrameDetached(id));
                }
            }
            _ => {}
        }
    }

    /// Whether new child targets start paused: network capture and emulation overrides both need to reach them before
    /// their first request or script.
    pub(crate) fn wait_for_debugger_on_start(&self) -> bool {
        let guard = self.network_domain.lock().unwrap();
        guard.capture || guard.emulating
    }

    /// Brings every attached child session in line with an emulation change the tab just took, and makes children
    /// that attach later start paused while any override is in force.
    async fn emulate_children(&self, change: &Emulation) {
        let _ordered = self.emulation_lock.lock().await;
        let capture = self.network_domain.lock().unwrap().capture;
        let (commands, sessions, active) = {
            let mut st = self.state.lock().unwrap();
            let commands = st.emulation.record(change, capture);
            (commands, st.sessions.keys().cloned().collect::<Vec<_>>(), st.emulation.active())
        };
        let toggled = {
            let mut guard = self.network_domain.lock().unwrap();
            let toggled = guard.emulating != active;
            guard.emulating = active;
            toggled && !guard.capture
        };
        if toggled {
            let params = json!({ "autoAttach": true, "waitForDebuggerOnStart": active, "flatten": true });
            let _ = self.cdp.send("Target.setAutoAttach", params.clone(), None).await;
            for session in &sessions {
                let _ = self.cdp.send("Target.setAutoAttach", params.clone(), Some(session)).await;
            }
        }
        for session in &sessions {
            for (method, params) in &commands {
                // A child can detach at any time; the rest still get the change.
                let _ = self.cdp.send(method, params.clone(), Some(session)).await;
            }
        }
    }

    async fn wait_for_network_session(&self, session: &str) {
        let mut rx = {
            let guard = self.network_domain.lock().unwrap();
            if !guard.capture || guard.enabled_sessions.contains(session) {
                return;
            }
            guard.session_ready.subscribe()
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                {
                    let guard = self.network_domain.lock().unwrap();
                    if !guard.capture || guard.enabled_sessions.contains(session) {
                        return;
                    }
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
    }

    async fn attach_child(
        self: Arc<Self>,
        session: String,
        target_id: FrameId,
        parent_frame: Option<FrameId>,
        waiting: bool,
    ) {
        let s = Some(session.as_str());
        // Before anything else, so a paused child runs nothing with the real values.
        {
            let _ordered = self.emulation_lock.lock().await;
            let overrides = self.state.lock().unwrap().emulation.commands();
            for (method, params) in overrides {
                let _ = self.cdp.send(method, params, s).await;
            }
        }
        if self.cdp.send("Page.enable", json!({}), s).await.is_ok() {
            self.state.lock().unwrap().ready_sessions.insert(session.clone());
        }
        let may_be_armed = {
            let st = self.state.lock().unwrap();
            st.intercept_file_chooser
        };
        if may_be_armed {
            let _transition = self.file_chooser_lock.lock().await;
            let generation = {
                let st = self.state.lock().unwrap();
                (st.intercept_file_chooser && st.ready_sessions.contains(&session)).then_some(st.file_chooser_generation)
            };
            if let Some(generation) = generation {
                if let Err(error) = self
                    .cdp
                    .send("Page.setInterceptFileChooserDialog", json!({ "enabled": true }), s)
                    .await
                    && !file_chooser_session_gone(&error)
                {
                    eprintln!("browse: arming file chooser interception in a child frame failed: {error}");
                }
                // A disarm may have started while the arm was in flight: it would have collected its sessions
                // before this one existed, so put this one back off.
                let current = {
                    let st = self.state.lock().unwrap();
                    st.intercept_file_chooser && st.file_chooser_generation == generation
                };
                if !current {
                    let _ = self
                        .cdp
                        .send("Page.setInterceptFileChooserDialog", json!({ "enabled": false }), s)
                        .await;
                }
            }
        }
        let _ = self
            .cdp
            .send("Page.setLifecycleEventsEnabled", json!({ "enabled": true }), s)
            .await;
        let tree = self.cdp.send("Page.getFrameTree", json!({}), s).await;
        let wait_for_debugger = self.wait_for_debugger_on_start();
        let _ = self
            .cdp
            .send(
                "Target.setAutoAttach",
                json!({ "autoAttach": true, "waitForDebuggerOnStart": wait_for_debugger, "flatten": true }),
                s,
            )
            .await;
        if waiting {
            self.wait_for_network_session(&session).await;
            let _ = self.cdp.send("Runtime.runIfWaitingForDebugger", json!({}), s).await;
        }
        if let Ok(tree) = tree {
            let previous_parent = {
                let st = self.state.lock().unwrap();
                if !st.sessions.contains_key(&session) {
                    return;
                }
                st.frames.get(&target_id).and_then(|e| e.frame.parent.clone())
            };
            let resolved_parent = parent_frame.or(previous_parent).map(|p| (target_id.clone(), p));
            let frames = self.merge_frame_tree(&tree["frameTree"], Some(&session), false, resolved_parent);
            for frame in frames {
                self.emit(PageEvent::FrameAttached(frame));
            }
        }
    }
}

struct PumpGuard(tokio::task::JoinHandle<()>);

impl Drop for PumpGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// CDP implementation of `TabDriver`, `CaptureDriver`, and `Screencast`.
pub struct CdpTabDriver {
    pub(crate) shared: Arc<Shared>,
    /// The CDP pipe for caller-driven commands (scoped on `with_eviction` views; `shared.cdp` stays unscoped for
    /// background pumps, captures, and object releases).
    pub(crate) cdp: Arc<dyn Cdp>,
    pump: Arc<PumpGuard>,
}

impl CdpTabDriver {
    pub fn new(cdp: Arc<dyn Cdp>) -> Arc<Self> {
        let mut raw_events = cdp.events();
        let (events, _) = broadcast::channel(2048);
        let (drag_watch, _) = watch::channel(0u64);
        let (file_chooser_watch, _) = watch::channel(0u64);
        let base_cdp = cdp.clone();
        let shared = Arc::new(Shared {
            cdp,
            world_name: eval::world_name(),
            state: Mutex::new(DriverState::default()),
            events: Mutex::new(Some(events)),
            drag_watch,
            file_chooser_watch,
            file_chooser_lock: tokio::sync::Mutex::new(()),
            page_init: tokio::sync::OnceCell::new(),
            reattach_lock: tokio::sync::Mutex::new(()),
            world_lock: tokio::sync::Mutex::new(()),
            emulation_lock: tokio::sync::Mutex::new(()),
            network_domain: Arc::new(Mutex::new(NetworkDomain::default())),
            network_bodies: Arc::new(Mutex::new(NetworkBodyMap::default())),
        });
        let pump_shared = shared.clone();
        let pump = tokio::spawn(async move {
            loop {
                match raw_events.recv().await {
                    Ok(event) => pump_shared.handle_cdp_event(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            pump_shared.emit_closed(CloseReason::Closed);
            pump_shared.events.lock().unwrap().take();
        });
        Arc::new(Self { shared, cdp: base_cdp, pump: Arc::new(PumpGuard(pump)) })
    }

    pub fn cdp(&self) -> &Arc<dyn Cdp> {
        &self.cdp
    }
}

#[async_trait]
impl TabDriver for CdpTabDriver {
    fn events(&self) -> broadcast::Receiver<PageEvent> {
        match self.shared.events.lock().unwrap().as_ref() {
            Some(sender) => sender.subscribe(),
            None => broadcast::channel(1).1,
        }
    }

    fn with_eviction(&self, budget: EvictionBudget) -> Option<Arc<dyn TabDriver>> {
        let cdp = self.shared.cdp.with_eviction(budget)?;
        let view: Arc<dyn TabDriver> = Arc::new(Self {
            shared: self.shared.clone(),
            cdp,
            pump: self.pump.clone(),
        });
        Some(view)
    }

    async fn frames(&self) -> DriverResult<Vec<Frame>> {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        let current = self.shared.ordered_frames();
        if !current.is_empty() {
            return Ok(current);
        }
        let tree = self
            .cdp
            .send("Page.getFrameTree", json!({}), None)
            .await
            .map_err(map_cdp_error)?;
        self.shared.merge_frame_tree(&tree["frameTree"], None, true, None);
        Ok(self.shared.ordered_frames())
    }

    async fn navigate(&self, url: &str, referrer: Option<&str>) -> DriverResult<Option<NavigationId>> {
        match self.shared.ensure_page_enabled(self.cdp.as_ref()).await {
            Ok(()) => {}
            // A blocked or detached tab can still navigate away via the extension's `chrome.tabs.update` fallback on
            // top-level `Page.navigate`; `page_init` stays unset so the next command initializes once reattached.
            Err(error) if error.allows_navigate_rescue() => {}
            Err(error) => return Err(error),
        }
        let mut params = json!({ "url": url });
        if let Some(referrer) = referrer {
            params["referrer"] = json!(referrer);
        }
        let result = self
            .cdp
            .send("Page.navigate", params, None)
            .await
            .map_err(map_cdp_error)?;
        if let Some(error) = result["errorText"].as_str().filter(|e| !e.is_empty())
            && error != "net::ERR_HTTP_RESPONSE_CODE_FAILURE"
        {
            let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
            let kind = if scheme == "data" {
                NavigationErrorKind::Blocked
            } else if error.contains("ERR_ABORTED") {
                NavigationErrorKind::Aborted
            } else {
                NavigationErrorKind::Failed
            };
            return Err(DriverError::Navigation(NavigationError {
                kind,
                detail: error.to_string(),
            }));
        }
        Ok(result["loaderId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(NavigationId::from))
    }

    async fn reload(&self, bypass_cache: bool) -> DriverResult<()> {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        self.cdp
            .send("Page.reload", json!({ "ignoreCache": bypass_cache }), None)
            .await
            .map_err(map_cdp_error)?;
        Ok(())
    }

    async fn traverse_history(&self, delta: i32) -> DriverResult<bool> {
        self.shared.ensure_page_enabled(self.cdp.as_ref()).await?;
        let history = self
            .cdp
            .send("Page.getNavigationHistory", json!({}), None)
            .await
            .map_err(map_cdp_error)?;
        let index = history["currentIndex"].as_i64().unwrap_or(0) + delta as i64;
        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        let Some(entry) = usize::try_from(index).ok().and_then(|i| entries.get(i)) else {
            return Ok(false);
        };
        self.cdp
            .send("Page.navigateToHistoryEntry", json!({ "entryId": entry["id"] }), None)
            .await
            .map_err(map_cdp_error)?;
        Ok(true)
    }

    async fn evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.eval_expression(realm, expression, opts).await
    }

    async fn call(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval {
        self.call_function(on, function, args, opts).await
    }

    async fn release(&self, refs: Vec<RemoteRef>) {
        self.release_refs(refs).await;
    }

    async fn adopt(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef> {
        self.adopt_node(node, world).await
    }

    async fn frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
        self.frame_element_ref(frame).await
    }

    async fn content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        self.content_frame_id(node).await
    }

    async fn set_files(&self, input: &RemoteRef, paths: &[PathBuf]) -> DriverResult<()> {
        let object_id = self.shared.object_id(input)?;
        let session = self.shared.session_for(&input.frame);
        let strings: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        self.shared
            .cdp
            .send(
                "DOM.setFileInputFiles",
                json!({ "objectId": object_id, "files": strings }),
                session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        Ok(())
    }

    fn prepare_file_chooser_interception(&self) -> FileChooserArm {
        self.prepare_file_chooser()
    }

    async fn arm_file_chooser_interception(&self, arm: FileChooserArm) -> DriverResult<()> {
        self.arm_file_chooser(arm).await
    }

    async fn disarm_file_chooser_interception(&self, arm: FileChooserArm) {
        self.disarm_file_chooser(arm).await;
    }

    async fn take_file_chooser(&self, timeout: Duration) -> DriverResult<Option<FileChooser>> {
        self.take_file_chooser_inner(timeout).await
    }

    fn flushes_move_on_down(&self) -> bool { true }

    fn attachment(&self) -> u64 {
        self.shared.attachment()
    }

    async fn pointer(&self, event: PointerEvent) -> DriverResult<()> {
        self.dispatch_pointer(event).await
    }

    async fn key(&self, event: KeyEvent) -> DriverResult<()> {
        self.cdp
            .send("Input.dispatchKeyEvent", input::key_event_params(&event), None)
            .await
            .map_err(map_cdp_error)?;
        Ok(())
    }

    async fn insert_text(&self, text: &str) -> DriverResult<()> {
        self.cdp
            .send("Input.insertText", json!({ "text": text }), None)
            .await
            .map_err(map_cdp_error)?;
        Ok(())
    }

    async fn drag(&self, from: (f64, f64), to: (f64, f64), steps: &[PointerStep], modifiers: Modifiers) -> DragDelivery {
        self.dispatch_drag(from, to, steps, modifiers).await
    }

    async fn answer_dialog(&self, accept: bool, text: Option<&str>) -> DriverResult<()> {
        let scope = self.shared.state.lock().unwrap().dialog_scope.clone();
        let mut params = json!({ "accept": accept });
        if let Some(text) = text {
            params["promptText"] = json!(text);
        }
        let answered = self.shared.cdp.send("Page.handleJavaScriptDialog", params, scope.as_deref()).await;
        let no_dialog = matches!(&answered, Err(CdpError::Protocol(message)) if message.contains("No dialog is showing"));
        if answered.is_ok() || no_dialog {
            let mut st = self.shared.state.lock().unwrap();
            st.dialog_scope = None;
            st.dialog_open = false;
        }
        if no_dialog {
            return Err(DriverError::NoDialog);
        }
        answered.map_err(map_cdp_error)?;
        Ok(())
    }

    async fn viewport(&self) -> DriverResult<Viewport> {
        let metrics = self
            .cdp
            .send("Page.getLayoutMetrics", json!({}), None)
            .await
            .map_err(map_cdp_error)?;
        let css = metrics.get("cssVisualViewport").or_else(|| metrics.get("visualViewport"));
        let number = |value: Option<&Value>, key: &str| value.and_then(|v| v.get(key)).and_then(Value::as_f64);
        let width = number(css, "clientWidth").unwrap_or(1280.0);
        let height = number(css, "clientHeight").unwrap_or(720.0);
        let content = metrics.get("cssContentSize").or_else(|| metrics.get("contentSize"));
        let device_width = number(metrics.get("visualViewport"), "clientWidth");
        let zoom = number(css, "zoom").unwrap_or(1.0);
        let device_pixel_ratio = match (device_width, metrics.get("cssVisualViewport")) {
            (Some(device), Some(_)) if width > 0.0 => (device / width / zoom.max(f64::EPSILON)).max(0.1),
            _ => 1.0,
        };
        let layout = metrics.get("cssLayoutViewport");
        let layout_width = number(layout, "clientWidth").filter(|w| *w > 0.0);
        let layout_height = number(layout, "clientHeight").filter(|h| *h > 0.0);
        Ok(Viewport {
            page_x: number(css, "pageX").unwrap_or(0.0),
            page_y: number(css, "pageY").unwrap_or(0.0),
            width,
            height,
            layout_width,
            layout_height,
            content_width: number(content, "width").unwrap_or(width),
            content_height: number(content, "height").unwrap_or(height),
            device_pixel_ratio: (device_pixel_ratio * 1000.0).round() / 1000.0,
            page_zoom: if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 },
        })
    }

    async fn screenshot(&self, shot: Screenshot) -> DriverResult<Image> {
        self.take_screenshot(shot).await
    }

    async fn emulate(&self, change: Emulation) -> DriverResult<()> {
        let change_for_children = change.clone();
        match change {
            Emulation::Viewport(None) => {
                self.shared
                    .cdp
                    .send("Emulation.clearDeviceMetricsOverride", json!({}), None)
                    .await
                    .map_err(map_cdp_error)?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                self.shared
                    .cdp
                    .send("Emulation.clearDeviceMetricsOverride", json!({}), None)
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Viewport(Some(v)) => {
                self.shared
                    .cdp
                    .send(
                        "Emulation.setDeviceMetricsOverride",
                        json!({
                            "width": v.width,
                            "height": v.height,
                            "deviceScaleFactor": v.device_scale_factor,
                            "mobile": v.mobile,
                        }),
                        None,
                    )
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Media(override_) => {
                let features: Vec<Value> = override_
                    .features
                    .iter()
                    .map(|f| json!({ "name": f.name, "value": f.value }))
                    .collect();
                self.shared
                    .cdp
                    .send(
                        "Emulation.setEmulatedMedia",
                        json!({ "media": override_.media, "features": features }),
                        None,
                    )
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::UserAgent(agent) => {
                self.shared
                    .cdp
                    .send(
                        "Emulation.setUserAgentOverride",
                        crate::ua::user_agent_override_params(agent.as_deref()),
                        None,
                    )
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Geolocation(None) => {
                self.shared
                    .cdp
                    .send("Emulation.clearGeolocationOverride", json!({}), None)
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Geolocation(Some(geo)) => {
                self.shared
                    .cdp
                    .send(
                        "Emulation.setGeolocationOverride",
                        json!({
                            "latitude": geo.latitude,
                            "longitude": geo.longitude,
                            "accuracy": geo.accuracy,
                        }),
                        None,
                    )
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Touch(max_points) => {
                let enabled = max_points.is_some();
                let points = max_points.unwrap_or(1);
                self.shared
                    .cdp
                    .send(
                        "Emulation.setTouchEmulationEnabled",
                        json!({ "enabled": enabled, "maxTouchPoints": points }),
                        None,
                    )
                    .await
                    .map_err(map_cdp_error)?;
            }
            Emulation::Offline(offline) => {
                let conditions = json!({
                    "offline": offline,
                    "latency": 0,
                    "downloadThroughput": -1,
                    "uploadThroughput": -1,
                });
                if offline {
                    self.shared
                        .cdp
                        .send("Network.enable", json!({}), None)
                        .await
                        .map_err(map_cdp_error)?;
                    self.shared
                        .cdp
                        .send("Network.emulateNetworkConditions", conditions, None)
                        .await
                        .map_err(map_cdp_error)?;
                    self.shared.network_domain.lock().unwrap().offline = true;
                } else {
                    let _ = self
                        .shared
                        .cdp
                        .send("Network.emulateNetworkConditions", conditions, None)
                        .await;
                    let should_disable = {
                        let mut guard = self.shared.network_domain.lock().unwrap();
                        guard.offline = false;
                        !guard.capture
                    };
                    if should_disable {
                        let _ = self.shared.cdp.send("Network.disable", json!({}), None).await;
                    }
                }
            }
        }
        self.shared.emulate_children(&change_for_children).await;
        Ok(())
    }

    async fn interrupt(&self, frame: Option<&FrameId>) -> DriverResult<()> {
        let session = frame.and_then(|id| self.shared.session_for(id));
        let root = self.shared.cdp.send("Runtime.terminateExecution", json!({}), None);
        let child = async {
            match session.as_deref() {
                Some(s) => self.shared.cdp.send("Runtime.terminateExecution", json!({}), Some(s)).await,
                None => Ok(Value::Null),
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(1_000), async {
            let _ = tokio::join!(root, child);
        })
        .await;
        Ok(())
    }

    async fn print_pdf(&self, options: PdfOptions) -> DriverResult<Vec<u8>> {
        let result = self.shared.cdp.send("Page.printToPDF", pdf::params(&options), None).await.map_err(map_cdp_error)?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| DriverError::Protocol("Chrome returned no PDF".into()))?;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| DriverError::Protocol(format!("invalid PDF data: {error}")))
    }

    async fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> DriverResult<NetQuiet> {
        match self.shared.cdp.network_quiet(quiet, max, disarm).await.map_err(map_cdp_error)? {
            Some(answer) => Ok(answer),
            None => Err(DriverError::Unsupported("network_quiet")),
        }
    }

    fn capture(&self) -> &dyn CaptureDriver {
        self
    }
}

#[async_trait]
impl CaptureDriver for CdpTabDriver {
    async fn console(&self) -> DriverResult<Subscription<ConsoleEvent>> {
        let wait_for_debugger = self.shared.wait_for_debugger_on_start();
        console::start(self.shared.cdp.clone(), wait_for_debugger).await
    }

    async fn network(&self, opts: NetworkOptions) -> DriverResult<Subscription<NetworkEvent>> {
        network::start(
            self.shared.cdp.clone(),
            self.shared.network_domain.clone(),
            self.shared.network_bodies.clone(),
            opts,
        )
        .await
    }

    async fn body(&self, request: &RequestId, kind: BodyKind) -> DriverResult<Option<Vec<u8>>> {
        network::fetch_body(self.shared.cdp.as_ref(), &self.shared.network_bodies, request, kind).await
    }

    fn screencast(&self) -> Option<&dyn Screencast> {
        Some(self)
    }
}

#[async_trait]
impl Screencast for CdpTabDriver {
    async fn start(&self, options: ScreencastOptions) -> DriverResult<Subscription<ScreencastFrame>> {
        screencast::start(self.shared.cdp.clone(), options).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CDP connection that answers `Page.handleJavaScriptDialog` as Chrome does with no dialog showing.
    struct DialogCdp {
        events: broadcast::Sender<CdpEvent>,
    }

    #[async_trait]
    impl Cdp for DialogCdp {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.handleJavaScriptDialog" => Err(CdpError::Protocol("No dialog is showing".into())),
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    /// Records each command and holds every answer until the test opens the gate.
    struct GatedCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<String>>,
        gate: watch::Sender<bool>,
    }

    #[async_trait]
    impl Cdp for GatedCdp {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push(method.to_string());
            let _ = self.gate.subscribe().wait_for(|open| *open).await;
            match method {
                "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "about:blank", "loaderId": "l1" } } })),
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn page_setup_sends_its_commands_together_and_auto_attaches_after_the_frame_tree() {
        let cdp = Arc::new(GatedCdp { events: broadcast::channel(16).0, sent: Mutex::new(Vec::new()), gate: watch::channel(false).0 });
        let driver = CdpTabDriver::new(cdp.clone());
        let frames = tokio::spawn(async move { driver.frames().await });
        let sent = || cdp.sent.lock().unwrap().clone();
        for _ in 0..100 {
            if sent().len() >= 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        // Nothing has answered yet, and three of the four are already out (no unconditional focus emulation).
        assert_eq!(sent(), ["Page.enable", "Page.setLifecycleEventsEnabled", "Page.getFrameTree"]);
        cdp.gate.send_replace(true);
        let frames = frames.await.unwrap().unwrap();
        assert_eq!(frames.iter().map(|f| f.id.to_string()).collect::<Vec<_>>(), ["main"]);
        assert_eq!(sent().last().map(String::as_str), Some("Target.setAutoAttach"));
        assert_eq!(sent().len(), 4);
        assert!(!sent().iter().any(|m| m == "Emulation.setFocusEmulationEnabled"));
    }

    #[tokio::test]
    async fn answering_with_no_dialog_showing_says_so() {
        let cdp = Arc::new(DialogCdp { events: broadcast::channel(16).0 });
        let driver = CdpTabDriver::new(cdp);
        assert!(matches!(driver.answer_dialog(true, None).await, Err(DriverError::NoDialog)));
    }

    /// Answers like a page whose main frame is `main`. A method named in `gate` waits for `open`, and one named in
    /// `fail` fails, as a command can while another extension's UI holds the tab.
    struct TreeCdp {
        events: broadcast::Sender<CdpEvent>,
        main: Mutex<String>,
        gate: Mutex<Option<&'static str>>,
        fail: Mutex<Option<&'static str>>,
        entered: std::sync::atomic::AtomicUsize,
        open: tokio::sync::Notify,
    }

    impl TreeCdp {
        fn new() -> Arc<Self> {
            Arc::new(TreeCdp {
                events: broadcast::channel(16).0,
                main: Mutex::new("A".into()),
                gate: Mutex::new(None),
                fail: Mutex::new(None),
                entered: Default::default(),
                open: tokio::sync::Notify::new(),
            })
        }
    }

    #[async_trait]
    impl Cdp for TreeCdp {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            if *self.gate.lock().unwrap() == Some(method) {
                let opened = self.open.notified();
                self.entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                opened.await;
            }
            if *self.fail.lock().unwrap() == Some(method) {
                return Err(CdpError::Protocol(format!("{method} failed")));
            }
            match method {
                "Page.getFrameTree" => {
                    let main = self.main.lock().unwrap().clone();
                    Ok(json!({ "frameTree": { "frame": { "id": main, "loaderId": format!("loader-{main}"), "url": "https://example.com/" } } }))
                }
                _ => Ok(json!({})),
            }
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    /// Sends the relay's reattach event and waits until the driver has counted `generation` of them.
    async fn reattach(driver: &CdpTabDriver, cdp: &TreeCdp, generation: u64) {
        cdp.events.send(CdpEvent { method: DEBUGGER_REATTACHED.into(), params: json!({}), session_id: None }).unwrap();
        for _ in 0..200 {
            if driver.shared.state.lock().unwrap().reattach_generation >= generation {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the driver never saw reattach {generation}");
    }

    fn pending(driver: &CdpTabDriver) -> bool {
        driver.shared.pending_reattach().is_some()
    }

    async fn main_frame(driver: &CdpTabDriver) -> String {
        driver.frames().await.unwrap()[0].id.as_str().to_string()
    }

    /// After the relay attaches the debugger again, the driver drops the old attachment's worlds and reads the frame
    /// tree again, reporting a main frame that changed meanwhile.
    #[tokio::test]
    async fn a_reattach_drops_old_worlds_and_reads_the_frame_tree_again() {
        let cdp = TreeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        let mut events = driver.events();
        assert_eq!(main_frame(&driver).await, "A");
        driver.shared.state.lock().unwrap().isolated_worlds.insert((FrameId::from("A"), DocumentId(1)), 7);

        *cdp.main.lock().unwrap() = "B".into();
        reattach(&driver, &cdp, 1).await;
        assert!(driver.shared.state.lock().unwrap().isolated_worlds.is_empty());

        let frames = driver.frames().await.unwrap();
        assert_eq!(frames.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), vec!["B"]);
        assert!(!pending(&driver));
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(match event {
                PageEvent::FrameDetached(id) => format!("detached {}", id.as_str()),
                PageEvent::FrameAttached(frame) => format!("attached {}", frame.id.as_str()),
                PageEvent::Committed { frame, .. } => format!("committed {}", frame.as_str()),
                _ => continue,
            });
        }
        assert_eq!(seen, vec!["detached A", "attached B", "committed B"]);
    }

    /// A handle from before a reattach is stale instead of naming whatever object the new attachment gave its id
    /// (browse's helpers id naming an iframe element made later), and one made after it works.
    #[tokio::test]
    async fn a_handle_from_before_a_reattach_is_stale() {
        let cdp = TreeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        assert_eq!(main_frame(&driver).await, "A");
        let handle = |attachment| Shared::remote_ref(attachment, FrameId::from("A"), World::Isolated, DocumentId(1), "1.2.1");
        let old = handle(driver.attachment());
        let options = CallOptions { returns: browse_core::Returns::Json, await_promise: false, user_activation: false };
        assert!(driver.call(&Receiver::Ref(old.clone()), "function () {}", &[], options).await.is_ok());

        reattach(&driver, &cdp, 1).await;
        assert_eq!(driver.attachment(), 1);
        assert!(matches!(driver.call(&Receiver::Ref(old.clone()), "function () {}", &[], options).await, Err(DriverError::Stale)));
        let new = handle(driver.attachment());
        assert!(matches!(driver.call(&Receiver::Ref(new.clone()), "function (a) {}", &[Arg::Ref(old)], options).await, Err(DriverError::Stale)));
        assert!(driver.call(&Receiver::Ref(new), "function () {}", &[], options).await.is_ok());
    }

    /// A cross-origin iframe a reattach dropped keeps its document when Chrome announces it again with the same
    /// loader, so snapshot refs taken in it still hold; a new loader is a new document.
    #[tokio::test]
    async fn a_cross_origin_iframe_back_after_a_reattach_keeps_its_document() {
        let cdp = TreeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        assert_eq!(main_frame(&driver).await, "A");
        let tree = |id: &str, loader: &str| json!({ "frame": { "id": id, "parentId": "A", "loaderId": loader, "url": "https://other.example/form" } });
        driver.shared.merge_frame_tree(&tree("F", "L1"), Some("s1"), true, None);
        driver.shared.merge_frame_tree(&tree("G", "L2"), Some("s2"), true, None);
        let document = |id: &str| driver.shared.state.lock().unwrap().frames.get(&FrameId::from(id)).map(|e| e.frame.document);
        let (f, g) = (document("F").unwrap(), document("G").unwrap());

        reattach(&driver, &cdp, 1).await;
        assert_eq!(document("F"), None);
        driver.shared.merge_frame_tree(&tree("F", "L1"), Some("s3"), true, None);
        driver.shared.merge_frame_tree(&tree("G", "L3"), Some("s4"), true, None);
        assert_eq!(document("F"), Some(f));
        assert_ne!(document("G"), Some(g));
    }

    /// A caller canceled at any step of catching up (a snapshot's deadline) leaves the reattach for the next caller.
    #[tokio::test]
    async fn a_catch_up_canceled_at_any_step_is_finished_by_the_next_call() {
        for step in ["Page.setLifecycleEventsEnabled", "Page.getFrameTree", "Target.setAutoAttach"] {
            let cdp = TreeCdp::new();
            let driver = CdpTabDriver::new(cdp.clone());
            assert_eq!(main_frame(&driver).await, "A");
            *cdp.main.lock().unwrap() = "B".into();
            reattach(&driver, &cdp, 1).await;

            *cdp.gate.lock().unwrap() = Some(step);
            assert!(tokio::time::timeout(Duration::from_millis(30), driver.frames()).await.is_err(), "{step} holds the call");
            assert_eq!(cdp.entered.load(std::sync::atomic::Ordering::SeqCst), 1, "{step}");
            assert!(pending(&driver), "canceled at {step}, the reattach is still pending");

            *cdp.gate.lock().unwrap() = None;
            assert_eq!(main_frame(&driver).await, "B", "{step}");
            assert!(!pending(&driver), "{step}");
        }
    }

    /// A step that fails (auto-attach refused) leaves the reattach pending, and the error reaches the caller.
    #[tokio::test]
    async fn a_failed_catch_up_step_leaves_the_reattach_pending() {
        for step in ["Page.setLifecycleEventsEnabled", "Page.getFrameTree", "Target.setAutoAttach"] {
            let cdp = TreeCdp::new();
            let driver = CdpTabDriver::new(cdp.clone());
            assert_eq!(main_frame(&driver).await, "A");
            reattach(&driver, &cdp, 1).await;
            *cdp.fail.lock().unwrap() = Some(step);
            assert!(driver.frames().await.is_err(), "{step}");
            assert!(pending(&driver), "{step}");
            *cdp.fail.lock().unwrap() = None;
            driver.frames().await.unwrap();
            assert!(!pending(&driver), "{step}");
        }
    }

    /// Callers during a catch-up wait for it instead of going ahead on the old frames, and a reattach that comes
    /// meanwhile is caught up with on the next call.
    #[tokio::test]
    async fn callers_wait_for_a_catch_up_and_a_newer_reattach_stays_pending() {
        let cdp = TreeCdp::new();
        let driver = Arc::new(CdpTabDriver::new(cdp.clone()));
        assert_eq!(main_frame(&driver).await, "A");
        *cdp.main.lock().unwrap() = "B".into();
        reattach(&driver, &cdp, 1).await;

        *cdp.gate.lock().unwrap() = Some("Page.getFrameTree");
        let first = tokio::spawn({
            let driver = driver.clone();
            async move { main_frame(&driver).await }
        });
        for _ in 0..200 {
            if cdp.entered.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(cdp.entered.load(std::sync::atomic::Ordering::SeqCst), 1);
        let second = tokio::spawn({
            let driver = driver.clone();
            async move { main_frame(&driver).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!second.is_finished(), "the second caller waits for the catch-up");

        reattach(&driver, &cdp, 2).await;
        *cdp.gate.lock().unwrap() = None;
        cdp.open.notify_waiters();
        assert_eq!(first.await.unwrap(), "B");
        assert_eq!(second.await.unwrap(), "B");
        // The second caller caught up with the reattach that came while the first was catching up.
        assert!(!pending(&driver));
        assert_eq!(driver.shared.state.lock().unwrap().recovered_generation, 2);
    }

    /// A transport with the extension's network-quiet signal: `None` when it can't tell.
    struct QuietCdp {
        events: broadcast::Sender<CdpEvent>,
        answer: Option<NetQuiet>,
    }

    #[async_trait]
    impl Cdp for QuietCdp {
        async fn send(&self, _: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            Ok(json!({}))
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
        async fn network_quiet(&self, _: Duration, _: Duration, _: NetQuietDisarm) -> Result<Option<NetQuiet>, CdpError> {
            Ok(self.answer)
        }
    }

    #[tokio::test]
    async fn network_quiet_comes_from_the_transport_or_is_unsupported() {
        let plain = CdpTabDriver::new(Arc::new(DialogCdp { events: broadcast::channel(16).0 }));
        let quiet = Duration::from_millis(120);
        assert!(matches!(plain.network_quiet(quiet, quiet, NetQuietDisarm::Never).await, Err(DriverError::Unsupported("network_quiet"))));
        let unarmed = CdpTabDriver::new(Arc::new(QuietCdp { events: broadcast::channel(16).0, answer: None }));
        assert!(matches!(unarmed.network_quiet(quiet, quiet, NetQuietDisarm::Never).await, Err(DriverError::Unsupported(_))));
        let answer = NetQuiet { quiet: true, inflight: 0, since_last: quiet };
        let armed = CdpTabDriver::new(Arc::new(QuietCdp { events: broadcast::channel(16).0, answer: Some(answer) }));
        assert_eq!(armed.network_quiet(quiet, quiet, NetQuietDisarm::Never).await.unwrap(), answer);
    }

    /// Records each command with the session it went to.
    struct SessionCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Option<String>, Value)>>,
    }

    #[async_trait]
    impl Cdp for SessionCdp {
        async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), session.map(str::to_string), params));
            Ok(json!({}))
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    impl SessionCdp {
        fn attach_iframe(&self, session: &str, waiting: bool) {
            let _ = self.events.send(CdpEvent {
                method: "Target.attachedToTarget".into(),
                params: json!({
                    "sessionId": session,
                    "targetInfo": { "type": "iframe", "targetId": format!("frame-{session}") },
                    "waitingForDebugger": waiting,
                }),
                session_id: None,
            });
        }

        fn sent_to(&self, session: &str) -> Vec<String> {
            let sent = self.sent.lock().unwrap();
            sent.iter().filter(|(_, s, _)| s.as_deref() == Some(session)).map(|(m, _, _)| m.clone()).collect()
        }

        async fn until(&self, done: impl Fn(&Self) -> bool) {
            for _ in 0..200 {
                if done(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("timed out waiting for commands: {:?}", self.sent.lock().unwrap());
        }
    }

    #[tokio::test]
    async fn emulation_reaches_cross_site_iframes_attached_before_and_after() {
        let cdp = Arc::new(SessionCdp { events: broadcast::channel(16).0, sent: Mutex::new(Vec::new()) });
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach_iframe("early", false);
        cdp.until(|c| c.sent_to("early").iter().any(|m| m == "Target.setAutoAttach")).await;

        driver.emulate(Emulation::UserAgent(Some("TestAgent/1.0".into()))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        let early = cdp.sent_to("early");
        assert!(early.iter().any(|m| m == "Emulation.setUserAgentOverride"));
        assert!(early.iter().any(|m| m == "Network.emulateNetworkConditions"));
        // New children start paused while an override is in force.
        assert!(cdp.sent.lock().unwrap().iter().any(|(m, s, p)| {
            m == "Target.setAutoAttach" && s.is_none() && p["waitForDebuggerOnStart"] == json!(true)
        }));

        cdp.attach_iframe("late", true);
        cdp.until(|c| c.sent_to("late").iter().any(|m| m == "Runtime.runIfWaitingForDebugger")).await;
        let late = cdp.sent_to("late");
        let position = |method: &str| late.iter().position(|m| m == method).unwrap();
        assert!(position("Emulation.setUserAgentOverride") < position("Runtime.runIfWaitingForDebugger"));
        assert!(position("Network.emulateNetworkConditions") < position("Runtime.runIfWaitingForDebugger"));

        driver.emulate(Emulation::UserAgent(None)).await.unwrap();
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert!(cdp.sent.lock().unwrap().iter().any(|(m, s, p)| {
            m == "Target.setAutoAttach" && s.is_none() && p["waitForDebuggerOnStart"] == json!(false)
        }));
        assert!(cdp.sent_to("late").iter().any(|m| m == "Network.disable"));
    }

    fn last_root_auto_attach_waits(cdp: &SessionCdp) -> Option<bool> {
        let sent = cdp.sent.lock().unwrap();
        sent.iter()
            .rev()
            .find(|(m, s, _)| m == "Target.setAutoAttach" && s.is_none())
            .and_then(|(_, _, p)| p["waitForDebuggerOnStart"].as_bool())
    }

    #[tokio::test]
    async fn starting_console_capture_while_emulating_keeps_new_iframes_paused() {
        let cdp = Arc::new(SessionCdp { events: broadcast::channel(16).0, sent: Mutex::new(Vec::new()) });
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Touch(Some(5))).await.unwrap();
        assert_eq!(last_root_auto_attach_waits(&cdp), Some(true));
        let _console = driver.console().await.unwrap();
        assert_eq!(last_root_auto_attach_waits(&cdp), Some(true));
    }

    #[tokio::test]
    async fn a_reattach_drops_the_overrides_children_would_get() {
        let cdp = Arc::new(SessionCdp { events: broadcast::channel(16).0, sent: Mutex::new(Vec::new()) });
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::UserAgent(Some("TestAgent/1.0".into()))).await.unwrap();
        cdp.events.send(CdpEvent { method: DEBUGGER_REATTACHED.into(), params: json!({}), session_id: None }).unwrap();
        cdp.until(|_| !driver.shared.wait_for_debugger_on_start()).await;
        cdp.attach_iframe("after", false);
        cdp.until(|c| c.sent_to("after").iter().any(|m| m == "Target.setAutoAttach")).await;
        assert!(!cdp.sent_to("after").iter().any(|m| m == "Emulation.setUserAgentOverride"));
    }

    struct PrerenderCdp {
        events: broadcast::Sender<CdpEvent>,
        tree: Mutex<Value>,
        tree_error: Mutex<Option<CdpError>>,
        tree_calls: std::sync::atomic::AtomicUsize,
        gate_tree: Mutex<bool>,
        entered: std::sync::atomic::AtomicUsize,
        open: tokio::sync::Notify,
        world_error: Mutex<Option<String>>,
    }

    impl PrerenderCdp {
        fn new(tree: Value) -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(32).0,
                tree: Mutex::new(tree),
                tree_error: Mutex::new(None),
                tree_calls: Default::default(),
                gate_tree: Mutex::new(false),
                entered: Default::default(),
                open: tokio::sync::Notify::new(),
                world_error: Mutex::new(None),
            })
        }

        fn send_event(&self, method: &str, params: Value, session_id: Option<&str>) {
            self.events
                .send(CdpEvent { method: method.into(), params, session_id: session_id.map(str::to_string) })
                .unwrap();
        }
    }

    #[async_trait]
    impl Cdp for PrerenderCdp {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            match method {
                "Page.getFrameTree" => {
                    self.tree_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if *self.gate_tree.lock().unwrap() {
                        let opened = self.open.notified();
                        self.entered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        opened.await;
                    }
                    if let Some(error) = self.tree_error.lock().unwrap().take() {
                        return Err(error);
                    }
                    Ok(self.tree.lock().unwrap().clone())
                }
                "Page.createIsolatedWorld" => {
                    if let Some(error) = self.world_error.lock().unwrap().take() {
                        return Err(CdpError::Protocol(error));
                    }
                    Ok(json!({ "executionContextId": 42 }))
                }
                _ => Ok(json!({})),
            }
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    fn frame_tree(id: &str, loader: &str, url: &str) -> Value {
        json!({ "frameTree": { "frame": { "id": id, "loaderId": loader, "url": url } } })
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn an_unannounced_frame_event_reconciles_a_swapped_main_frame() {
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        let mut events = driver.events();
        assert_eq!(main_frame(&driver).await, "A");

        // An isolated world and OOPIF under A should be dropped; an OOPIF already attached under B stays.
        driver.shared.state.lock().unwrap().isolated_worlds.insert((FrameId::from("A"), DocumentId(1)), 7);
        driver.shared.merge_frame_tree(
            &json!({ "frame": { "id": "old-oopif", "parentId": "A", "loaderId": "lo", "url": "https://other.example/a" } }),
            Some("s-old"),
            false,
            None,
        );
        driver.shared.merge_frame_tree(
            &json!({ "frame": { "id": "new-oopif", "parentId": "B", "loaderId": "ln", "url": "https://other.example/b" } }),
            Some("s-new"),
            false,
            None,
        );

        let new_oopif_doc = driver.shared.state.lock().unwrap().frames[&FrameId::from("new-oopif")].frame.document;

        // Include `new-oopif` in the root tree to verify root reconciliation does not clobber OOPIF ownership.
        *cdp.tree.lock().unwrap() = json!({
            "frameTree": {
                "frame": { "id": "B", "loaderId": "lB", "url": "https://example.com/target" },
                "childFrames": [{ "frame": { "id": "new-oopif", "parentId": "B", "loaderId": "", "url": "about:blank" } }]
            }
        });
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "B", "loaderId": "lB", "name": "DOMContentLoaded" }), None);

        wait_for("main frame B", || driver.shared.state.lock().unwrap().main_frame.as_ref().is_some_and(|id| id.as_str() == "B")).await;
        {
            let st = driver.shared.state.lock().unwrap();
            assert!(!st.frames.contains_key(&FrameId::from("A")));
            assert!(!st.frames.contains_key(&FrameId::from("old-oopif")));
            let oopif = st.frames.get(&FrameId::from("new-oopif")).expect("new-oopif preserved");
            assert_eq!(oopif.session.as_deref(), Some("s-new"));
            assert_eq!(oopif.loader_id, "ln");
            assert_eq!(oopif.frame.document, new_oopif_doc);
            assert_eq!(oopif.frame.url, "https://other.example/b");
            assert!(st.isolated_worlds.is_empty());
        }
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            seen.push(match event {
                PageEvent::FrameDetached(id) => format!("detached {}", id.as_str()),
                PageEvent::FrameAttached(frame) => format!("attached {}", frame.id.as_str()),
                PageEvent::Committed { frame, url, .. } => format!("committed {} {url}", frame.as_str()),
                PageEvent::Loaded { frame, state: LoadState::DomContentLoaded, .. } => format!("dcl {}", frame.as_str()),
                _ => continue,
            });
        }
        assert_eq!(seen, vec!["detached A", "attached B", "committed B https://example.com/target", "dcl B"]);
    }

    #[tokio::test]
    async fn unannounced_frame_refreshes_coalesce_and_do_not_loop_on_absent_frames() {
        use std::sync::atomic::Ordering;
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        let mut events = driver.events();
        assert_eq!(main_frame(&driver).await, "A");
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 1);

        // Child-session events never trigger a root Page.getFrameTree.
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "CHILD_UNKNOWN", "name": "load" }), Some("s1"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 1);

        // Multiple root-session events for the same unknown frame coalesce into one lookup.
        *cdp.gate_tree.lock().unwrap() = true;
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "GHOST" }), None);
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "GHOST", "name": "load" }), None);
        cdp.send_event("Page.navigatedWithinDocument", json!({ "frameId": "GHOST", "url": "https://example.com/x" }), None);
        wait_for("gated getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;
        *cdp.gate_tree.lock().unwrap() = false;
        cdp.open.notify_waiters();
        wait_for("first GHOST probe settled", || {
            cdp.tree_calls.load(Ordering::SeqCst) == 2 && !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()
        })
        .await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 2);

        // One subsequent event may re-probe in case the first was premature; after that GHOST is suppressed.
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "GHOST", "name": "networkIdle" }), None);
        wait_for("second GHOST probe settled", || {
            cdp.tree_calls.load(Ordering::SeqCst) == 3 && !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()
        })
        .await;
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "GHOST", "name": "load" }), None);
        // A frame explicitly detached never triggers a refresh on trailing events.
        cdp.send_event("Page.frameAttached", json!({ "frameId": "SUB", "parentFrameId": "A" }), None);
        cdp.send_event("Page.frameDetached", json!({ "frameId": "SUB", "reason": "remove" }), None);
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "SUB" }), None);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 3);

        // A newly discovered child iframe attaches without emitting a spurious Committed for A or the child.
        *cdp.tree.lock().unwrap() = json!({
            "frameTree": {
                "frame": { "id": "A", "loaderId": "lA", "url": "https://example.com/start" },
                "childFrames": [{ "frame": { "id": "KID", "parentId": "A", "loaderId": "lK", "url": "https://example.com/kid" } }]
            }
        });
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "KID", "loaderId": "lK", "name": "load" }), None);
        wait_for("child KID", || driver.shared.state.lock().unwrap().frames.contains_key(&FrameId::from("KID"))).await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 4);
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, PageEvent::Committed { .. }), "unexpected commit: {event:?}");
        }
    }

    #[tokio::test]
    async fn a_stale_unannounced_frame_refresh_is_dropped_after_reattach() {
        use std::sync::atomic::Ordering;
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        assert_eq!(main_frame(&driver).await, "A");

        *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/stale");
        *cdp.gate_tree.lock().unwrap() = true;
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "B" }), None);
        wait_for("gated getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;

        cdp.send_event(DEBUGGER_REATTACHED, json!({}), None);
        wait_for("reattach 1", || driver.shared.state.lock().unwrap().reattach_generation == 1).await;

        *cdp.gate_tree.lock().unwrap() = false;
        cdp.open.notify_waiters();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(driver.shared.state.lock().unwrap().main_frame.as_ref().map(FrameId::as_str), Some("A"));
        assert!(pending(&driver));
    }

    #[tokio::test]
    async fn unannounced_frame_refresh_recovers_from_failed_and_premature_probes() {
        use std::sync::atomic::Ordering;
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        assert_eq!(main_frame(&driver).await, "A");

        // Protocol failure and timeout do not permanently suppress B.
        for (expected, error) in [(2, CdpError::Protocol("busy".into())), (3, CdpError::Timeout(5000))] {
            *cdp.tree_error.lock().unwrap() = Some(error);
            cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "B" }), None);
            wait_for("failed probe settled", || {
                cdp.tree_calls.load(Ordering::SeqCst) == expected
                    && !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()
            })
            .await;
        }

        // A premature probe that observes A still allows B's later activation event to reconcile.
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "B" }), None);
        wait_for("premature probe settled", || {
            cdp.tree_calls.load(Ordering::SeqCst) == 4 && !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()
        })
        .await;
        assert_eq!(driver.shared.state.lock().unwrap().main_frame.as_ref().map(FrameId::as_str), Some("A"));

        *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/target");
        cdp.send_event("Page.lifecycleEvent", json!({ "frameId": "B", "loaderId": "lB", "name": "DOMContentLoaded" }), None);
        wait_for("main frame B", || {
            let st = driver.shared.state.lock().unwrap();
            st.main_frame.as_ref().is_some_and(|id| id.as_str() == "B") && !st.frame_refresh.is_in_flight()
        })
        .await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 5);

        // Repeated failures for the same ID remain bounded.
        for expected in 6..=8 {
            *cdp.tree_error.lock().unwrap() = Some(CdpError::Protocol("boom".into()));
            cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "BROKEN" }), None);
            wait_for("broken probe settled", || {
                cdp.tree_calls.load(Ordering::SeqCst) == expected
                    && !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()
            })
            .await;
        }
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "BROKEN" }), None);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn a_stale_background_refresh_is_dropped_after_intervening_navigation() {
        use std::sync::atomic::Ordering;
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        let mut events = driver.events();
        assert_eq!(main_frame(&driver).await, "A");

        *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/b");
        *cdp.gate_tree.lock().unwrap() = true;
        cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "B" }), None);
        wait_for("gated getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;

        cdp.send_event(
            "Page.frameNavigated",
            json!({ "frame": { "id": "C", "loaderId": "lC", "url": "https://example.com/c" } }),
            None,
        );
        wait_for("main frame C", || {
            driver.shared.state.lock().unwrap().main_frame.as_ref().is_some_and(|id| id.as_str() == "C")
        })
        .await;

        *cdp.gate_tree.lock().unwrap() = false;
        cdp.open.notify_waiters();
        wait_for("stale refresh settled", || !driver.shared.state.lock().unwrap().frame_refresh.is_in_flight()).await;

        {
            let st = driver.shared.state.lock().unwrap();
            assert_eq!(st.main_frame.as_ref().map(FrameId::as_str), Some("C"));
            assert!(!st.frames.contains_key(&FrameId::from("B")));
            assert_eq!(st.frames[&FrameId::from("C")].frame.url, "https://example.com/c");
        }
        let mut committed = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let PageEvent::Committed { frame, .. } = event {
                committed.push(frame.as_str().to_string());
            }
        }
        assert_eq!(committed, vec!["C"]);
    }

    #[tokio::test]
    async fn a_stale_foreground_reconcile_is_dropped_after_navigation_or_reattach() {
        use std::sync::atomic::Ordering;
        // Intervening navigation.
        {
            let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
            let driver = CdpTabDriver::new(cdp.clone());
            let mut events = driver.events();
            assert_eq!(main_frame(&driver).await, "A");

            *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/b");
            *cdp.gate_tree.lock().unwrap() = true;
            let task = tokio::spawn({
                let driver = driver.clone();
                async move { driver.shared.reconcile_frame_tree(driver.cdp.as_ref()).await }
            });
            wait_for("gated getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;

            cdp.send_event(
                "Page.frameNavigated",
                json!({ "frame": { "id": "C", "loaderId": "lC", "url": "https://example.com/c" } }),
                None,
            );
            wait_for("main frame C", || {
                driver.shared.state.lock().unwrap().main_frame.as_ref().is_some_and(|id| id.as_str() == "C")
            })
            .await;

            *cdp.gate_tree.lock().unwrap() = false;
            cdp.open.notify_waiters();
            assert!(!task.await.unwrap().unwrap());

            let st = driver.shared.state.lock().unwrap();
            assert_eq!(st.main_frame.as_ref().map(FrameId::as_str), Some("C"));
            assert!(!st.frames.contains_key(&FrameId::from("B")));
            drop(st);
            let mut committed = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let PageEvent::Committed { frame, .. } = event {
                    committed.push(frame.as_str().to_string());
                }
            }
            assert_eq!(committed, vec!["C"]);
        }

        // Intervening reattach.
        {
            let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
            let driver = CdpTabDriver::new(cdp.clone());
            let mut events = driver.events();
            assert_eq!(main_frame(&driver).await, "A");

            *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/b");
            *cdp.gate_tree.lock().unwrap() = true;
            let task = tokio::spawn({
                let driver = driver.clone();
                async move { driver.shared.reconcile_frame_tree(driver.cdp.as_ref()).await }
            });
            wait_for("gated getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;

            cdp.send_event(DEBUGGER_REATTACHED, json!({}), None);
            wait_for("reattach 1", || driver.shared.state.lock().unwrap().reattach_generation == 1).await;

            *cdp.gate_tree.lock().unwrap() = false;
            cdp.open.notify_waiters();
            assert!(!task.await.unwrap().unwrap());

            {
                let st = driver.shared.state.lock().unwrap();
                assert_eq!(st.main_frame.as_ref().map(FrameId::as_str), Some("A"));
                assert!(!st.frames.contains_key(&FrameId::from("B")));
            }
            assert!(pending(&driver));
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(event, PageEvent::Committed { .. }), "unexpected commit: {event:?}");
            }
        }
    }

    #[tokio::test]
    async fn in_flight_same_id_event_reprobes_after_failed_or_premature_probe() {
        use std::sync::atomic::Ordering;
        for fail_first in [true, false] {
            let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
            let driver = CdpTabDriver::new(cdp.clone());
            let mut events = driver.events();
            assert_eq!(main_frame(&driver).await, "A");

            *cdp.gate_tree.lock().unwrap() = true;
            if fail_first {
                *cdp.tree_error.lock().unwrap() = Some(CdpError::Protocol("busy".into()));
            }
            cdp.send_event("Page.frameStoppedLoading", json!({ "frameId": "B" }), None);
            wait_for("first probe gated", || cdp.entered.load(Ordering::SeqCst) == 1).await;

            // A same-ID lifecycle event arrives while the first probe is in flight; no later event follows.
            cdp.send_event(
                "Page.lifecycleEvent",
                json!({ "frameId": "B", "loaderId": "lB", "name": "DOMContentLoaded" }),
                None,
            );
            wait_for("B re-queued in flight", || {
                driver.shared.state.lock().unwrap().frame_refresh.is_pending(&FrameId::from("B"))
            })
            .await;

            cdp.open.notify_waiters();
            wait_for("second probe gated", || cdp.entered.load(Ordering::SeqCst) == 2).await;

            *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/target");
            *cdp.gate_tree.lock().unwrap() = false;
            cdp.open.notify_waiters();
            wait_for("main frame B", || {
                let st = driver.shared.state.lock().unwrap();
                st.main_frame.as_ref().is_some_and(|id| id.as_str() == "B") && !st.frame_refresh.is_in_flight()
            })
            .await;

            let mut saw_commit = false;
            let mut saw_dcl = false;
            while let Ok(event) = events.try_recv() {
                match event {
                    PageEvent::Committed { frame, .. } if frame.as_str() == "B" => saw_commit = true,
                    PageEvent::Loaded { frame, state: LoadState::DomContentLoaded, .. } if frame.as_str() == "B" => {
                        saw_dcl = true;
                    }
                    _ => {}
                }
            }
            assert!(saw_commit && saw_dcl, "fail_first={fail_first}: commit={saw_commit} dcl={saw_dcl}");
        }
    }

    #[tokio::test]
    async fn reattach_catch_up_retries_when_child_navigation_invalidates_reconcile() {
        use std::sync::atomic::Ordering;
        let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
        let driver = CdpTabDriver::new(cdp.clone());
        assert_eq!(main_frame(&driver).await, "A");

        *cdp.tree.lock().unwrap() = json!({
            "frameTree": {
                "frame": { "id": "B", "loaderId": "lB", "url": "https://example.com/b" },
                "childFrames": [{ "frame": { "id": "KID", "parentId": "B", "loaderId": "lK2", "url": "https://example.com/kid2" } }]
            }
        });
        cdp.send_event(DEBUGGER_REATTACHED, json!({}), None);
        wait_for("reattach 1", || driver.shared.state.lock().unwrap().reattach_generation == 1).await;

        *cdp.gate_tree.lock().unwrap() = true;
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { main_frame(&driver).await }
        });
        wait_for("first reattach getFrameTree", || cdp.entered.load(Ordering::SeqCst) == 1).await;

        // A same-process child navigation bumps navigation_revision without updating the stale main frame A.
        cdp.send_event(
            "Page.frameNavigated",
            json!({ "frame": { "id": "KID", "parentId": "B", "loaderId": "lK2", "url": "https://example.com/kid2" } }),
            None,
        );
        wait_for("child KID navigated", || {
            driver.shared.state.lock().unwrap().frames.contains_key(&FrameId::from("KID"))
        })
        .await;
        assert_eq!(driver.shared.state.lock().unwrap().main_frame.as_ref().map(FrameId::as_str), Some("A"));

        *cdp.gate_tree.lock().unwrap() = false;
        cdp.open.notify_waiters();
        assert_eq!(task.await.unwrap(), "B");
        assert!(!pending(&driver));
        assert_eq!(driver.shared.state.lock().unwrap().recovered_generation, 1);
        assert_eq!(cdp.tree_calls.load(Ordering::SeqCst), 3);

        // If every retry is invalidated, catch-up fails with Stale and leaves the generation pending.
        cdp.send_event(DEBUGGER_REATTACHED, json!({}), None);
        wait_for("reattach 2", || driver.shared.state.lock().unwrap().reattach_generation == 2).await;
        *cdp.tree.lock().unwrap() = frame_tree("C", "lC", "https://example.com/c");
        *cdp.gate_tree.lock().unwrap() = true;
        let base_entered = cdp.entered.load(Ordering::SeqCst);
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.frames().await }
        });
        for attempt in 1..=4 {
            wait_for("reattach retry gated", || cdp.entered.load(Ordering::SeqCst) == base_entered + attempt).await;
            let loader = format!("lK-storm-{attempt}");
            cdp.send_event(
                "Page.frameNavigated",
                json!({ "frame": { "id": "KID", "parentId": "C", "loaderId": loader.as_str(), "url": "https://example.com/kid" } }),
                None,
            );
            wait_for("storm child navigated", || {
                driver.shared.state.lock().unwrap().frames.get(&FrameId::from("KID")).is_some_and(|e| e.loader_id == loader)
            })
            .await;
            cdp.open.notify_waiters();
        }
        assert!(matches!(task.await.unwrap(), Err(DriverError::Stale)));
        assert!(pending(&driver));
        assert_eq!(driver.shared.state.lock().unwrap().recovered_generation, 1);

        *cdp.gate_tree.lock().unwrap() = false;
        assert_eq!(main_frame(&driver).await, "C");
        assert!(!pending(&driver));
        assert_eq!(driver.shared.state.lock().unwrap().recovered_generation, 2);
    }

    #[tokio::test]
    async fn create_isolated_world_missing_frame_reconciles_and_returns_stale() {
        for error in [
            "No frame for given id found",
            r#"{"code":-32000,"message":"No frame for given id found"}"#,
        ] {
            let cdp = PrerenderCdp::new(frame_tree("A", "lA", "https://example.com/start"));
            let driver = CdpTabDriver::new(cdp.clone());
            assert_eq!(main_frame(&driver).await, "A");

            *cdp.tree.lock().unwrap() = frame_tree("B", "lB", "https://example.com/target");
            *cdp.world_error.lock().unwrap() = Some(error.into());
            let realm = Realm { frame: FrameId::from("A"), world: World::Isolated };
            let opts = CallOptions { returns: browse_core::Returns::Json, await_promise: false, user_activation: false };
            assert!(matches!(driver.evaluate(&realm, "1", opts).await, Err(DriverError::Stale)), "{error}");
            assert_eq!(main_frame(&driver).await, "B", "{error}");
        }
    }
}
