//! `TabDriver` state, lifecycle, frame tracking, navigation, and trait dispatch for `FfExtTabDriver`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use browse_core::{
    Arg, CallOptions, CaptureDriver, CloseReason, DocumentId, DragOutcome, DriverError, DriverResult, Eval, Evaluated,
    Frame, FrameId, Image, KeyEvent, LoadState, Modifiers, NavigationId, NetQuiet, NetQuietDisarm, PageEvent,
    PointerEvent, PointerStep, Realm, Receiver, RemoteRef, Screenshot, TabDriver, Viewport, World, is_fragment_change,
    order_frames,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::quiet::NetActivity;
use crate::transport::{ExtEvent, FfExtTransport, RpcError};

#[derive(Default)]
pub(crate) struct NetCaptureState {
    pub(crate) refs: usize,
    pub(crate) enabled: bool,
}

pub(crate) struct TabState {
    pub(crate) frames: HashMap<FrameId, Frame>,
    pub(crate) frame_epoch: u64,
    pub(crate) net: NetActivity,
    pub(crate) closed: Option<CloseReason>,
    pub(crate) pending_nav: Option<NavigationId>,
}

pub(crate) struct SharedTab {
    pub(crate) tab_id: i64,
    pub(crate) top: FrameId,
    pub(crate) transport: Arc<FfExtTransport>,
    pub(crate) state: Mutex<TabState>,
    pub(crate) events: broadcast::Sender<PageEvent>,
    pub(crate) net_wake: watch::Sender<u64>,
    pub(crate) net_capture: tokio::sync::Mutex<NetCaptureState>,
}

/// Removes all descendants of `parent` from `frames` and returns the direct children that were detached.
fn remove_descendants(frames: &mut HashMap<FrameId, Frame>, parent: &FrameId) -> Vec<FrameId> {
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
        let kids: Vec<FrameId> = frames
            .values()
            .filter(|f| f.parent.as_ref() == Some(&cur))
            .map(|f| f.id.clone())
            .collect();
        queue.extend(kids);
    }
    direct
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

    pub(crate) fn ensure_open(&self) -> DriverResult<()> {
        if let Some(reason) = self.state.lock().unwrap_or_else(|p| p.into_inner()).closed.clone() {
            return Err(DriverError::Closed(reason));
        }
        if self.transport.is_closed() {
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }
        Ok(())
    }

    fn handle_event(&self, ev: ExtEvent) {
        if ev.event == "transport.closed" {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if st.closed.is_none() {
                st.closed = Some(CloseReason::BrowserDisconnected);
                st.frame_epoch = st.frame_epoch.wrapping_add(1);
                drop(st);
                let _ = self.events.send(PageEvent::Closed(CloseReason::BrowserDisconnected));
                self.net_wake.send_modify(|n| *n += 1);
            }
            return;
        }
        if ev.params.get("tabId").and_then(Value::as_i64) != Some(self.tab_id) {
            return;
        }
        match ev.event.as_str() {
            "tab.removed" => {
                let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if st.closed.is_none() {
                    st.closed = Some(CloseReason::Closed);
                    st.frame_epoch = st.frame_epoch.wrapping_add(1);
                    drop(st);
                    let _ = self.events.send(PageEvent::Closed(CloseReason::Closed));
                    self.net_wake.send_modify(|n| *n += 1);
                }
            }
            "nav.started" => {
                let raw_fid = ev.params.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                let raw_parent = ev.params.get("parentFrameId").and_then(Value::as_i64).unwrap_or(-1);
                let url = ev.params.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                let fid = self.frame_id(raw_fid);
                let parent = (raw_parent >= 0).then(|| self.frame_id(raw_parent));
                let mut attached = None;
                let navigation;
                {
                    let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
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
                    navigation = if raw_fid == 0 { st.pending_nav.clone() } else { None };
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
                let doc = DocumentId::next();
                let mut attached = None;
                let detached;
                let navigation;
                {
                    let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.frame_epoch = st.frame_epoch.wrapping_add(1);
                    detached = remove_descendants(&mut st.frames, &fid);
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
                        navigation = st.pending_nav.take();
                    } else {
                        navigation = None;
                    }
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
                let doc = {
                    let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.frames.get(&fid).map(|f| f.document).unwrap_or_else(DocumentId::next)
                };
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

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl AbortOnDrop {
    fn take(&mut self) -> tokio::task::AbortHandle {
        self.0.take().expect("abort handle already taken")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

pub struct FfExtTabDriver {
    pub(crate) shared: Arc<SharedTab>,
    pump: tokio::task::AbortHandle,
}

impl FfExtTabDriver {
    pub async fn attach(transport: Arc<FfExtTransport>, tab_id: i64) -> DriverResult<Arc<Self>> {
        if transport.is_closed() {
            return Err(DriverError::Closed(CloseReason::BrowserDisconnected));
        }

        // Subscribe BEFORE `tabs.attach` so a tab closing or navigating while attach is in flight is never missed.
        let mut raw = transport.events();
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
            top: top.clone(),
            transport: transport.clone(),
            state: Mutex::new(TabState {
                frames,
                frame_epoch: 0,
                net: NetActivity::default(),
                closed: None,
                pending_nav: None,
            }),
            events,
            net_wake,
            net_capture: tokio::sync::Mutex::new(NetCaptureState::default()),
        });

        let pump_shared = shared.clone();
        let pump = tokio::spawn(async move {
            loop {
                match raw.recv().await {
                    Ok(ev) => pump_shared.handle_event(ev),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let mut pump_guard = AbortOnDrop(Some(pump.abort_handle()));

        let info = transport
            .send("tabs.attach", json!({ "tabId": tab_id }))
            .await
            .map_err(RpcError::into_driver_error)?;
        let top_url = info.get("url").and_then(Value::as_str).unwrap_or("about:blank").to_string();
        {
            let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(reason) = st.closed.clone() {
                return Err(DriverError::Closed(reason));
            }
            if st.frame_epoch == 0
                && let Some(top_frame) = st.frames.get_mut(&top)
            {
                top_frame.url = top_url;
            }
        }

        let driver = Arc::new(Self { shared, pump: pump_guard.take() });
        driver.refresh_frames().await?;
        driver.shared.ensure_open()?;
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

            let (ordered, detached, stale_snapshot) = {
                let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(reason) = st.closed.clone() {
                    return Err(DriverError::Closed(reason));
                }
                if st.frame_epoch != before_epoch {
                    let current = order_frames(&st.frames, self.shared.top.clone(), |f| f.parent.as_ref(), Clone::clone);
                    (current, Vec::new(), true)
                } else {
                    let mut next_map: HashMap<FrameId, Frame> = HashMap::new();
                    for item in &list {
                        let raw_fid = item.get("frameId").and_then(Value::as_i64).unwrap_or(0);
                        let raw_parent = item.get("parentFrameId").and_then(Value::as_i64).unwrap_or(-1);
                        let url = item.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                        let reported_name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let fid = self.shared.frame_id(raw_fid);
                        let parent = (raw_parent >= 0).then(|| self.shared.frame_id(raw_parent));
                        let doc = st.frames.get(&fid).map(|f| f.document).unwrap_or_else(DocumentId::next);
                        let name = if !reported_name.is_empty() {
                            reported_name.to_string()
                        } else {
                            st.frames.get(&fid).map(|f| f.name.clone()).unwrap_or_default()
                        };
                        next_map.insert(fid.clone(), Frame { id: fid, parent, url, name, document: doc });
                    }
                    if !next_map.contains_key(&self.shared.top) {
                        if let Some(existing) = st.frames.get(&self.shared.top) {
                            next_map.insert(self.shared.top.clone(), existing.clone());
                        } else {
                            next_map.insert(
                                self.shared.top.clone(),
                                Frame {
                                    id: self.shared.top.clone(),
                                    parent: None,
                                    url: "about:blank".into(),
                                    name: String::new(),
                                    document: DocumentId::next(),
                                },
                            );
                        }
                    }
                    let detached: Vec<FrameId> = st
                        .frames
                        .keys()
                        .filter(|fid| *fid != &self.shared.top && !next_map.contains_key(*fid))
                        .cloned()
                        .collect();
                    st.frames = next_map;
                    let ordered = order_frames(&st.frames, self.shared.top.clone(), |f| f.parent.as_ref(), Clone::clone);
                    (ordered, detached, false)
                }
            };

            if stale_snapshot && attempt == 0 {
                continue;
            }
            for fid in detached {
                let _ = self.shared.events.send(PageEvent::FrameDetached(fid));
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
        if children.len() == 1 {
            return Some(children[0].id.clone());
        }
        None
    }

    pub(crate) fn has_child_frames(&self) -> bool {
        self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).frames.len() > 1
    }
}

impl Drop for FfExtTabDriver {
    fn drop(&mut self) {
        self.pump.abort();
        self.shared.transport.fire_and_forget("tabs.detach", json!({ "tabId": self.shared.tab_id }));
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
            self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).pending_nav = Some(id.clone());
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
    ) -> DriverResult<DragOutcome> {
        self.do_drag(from, to, steps, modifiers).await
    }

    async fn answer_dialog(&self, _accept: bool, _text: Option<&str>) -> DriverResult<()> {
        Err(DriverError::Unsupported("dialog handling"))
    }

    async fn viewport(&self) -> DriverResult<Viewport> {
        self.do_viewport().await
    }

    async fn screenshot(&self, shot: Screenshot) -> DriverResult<Image> {
        self.do_screenshot(shot).await
    }

    async fn network_quiet(&self, quiet: Duration, max: Duration, _disarm: NetQuietDisarm) -> DriverResult<NetQuiet> {
        let deadline = Instant::now() + max;
        let mut wake = self.shared.net_wake.subscribe();
        loop {
            wake.mark_unchanged();
            let (answer, next) = {
                let mut st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(reason) = st.closed.clone() {
                    return Err(DriverError::Closed(reason));
                }
                st.net.status(Instant::now(), quiet)
            };
            if answer.quiet || Instant::now() >= deadline {
                return Ok(answer);
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next.min(deadline).into()) => {}
                _ = wake.changed() => {}
            }
        }
    }

    fn capture(&self) -> &dyn CaptureDriver {
        self
    }
}