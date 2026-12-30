//! `TabDriver` state, lifecycle, attach/capture leases, `docToken` tracking, fail-closed lag handling,
//! navigation, and trait dispatch for `FfExtTabDriver`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use browse_core::{
    Arg, CallOptions, CaptureDriver, CloseReason, DocumentId, DragDelivery, DriverError, DriverResult, Eval, Evaluated,
    Frame, FrameId, Image, KeyEvent, LoadState, Modifiers, MouseButton, NavigationId, NetQuiet, NetQuietDisarm,
    PageEvent, PointerEvent, PointerStep, Realm, Receiver, RemoteRef, Screenshot, TabDriver, Viewport, World,
    is_fragment_change, order_frames,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::EXPECTED_HELPERS_VERSION;
use crate::quiet::NetActivity;
use crate::transport::{ExtEvent, FfExtTransport, RpcError};

const DETACH_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
/// How much longer than a `network_quiet` wait the extension keeps watching requests, so it can't stop first.
const NET_QUIET_ARM_SLACK: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureLeaseStatus {
    Enabling,
    Active,
    Disabling,
}

#[derive(Debug, Clone)]
pub(crate) struct CaptureLeaseEntry {
    pub(crate) bodies: bool,
    pub(crate) status: CaptureLeaseStatus,
}

#[derive(Default)]
pub(crate) struct NetCaptureState {
    pub(crate) leases: HashMap<String, CaptureLeaseEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PressedFrame {
    pub(crate) button: MouseButton,
    pub(crate) frame_id: i64,
    pub(crate) doc: DocumentId,
}

pub(crate) struct TabState {
    pub(crate) frames: HashMap<FrameId, Frame>,
    pub(crate) doc_tokens: HashMap<FrameId, String>,
    pub(crate) pressed_frames: Vec<PressedFrame>,
    pub(crate) frame_epoch: u64,
    pub(crate) net: NetActivity,
    pub(crate) closed: Option<CloseReason>,
    pub(crate) pending_nav: Option<(NavigationId, String)>,
}

pub(crate) struct SharedTab {
    pub(crate) tab_id: i64,
    pub(crate) lease_id: String,
    pub(crate) top: FrameId,
    pub(crate) transport: Arc<FfExtTransport>,
    pub(crate) state: Mutex<TabState>,
    pub(crate) events: broadcast::Sender<PageEvent>,
    pub(crate) net_wake: watch::Sender<u64>,
    pub(crate) net_capture: tokio::sync::Mutex<NetCaptureState>,
}

/// Removes all descendants of `parent` from `frames` and `doc_tokens` and returns the direct children detached.
fn remove_descendants(
    frames: &mut HashMap<FrameId, Frame>,
    doc_tokens: &mut HashMap<FrameId, String>,
    parent: &FrameId,
) -> Vec<FrameId> {
    let direct: Vec<FrameId> = frames
        .values()
        .filter(|f| f.parent.as_ref() == Some(parent))
        .map(|f| f.id.clone())
        .collect();
    if direct.is_empty() {
        return direct;
    }
    let mut queue: VecDeque<FrameId> = direct.iter().cloned().collect();
    while let Some(cur) = queue.pop_front() {
        frames.remove(&cur);
        doc_tokens.remove(&cur);
        let kids: Vec<FrameId> = frames
            .values()
            .filter(|f| f.parent.as_ref() == Some(&cur))
            .map(|f| f.id.clone())
            .collect();
        queue.extend(kids);
    }
    direct
}

/// A late `about:blank` event (e.g. a leftover initial blank navigation) must not clobber a real
/// document that has already committed unless `about:blank` is itself the pending navigation target.
fn is_stale_about_blank(url: &str, st: &TabState, top: &FrameId) -> bool {
    url.eq_ignore_ascii_case("about:blank")
        && st.frames.get(top).is_some_and(|f| !f.url.eq_ignore_ascii_case("about:blank"))
        && !st.pending_nav.as_ref().is_some_and(|(_, target)| target.eq_ignore_ascii_case("about:blank"))
}

impl SharedTab {
    pub(crate) fn frame_id(&self, raw_frame_id: i64) -> FrameId {
        FrameId::from(format!("{}:{raw_frame_id}", self.tab_id))
    }

    pub(crate) fn parse_frame_id(&self, frame: &FrameId) -> DriverResult<i64> {
        let s = frame.as_str();
        let (_, tail) = s.split_once(':').ok_or(DriverError::Stale)?;
        tail.parse::<i64>().map_err(|_| DriverError::Stale)
    }

    pub(crate) fn current_doc(&self, frame: &FrameId) -> Option<DocumentId> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).frames.get(frame).map(|f| f.document)
    }

    pub(crate) fn current_doc_token(&self, frame: &FrameId) -> Option<String> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).doc_tokens.get(frame).cloned()
    }

    pub(crate) fn ensure_open(&self) -> DriverResult<()> {
        if let Some(reason) = self.state.lock().unwrap_or_else(|p| p.into_inner()).closed.clone() {
            return Err(DriverError::Closed(reason));
        }
        if self.transport.is_closed() {
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }
        Ok(())
    }

    /// Unwraps `{ result, docToken }` from `frame.rpc` / `frame.evalMain` and strictly validates document
    /// identity against `expected_doc` and `docToken`. Fails closed if `docToken` is missing or mismatched.
    pub(crate) fn verify_frame_reply(
        &self,
        frame: &FrameId,
        expected_doc: DocumentId,
        expected_token: Option<&str>,
        raw: Value,
    ) -> DriverResult<Value> {
        let Some(obj) = raw.as_object() else {
            return Err(DriverError::Stale);
        };
        let Some(result) = obj.get("result").cloned() else {
            return Err(DriverError::Stale);
        };
        let Some(rep) = obj.get("docToken").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(DriverError::Stale);
        };

        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(reason) = st.closed.clone() {
            return Err(DriverError::Closed(reason));
        }
        if st.frames.get(frame).map(|f| f.document) != Some(expected_doc) {
            return Err(DriverError::Stale);
        }
        if let Some(exp) = expected_token
            && exp != rep
        {
            return Err(DriverError::Stale);
        }
        if let Some(known) = st.doc_tokens.get(frame) {
            if known != rep {
                return Err(DriverError::Stale);
            }
        } else {
            st.doc_tokens.insert(frame.clone(), rep.to_string());
        }
        Ok(result)
    }

    fn fail_closed(&self, reason: CloseReason) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed.is_none() {
            st.closed = Some(reason.clone());
            st.frame_epoch = st.frame_epoch.wrapping_add(1);
            st.doc_tokens.clear();
            drop(st);
            let _ = self.events.send(PageEvent::Closed(reason));
            self.net_wake.send_modify(|n| *n += 1);
        }
    }

    pub(crate) fn handle_event(&self, ev: &ExtEvent) {
        if ev.event == "transport.closed" {
            self.fail_closed(CloseReason::BrowserDisconnected);
            return;
        }
        if ev.params.get("tabId").and_then(Value::as_i64) != Some(self.tab_id) {
            return;
        }
        match ev.event.as_str() {
            "tab.removed" => {
                self.fail_closed(CloseReason::Closed);
            }
            "nav.started" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let raw_parent = ev.params.get("parentFrameId").and_then(Value::as_i64).unwrap_or(-1);
                let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                let fid = self.frame_id(raw_fid);
                let parent = (raw_parent >= 0).then(|| self.frame_id(raw_parent));
                let mut attached = None;
                let navigation;
                let stale;
                {
                    let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    stale = raw_fid == 0 && is_stale_about_blank(&url, &st, &self.top);
                    if stale {
                        navigation = None;
                    } else {
                        st.frame_epoch = st.frame_epoch.wrapping_add(1);
                        if !st.frames.contains_key(&fid) {
                            let frame = Frame {
                                id: fid.clone(),
                                parent,
                                url: url.clone(),
                                name: String::new(),
                                document: DocumentId::next(),
                            };
                            st.frames.insert(fid.clone(), frame.clone());
                            attached = Some(frame);
                        }
                        navigation = if raw_fid == 0 {
                            st.pending_nav.as_ref().and_then(|(id, target)| {
                                if url.eq_ignore_ascii_case("about:blank") && !target.eq_ignore_ascii_case("about:blank") {
                                    None
                                } else {
                                    Some(id.clone())
                                }
                            })
                        } else {
                            None
                        };
                    }
                }
                if raw_fid == 0 {
                    crate::log_event(
                        "nav.started",
                        &[
                            ("tabId", json!(self.tab_id)),
                            ("url", json!(url.as_str())),
                            ("navigationId", json!(navigation.is_some())),
                            ("staleAboutBlank", json!(stale)),
                        ],
                    );
                }
                if stale {
                    return;
                }
                if let Some(frame) = attached {
                    let _ = self.events.send(PageEvent::FrameAttached(frame));
                }
                let _ = self.events.send(PageEvent::NavigationStarted { frame: fid, navigation, url });
            }
            "nav.committed" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let raw_parent = ev.params.get("parentFrameId").and_then(Value::as_i64).unwrap_or(-1);
                let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                let fid = self.frame_id(raw_fid);
                let parent = (raw_parent >= 0).then(|| self.frame_id(raw_parent));
                if raw_fid == 0
                    && is_stale_about_blank(&url, &self.state.lock().unwrap_or_else(|p| p.into_inner()), &self.top)
                {
                    crate::log_event(
                        "nav.committed",
                        &[
                            ("tabId", json!(self.tab_id)),
                            ("url", json!(url.as_str())),
                            ("navigationId", json!(false)),
                            ("staleAboutBlank", json!(true)),
                        ],
                    );
                    return;
                }
                let doc = DocumentId::next();
                let mut attached = None;
                let detached;
                let navigation;
                {
                    let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.frame_epoch = st.frame_epoch.wrapping_add(1);
                    st.doc_tokens.remove(&fid);
                    let TabState { frames, doc_tokens, .. } = &mut *st;
                    detached = remove_descendants(frames, doc_tokens, &fid);
                    if let Some(existing) = st.frames.get_mut(&fid) {
                        existing.url = url.clone();
                        existing.document = doc;
                    } else {
                        let frame = Frame {
                            id: fid.clone(),
                            parent,
                            url: url.clone(),
                            name: String::new(),
                            document: doc,
                        };
                        st.frames.insert(fid.clone(), frame.clone());
                        attached = Some(frame);
                    }
                    if raw_fid == 0 {
                        st.net.committed(Instant::now());
                        navigation = if url.eq_ignore_ascii_case("about:blank")
                            && st.pending_nav.as_ref().is_some_and(|(_, target)| !target.eq_ignore_ascii_case("about:blank"))
                        {
                            None
                        } else {
                            st.pending_nav.take().map(|(id, _)| id)
                        };
                    } else {
                        navigation = None;
                    }
                }
                if raw_fid == 0 {
                    crate::log_event(
                        "nav.committed",
                        &[
                            ("tabId", json!(self.tab_id)),
                            ("url", json!(url.as_str())),
                            ("navigationId", json!(navigation.is_some())),
                            ("staleAboutBlank", json!(false)),
                        ],
                    );
                }
                for child in detached {
                    let _ = self.events.send(PageEvent::FrameDetached(child));
                }
                if let Some(frame) = attached {
                    let _ = self.events.send(PageEvent::FrameAttached(frame));
                }
                let _ = self.events.send(PageEvent::Committed {
                    frame: fid,
                    document: doc,
                    navigation,
                    url,
                    name: String::new(),
                });
                if raw_fid == 0 {
                    self.net_wake.send_modify(|n| *n += 1);
                }
            }
            "nav.domContentLoaded" | "nav.completed" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let fid = self.frame_id(raw_fid);
                let state = if ev.event == "nav.domContentLoaded" {
                    LoadState::DomContentLoaded
                } else {
                    LoadState::Load
                };
                let (doc, pending_nav) = {
                    let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    (
                        st.frames.get(&fid).map(|f| f.document).unwrap_or_else(DocumentId::next),
                        st.pending_nav.is_some(),
                    )
                };
                if raw_fid == 0 && ev.event == "nav.completed" {
                    let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("");
                    crate::log_event(
                        "nav.completed",
                        &[
                            ("tabId", json!(self.tab_id)),
                            ("url", json!(url)),
                            ("navigationId", json!(pending_nav)),
                            ("staleAboutBlank", json!(false)),
                        ],
                    );
                }
                let _ = self.events.send(PageEvent::Loaded { frame: fid, document: doc, state });
            }
            "nav.urlChanged" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                let fid = self.frame_id(raw_fid);
                if let Some(existing) = self.state.lock().unwrap_or_else(|p| p.into_inner()).frames.get_mut(&fid) {
                    existing.url = url.clone();
                }
                let _ = self.events.send(PageEvent::UrlChanged { frame: fid, url });
            }
            "nav.aborted" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("");
                let error = ev.params.get("error").and_then(Value::as_str).unwrap_or("");
                // Firefox Fission cross-process navigations (e.g. about:blank -> http://, or cross-origin swaps)
                // abort the old process's load with NS_BINDING_ABORTED (0x804B0002 = 2152398850) immediately before
                // restarting and committing the same navigation in the target content process. Process swaps are
                // invisible to the harness, so never clear pending_nav on NS_BINDING_ABORTED.
                let fission_binding_abort = error.contains("2152398850") || error.contains("NS_BINDING_ABORTED");
                let mut stale = false;
                if raw_fid == 0 {
                    let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    stale = is_stale_about_blank(url, &st, &self.top);
                    let pending_nav = st.pending_nav.is_some();
                    if !stale
                        && !fission_binding_abort
                        && !(url.eq_ignore_ascii_case("about:blank")
                            && st.pending_nav.as_ref().is_some_and(|(_, target)| !target.eq_ignore_ascii_case("about:blank")))
                    {
                        st.pending_nav = None;
                    }
                    crate::log_event(
                        "nav.aborted",
                        &[
                            ("tabId", json!(self.tab_id)),
                            ("url", json!(url)),
                            ("navigationId", json!(pending_nav)),
                            ("staleAboutBlank", json!(stale)),
                        ],
                    );
                }
                if fission_binding_abort || stale {
                    return;
                }
                let _ = self.events.send(PageEvent::NavigationAborted { frame: self.frame_id(raw_fid) });
            }
            "net.started" | "net.request" => {
                let req_id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("");
                let rtype = ev.params.get("resourceType").and_then(Value::as_str).unwrap_or("other");
                self.state.lock().unwrap_or_else(|p| p.into_inner()).net.started(req_id, rtype, Instant::now());
            }
            "net.done" | "net.finished" | "net.failed" => {
                let req_id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or("");
                if self.state.lock().unwrap_or_else(|p| p.into_inner()).net.finished(req_id, Instant::now()) {
                    self.net_wake.send_modify(|n| *n += 1);
                }
            }
            _ => {}
        }
    }
}

/// Ensures an in-flight `attach()` cleans up its browser-side lease and synchronous control observer
/// if cancelled or dropped before returning.
struct AttachLeaseGuard {
    transport: Arc<FfExtTransport>,
    tab_id: i64,
    lease_id: String,
    observer_id: Option<u64>,
    armed: bool,
}

impl AttachLeaseGuard {
    fn disarm(&mut self) -> u64 {
        self.armed = false;
        self.observer_id.take().expect("observer_id already taken")
    }

    async fn cleanup_now(&mut self) {
        if let Some(id) = self.observer_id.take() {
            self.transport.remove_control_observer(id);
        }
        if !self.armed {
            return;
        }
        self.armed = false;
        if !self.transport.is_closed() {
            let transport = self.transport.clone();
            let tab_id = self.tab_id;
            let lease_id = self.lease_id.clone();
            let work = async move {
                if let Err(err) = transport
                    .send_with_timeout(
                        "tabs.detach",
                        json!({ "tabId": tab_id, "leaseId": lease_id }),
                        DETACH_CLEANUP_TIMEOUT,
                    )
                    .await
                    && err.code == "overloaded"
                {
                    transport.fire_and_forget_or_close("tabs.detach", json!({ "tabId": tab_id, "leaseId": lease_id }));
                }
            };
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let _ = rt.spawn(work).await;
            } else {
                work.await;
            }
        }
    }
}

impl Drop for AttachLeaseGuard {
    fn drop(&mut self) {
        if let Some(id) = self.observer_id.take() {
            self.transport.remove_control_observer(id);
        }
        if self.armed && !self.transport.is_closed() {
            let transport = self.transport.clone();
            let tab_id = self.tab_id;
            let lease_id = self.lease_id.clone();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    if let Err(err) = transport
                        .send_with_timeout(
                            "tabs.detach",
                            json!({ "tabId": tab_id, "leaseId": lease_id }),
                            DETACH_CLEANUP_TIMEOUT,
                        )
                        .await
                        && err.code == "overloaded"
                    {
                        transport.fire_and_forget_or_close("tabs.detach", json!({ "tabId": tab_id, "leaseId": lease_id }));
                    }
                });
            } else {
                transport.fire_and_forget_or_close("tabs.detach", json!({ "tabId": tab_id, "leaseId": lease_id }));
            }
        }
    }
}

pub struct FfExtTabDriver {
    pub(crate) shared: Arc<SharedTab>,
    observer_id: u64,
    network_quiet: bool,
}

impl FfExtTabDriver {
    pub async fn attach(transport: Arc<FfExtTransport>, tab_id: i64) -> DriverResult<Arc<Self>> {
        // Establish lease identity and register synchronous control observer BEFORE `tabs.attach`
        // so lifecycle events always apply before dependent RPC replies are resolved.
        let lease_id = transport.next_lease_id("attach");
        let top = FrameId::from(format!("{tab_id}:0"));
        let mut frames = HashMap::new();
        frames.insert(
            top.clone(),
            Frame { id: top.clone(), parent: None, url: "about:blank".into(), name: String::new(), document: DocumentId::next() },
        );

        let (events, _) = broadcast::channel(256);
        let (net_wake, _) = watch::channel(0u64);
        let shared = Arc::new(SharedTab {
            tab_id,
            lease_id: lease_id.clone(),
            top: top.clone(),
            transport: transport.clone(),
            state: Mutex::new(TabState {
                frames,
                doc_tokens: HashMap::new(),
                pressed_frames: Vec::new(),
                frame_epoch: 0,
                net: NetActivity::default(),
                closed: None,
                pending_nav: None,
            }),
            events,
            net_wake,
            net_capture: tokio::sync::Mutex::new(NetCaptureState::default()),
        });

        let obs_shared = shared.clone();
        let observer_id = transport.add_control_observer(Arc::new(move |ev| {
            obs_shared.handle_event(ev);
        }));
        if transport.is_closed() {
            transport.remove_control_observer(observer_id);
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }

        let mut guard = AttachLeaseGuard {
            transport: transport.clone(),
            tab_id,
            lease_id: lease_id.clone(),
            observer_id: Some(observer_id),
            armed: true,
        };

        let info = match transport.send("tabs.attach", json!({ "tabId": tab_id, "leaseId": lease_id })).await {
            Ok(info) => info,
            Err(err) => {
                guard.cleanup_now().await;
                return Err(err.into_driver_error());
            }
        };

        if let Some(hv) = info.get("helpersVersion").and_then(Value::as_str)
            && hv != EXPECTED_HELPERS_VERSION
        {
            guard.cleanup_now().await;
            return Err(DriverError::Unsupported(crate::HELPER_BUNDLE_UNSUPPORTED));
        }

        let top_url = info.get("url").and_then(Value::as_str).unwrap_or("about:blank").to_string();
        let closed_early = {
            let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(reason) = st.closed.clone() {
                Some(reason)
            } else {
                if st.frame_epoch == 0
                    && let Some(top_frame) = st.frames.get_mut(&top)
                {
                    top_frame.url = top_url;
                }
                None
            }
        };
        if let Some(reason) = closed_early {
            guard.cleanup_now().await;
            return Err(DriverError::Closed(reason));
        }

        // Older Firefox builds predate the flag and always observe requests.
        let network_quiet = info["networkQuiet"].as_bool().unwrap_or(true);
        let driver = Arc::new(Self { shared, observer_id: guard.disarm(), network_quiet });
        if let Err(err) = driver.refresh_frames().await {
            let _ = driver
                .shared
                .transport
                .send_with_timeout(
                    "tabs.detach",
                    json!({ "tabId": driver.shared.tab_id, "leaseId": driver.shared.lease_id }),
                    DETACH_CLEANUP_TIMEOUT,
                )
                .await;
            return Err(err);
        }
        if let Err(err) = driver.shared.ensure_open() {
            let _ = driver
                .shared
                .transport
                .send_with_timeout(
                    "tabs.detach",
                    json!({ "tabId": driver.shared.tab_id, "leaseId": driver.shared.lease_id }),
                    DETACH_CLEANUP_TIMEOUT,
                )
                .await;
            return Err(err);
        }
        Ok(driver)
    }

    pub(crate) async fn refresh_frames(&self) -> DriverResult<Vec<Frame>> {
        self.shared.ensure_open()?;
        for attempt in 0..2 {
            let before_epoch = {
                let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(reason) = st.closed.clone() {
                    return Err(DriverError::Closed(reason));
                }
                st.frame_epoch
            };
            let raw = self
                .shared
                .transport
                .send("tabs.frames", json!({ "tabId": self.shared.tab_id }))
                .await
                .map_err(RpcError::into_driver_error)?;
            let list = raw.as_array().cloned().unwrap_or_default();

            for item in &list {
                if let Some(hv) = item.get("helpersVersion").and_then(Value::as_str)
                    && hv != EXPECTED_HELPERS_VERSION
                {
                    return Err(DriverError::Unsupported(crate::HELPER_BUNDLE_UNSUPPORTED));
                }
            }

            let (ordered, detached, replaced_docs, stale_snapshot) = {
                let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(reason) = st.closed.clone() {
                    return Err(DriverError::Closed(reason));
                }
                if st.frame_epoch != before_epoch {
                    let current = order_frames(&st.frames, self.shared.top.clone(), |f| f.parent.as_ref(), Clone::clone);
                    (current, Vec::new(), Vec::new(), true)
                } else {
                    let mut next_map: HashMap<FrameId, Frame> = HashMap::new();
                    let mut next_tokens: HashMap<FrameId, String> = HashMap::new();
                    let mut replaced_docs: Vec<(FrameId, DocumentId, String, String)> = Vec::new();
                    let mut extra_detached: Vec<FrameId> = Vec::new();

                    for item in &list {
                        let raw_fid = item.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                        let raw_parent = item.get("parentFrameId").and_then(Value::as_i64).unwrap_or(-1);
                        let url = item.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                        let reported_name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let reported_token = item.get("docToken").and_then(Value::as_str).filter(|s| !s.is_empty());
                        let fid = self.shared.frame_id(raw_fid);
                        let parent = (raw_parent >= 0).then(|| self.shared.frame_id(raw_parent));

                        let prev_frame = st.frames.get(&fid);
                        let prev_token = st.doc_tokens.get(&fid).map(String::as_str);
                        // Fail closed: if a previously verified token disappears or changes, or if the URL
                        // changed without a verified token, treat document identity as replaced and never
                        // carry the old docToken forward.
                        let identity_changed = match (prev_token, reported_token) {
                            (Some(old), Some(new)) => old != new,
                            (Some(_), None) => true,
                            (None, _) => prev_frame.is_some_and(|prev| {
                                prev.url != url && !is_fragment_change(&prev.url, &url)
                            }),
                        };

                        let doc = if identity_changed {
                            let new_doc = DocumentId::next();
                            replaced_docs.push((fid.clone(), new_doc, url.clone(), reported_name.to_string()));
                            new_doc
                        } else {
                            prev_frame.map(|f| f.document).unwrap_or_else(DocumentId::next)
                        };

                        if let Some(tok) = reported_token {
                            next_tokens.insert(fid.clone(), tok.to_string());
                        }

                        let name = if !reported_name.is_empty() {
                            reported_name.to_string()
                        } else if identity_changed {
                            String::new()
                        } else {
                            prev_frame.map(|f| f.name.clone()).unwrap_or_default()
                        };
                        next_map.insert(fid.clone(), Frame { id: fid, parent, url, name, document: doc });
                    }

                    // If a frame's document changed (e.g., same-URL reload), detach any descendants that belonged to the old doc.
                    for (replaced_fid, _, _, _) in &replaced_docs {
                        let old_children: Vec<FrameId> = st
                            .frames
                            .values()
                            .filter(|f| f.parent.as_ref() == Some(replaced_fid) && !next_map.contains_key(&f.id))
                            .map(|f| f.id.clone())
                            .collect();
                        extra_detached.extend(old_children);
                    }

                    if !next_map.contains_key(&self.shared.top) {
                        // Never preserve an unverified old docToken when top frame could not be established.
                        let url = st
                            .frames
                            .get(&self.shared.top)
                            .map(|f| f.url.clone())
                            .unwrap_or_else(|| "about:blank".into());
                        let new_doc = DocumentId::next();
                        replaced_docs.push((self.shared.top.clone(), new_doc, url.clone(), String::new()));
                        next_map.insert(
                            self.shared.top.clone(),
                            Frame {
                                id: self.shared.top.clone(),
                                parent: None,
                                url,
                                name: String::new(),
                                document: new_doc,
                            },
                        );
                    }
                    let mut detached: Vec<FrameId> = st
                        .frames
                        .keys()
                        .filter(|fid| *fid != &self.shared.top && !next_map.contains_key(*fid))
                        .cloned()
                        .collect();
                    for fid in extra_detached {
                        if !detached.contains(&fid) {
                            detached.push(fid);
                        }
                    }
                    st.frames = next_map;
                    st.doc_tokens = next_tokens;
                    let ordered = order_frames(&st.frames, self.shared.top.clone(), |f| f.parent.as_ref(), Clone::clone);
                    (ordered, detached, replaced_docs, false)
                }
            };

            if stale_snapshot && attempt == 0 {
                continue;
            }
            for fid in detached {
                let _ = self.shared.events.send(PageEvent::FrameDetached(fid));
            }
            for (fid, doc, url, name) in replaced_docs {
                let _ = self.shared.events.send(PageEvent::Committed {
                    frame: fid,
                    document: doc,
                    navigation: None,
                    url,
                    name,
                });
            }
            return Ok(ordered);
        }
        let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        Ok(order_frames(&st.frames, self.shared.top.clone(), |f| f.parent.as_ref(), Clone::clone))
    }

    pub(crate) fn decode_eval(&self, frame: &FrameId, world: World, doc: DocumentId, value: Value) -> Evaluated {
        let kind = value.get("kind").and_then(Value::as_str).unwrap_or("json");
        match kind {
            "node" => {
                let token = value.get("token").and_then(Value::as_str).unwrap_or("").to_string();
                Evaluated::Node(RemoteRef::new(frame.clone(), world, doc, token))
            }
            "object" => {
                let token = value.get("token").and_then(Value::as_str).unwrap_or("").to_string();
                Evaluated::Object(RemoteRef::new(frame.clone(), world, doc, token))
            }
            _ => Evaluated::Json(value.get("value").cloned().unwrap_or(Value::Null)),
        }
    }

    /// Resolves a child frame strictly by unique `name` or unique `src`; never guesses a sole child on mismatch.
    pub(crate) async fn resolve_child_frame(&self, parent: &FrameId, src: &str, name: &str) -> Option<FrameId> {
        let frames = self.refresh_frames().await.ok()?;
        let children: Vec<&Frame> = frames.iter().filter(|f| f.parent.as_ref() == Some(parent)).collect();
        if !name.is_empty() {
            let by_name: Vec<&Frame> = children.iter().copied().filter(|f| f.name == name).collect();
            if by_name.len() == 1 {
                return Some(by_name[0].id.clone());
            }
        }
        if !src.is_empty() {
            let by_src: Vec<&Frame> = children.iter().copied().filter(|f| f.url == src).collect();
            if by_src.len() == 1 {
                return Some(by_src[0].id.clone());
            }
        }
        None
    }

    /// Returns a verified `docToken` for `frame` bound to `expected_doc`, refreshing once if not yet
    /// cached. Fails closed with `DriverError::Stale` if the document changed or identity cannot be verified.
    pub(crate) async fn ensure_frame_doc_token(&self, frame: &FrameId, expected_doc: DocumentId) -> DriverResult<String> {
        self.shared.ensure_open()?;
        {
            let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(reason) = st.closed.clone() {
                return Err(DriverError::Closed(reason));
            }
            if st.frames.get(frame).map(|f| f.document) != Some(expected_doc) {
                return Err(DriverError::Stale);
            }
            if let Some(tok) = st.doc_tokens.get(frame) {
                return Ok(tok.clone());
            }
        }
        self.refresh_frames().await?;
        let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(reason) = st.closed.clone() {
            return Err(DriverError::Closed(reason));
        }
        if st.frames.get(frame).map(|f| f.document) != Some(expected_doc) {
            return Err(DriverError::Stale);
        }
        st.doc_tokens.get(frame).cloned().ok_or(DriverError::Stale)
    }

    pub(crate) fn has_child_frames(&self) -> bool {
        self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).frames.len() > 1
    }
}

impl Drop for FfExtTabDriver {
    fn drop(&mut self) {
        self.shared.transport.remove_control_observer(self.observer_id);
        self.shared.transport.fire_and_forget_or_close(
            "tabs.detach",
            json!({ "tabId": self.shared.tab_id, "leaseId": self.shared.lease_id }),
        );
    }
}

#[async_trait]
impl TabDriver for FfExtTabDriver {
    fn events(&self) -> broadcast::Receiver<PageEvent> {
        self.shared.events.subscribe()
    }

    async fn frames(&self) -> DriverResult<Vec<Frame>> {
        self.refresh_frames().await
    }

    async fn navigate(&self, url: &str, _referrer: Option<&str>) -> DriverResult<Option<NavigationId>> {
        self.shared.ensure_open()?;
        let current = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .frames
            .get(&self.shared.top)
            .map(|f| f.url.clone())
            .unwrap_or_default();
        let fragment_only = is_fragment_change(&current, url);
        let nav_id = (!fragment_only).then(|| NavigationId::from(format!("nav-{}", DocumentId::next().0)));
        if let Some(ref id) = nav_id {
            self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).pending_nav = Some((id.clone(), url.to_string()));
        }
        if let Err(e) = self
            .shared
            .transport
            .send("tabs.navigate", json!({ "tabId": self.shared.tab_id, "url": url }))
            .await
        {
            if nav_id.is_some() {
                self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).pending_nav = None;
            }
            return Err(e.into_driver_error());
        }
        Ok(nav_id)
    }

    async fn reload(&self, bypass_cache: bool) -> DriverResult<()> {
        self.shared.ensure_open()?;
        self.shared
            .transport
            .send("tabs.reload", json!({ "tabId": self.shared.tab_id, "bypassCache": bypass_cache }))
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    async fn traverse_history(&self, delta: i32) -> DriverResult<bool> {
        self.shared.ensure_open()?;
        let res = self
            .shared
            .transport
            .send("tabs.traverseHistory", json!({ "tabId": self.shared.tab_id, "delta": delta }))
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(res.get("ok").and_then(Value::as_bool).unwrap_or(false))
    }

    async fn evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.do_evaluate(realm, expression, opts).await
    }

    async fn call(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval {
        self.do_call(on, function, args, opts).await
    }

    async fn release(&self, refs: Vec<RemoteRef>) {
        self.do_release(refs).await;
    }

    async fn adopt(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef> {
        self.do_adopt(node, world)
    }

    async fn frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
        self.do_frame_element(frame).await
    }

    async fn content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        self.do_content_frame(node).await
    }

    async fn set_files(&self, input: &RemoteRef, paths: &[PathBuf]) -> DriverResult<()> {
        self.do_set_files(input, paths)
    }

    async fn pointer(&self, event: PointerEvent) -> DriverResult<()> {
        self.do_pointer(event).await
    }

    async fn key(&self, event: KeyEvent) -> DriverResult<()> {
        self.do_key(event).await
    }

    async fn insert_text(&self, text: &str) -> DriverResult<()> {
        self.do_insert_text(text).await
    }

    async fn drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
    ) -> DragDelivery {
        self.do_drag(from, to, steps, modifiers).await
    }

    async fn answer_dialog(&self, _accept: bool, _text: Option<&str>) -> DriverResult<()> {
        Err(DriverError::Unsupported("dialog handling"))
    }

    fn native_keyboard(&self) -> bool {
        false
    }

    fn reports_dialogs(&self) -> bool {
        false
    }

    async fn viewport(&self) -> DriverResult<Viewport> {
        self.do_viewport().await
    }

    async fn screenshot(&self, shot: Screenshot) -> DriverResult<Image> {
        self.do_screenshot(shot).await
    }

    async fn network_quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> DriverResult<NetQuiet> {
        if !self.network_quiet {
            self.shared.ensure_open()?;
            return Err(DriverError::Unsupported("network_quiet"));
        }
        let deadline = Instant::now() + max;
        if !max.is_zero() {
            // The extension watches requests only briefly after a commit; keep it watching for this whole wait.
            let duration_ms = (max + NET_QUIET_ARM_SLACK).as_millis() as u64;
            self.shared
                .transport
                .fire_and_forget("tabs.armNetQuiet", json!({ "tabId": self.shared.tab_id, "durationMs": duration_ms }));
        }
        let mut wake = self.shared.net_wake.subscribe();
        let answer = loop {
            wake.mark_unchanged();
            let (answer, next) = {
                let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(reason) = st.closed.clone() {
                    return Err(DriverError::Closed(reason));
                }
                st.net.status(Instant::now(), quiet)
            };
            if answer.quiet || Instant::now() >= deadline {
                break answer;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next.min(deadline).into()) => {}
                _ = wake.changed() => {}
            }
        };
        let should_disarm = match disarm {
            NetQuietDisarm::Never => false,
            NetQuietDisarm::IfIdle => answer.inflight == 0,
            NetQuietDisarm::Always => true,
        };
        if should_disarm {
            self.shared
                .transport
                .fire_and_forget("tabs.disarmNetQuiet", json!({ "tabId": self.shared.tab_id }));
        }
        Ok(answer)
    }

    fn capture(&self) -> &dyn CaptureDriver {
        self
    }
}