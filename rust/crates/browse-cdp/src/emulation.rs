//! Emulation overrides that Chrome keeps per target and per debugger attachment. A cross-site iframe or worker runs
//! as its own target with its own session, so an override sent to the tab alone never reaches it: supported overrides
//! are propagated to attached child sessions and to each child that attaches later, and active overrides are restored
//! on the root session after a debugger reattach.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use browse_core::{CloseReason, DriverError, DriverResult, Emulation, Geolocation, MediaOverride, ViewportOverride};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::JoinSet;

use crate::file_chooser::file_chooser_session_gone;
use crate::network::{self, enable_params};
use crate::wire::{Cdp, CdpError, map_cdp_error};
use crate::{DriverState, Shared};

const RESUME_BACKOFF_MS: [u64; 3] = [50, 150, 400];
const MAX_EMULATE_REATTACH_ATTEMPTS: usize = 4;

/// Child target kinds that receive a subset of the tab's emulation overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildKind {
    /// Out-of-process iframe: receives user agent, media, geolocation, touch, and offline overrides.
    Iframe,
    /// Dedicated worker: receives user agent and rule-based offline overrides.
    DedicatedWorker,
    /// Shared or service worker: receives user agent and offline overrides.
    SharedOrServiceWorker,
}

impl ChildKind {
    /// Parses a CDP `targetInfo.type` into the child target kinds tracked for emulation.
    pub(crate) fn parse(kind: &str) -> Option<Self> {
        match kind {
            "iframe" => Some(Self::Iframe),
            "worker" => Some(Self::DedicatedWorker),
            "shared_worker" | "service_worker" => Some(Self::SharedOrServiceWorker),
            _ => None,
        }
    }

    /// Chromium rejects `Network.emulateNetworkConditions` on dedicated workers because it overrides process-wide
    /// renderer network state; dedicated workers use `Network.emulateNetworkConditionsByRule` instead.
    fn offline_command(self, offline: bool) -> (&'static str, Value) {
        match self {
            Self::Iframe | Self::SharedOrServiceWorker => ("Network.emulateNetworkConditions", network_conditions(offline)),
            Self::DedicatedWorker => ("Network.emulateNetworkConditionsByRule", network_conditions_by_rule(offline)),
        }
    }
}

/// Whether a recorded emulation change also applies to attached child target sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverrideScope {
    RootOnly,
    Children,
}

/// One independently fenced emulation slot on the root tab session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverrideField {
    Viewport = 0,
    Media = 1,
    UserAgent = 2,
    Geolocation = 3,
    Touch = 4,
    Offline = 5,
}

impl OverrideField {
    const ALL: [Self; 6] = [Self::Viewport, Self::Media, Self::UserAgent, Self::Geolocation, Self::Touch, Self::Offline];

    fn of(change: &Emulation) -> Self {
        match change {
            Emulation::Viewport(_) => Self::Viewport,
            Emulation::Media(_) => Self::Media,
            Emulation::UserAgent(_) => Self::UserAgent,
            Emulation::Geolocation(_) => Self::Geolocation,
            Emulation::Touch(_) => Self::Touch,
            Emulation::Offline(_) => Self::Offline,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Last known state of one override on a child session. Marked `Unknown` before awaiting a send so a failed or
/// cancelled RPC is always reconciled on the next sync, even for an identical value or a reset to the default.
enum Slot<T> {
    Known(T),
    Unknown,
}

impl<T: Default> Default for Slot<T> {
    fn default() -> Self {
        Self::Known(T::default())
    }
}

impl<T: PartialEq> Slot<T> {
    fn matches(&self, desired: &T) -> bool {
        matches!(self, Self::Known(current) if current == desired)
    }
}

#[derive(Default)]
struct SessionSync {
    user_agent: Slot<Option<Value>>,
    media: Slot<Option<Value>>,
    geolocation: Slot<Option<Value>>,
    touch: Slot<Option<Value>>,
    offline: Slot<bool>,
}

struct TrackedSession {
    kind: ChildKind,
    sync: Arc<AsyncMutex<SessionSync>>,
}

#[derive(Default)]
struct RootField {
    /// Bumped whenever a caller starts or commits a change to this field, so a stale reattach restore skips it.
    revision: u64,
    /// The newest `reattach_generation` known to have the current desired value applied on the root session.
    applied_generation: u64,
    /// Serializes a root `emulate` call with a reattach restore for this field without blocking unrelated fields.
    lock: Arc<AsyncMutex<()>>,
}

/// The overrides currently in force on the tab.
#[derive(Default, Clone)]
struct Overrides {
    viewport: Option<Value>,
    media: Option<Value>,
    user_agent: Option<Value>,
    geolocation: Option<Value>,
    touch: Option<Value>,
    offline: bool,
}

enum RootRestore {
    Command(&'static str, Value),
    Offline,
}

impl Overrides {
    fn is_set(&self, field: OverrideField) -> bool {
        match field {
            OverrideField::Viewport => self.viewport.is_some(),
            OverrideField::Media => self.media.is_some(),
            OverrideField::UserAgent => self.user_agent.is_some(),
            OverrideField::Geolocation => self.geolocation.is_some(),
            OverrideField::Touch => self.touch.is_some(),
            OverrideField::Offline => self.offline,
        }
    }

    fn restore_command(&self, field: OverrideField) -> Option<RootRestore> {
        match field {
            OverrideField::Viewport => self.viewport.clone().map(|p| RootRestore::Command("Emulation.setDeviceMetricsOverride", p)),
            OverrideField::Media => self.media.clone().map(|p| RootRestore::Command("Emulation.setEmulatedMedia", p)),
            OverrideField::UserAgent => self.user_agent.clone().map(|p| RootRestore::Command("Emulation.setUserAgentOverride", p)),
            OverrideField::Geolocation => self.geolocation.clone().map(|p| RootRestore::Command("Emulation.setGeolocationOverride", p)),
            OverrideField::Touch => self.touch.clone().map(|p| RootRestore::Command("Emulation.setTouchEmulationEnabled", p)),
            OverrideField::Offline => self.offline.then_some(RootRestore::Offline),
        }
    }
}

/// Desired emulation overrides plus per-session and per-field sync locks so a slow target never stalls its siblings
/// and a stale reattach restore never overwrites a newer `emulate` call.
#[derive(Default)]
pub(crate) struct ChildEmulation {
    desired: Overrides,
    root: [RootField; 6],
    sessions: HashMap<String, TrackedSession>,
}

fn viewport_params(v: &ViewportOverride) -> Value {
    let mut params = json!({
        "width": v.width,
        "height": v.height,
        "deviceScaleFactor": v.device_scale_factor,
        "mobile": v.mobile,
    });
    // CDP treats 0 as "don't override", so only derive screen metrics when both dimensions are set.
    if v.mobile && v.width > 0 && v.height > 0 {
        let (orientation, angle) = if v.height >= v.width { ("portraitPrimary", 0) } else { ("landscapePrimary", 90) };
        params["screenWidth"] = json!(v.width);
        params["screenHeight"] = json!(v.height);
        params["screenOrientation"] = json!({ "type": orientation, "angle": angle });
    }
    params
}

fn media_params(override_: &MediaOverride) -> Value {
    let features: Vec<Value> = override_.features.iter().map(|f| json!({ "name": f.name, "value": f.value })).collect();
    json!({ "media": override_.media, "features": features })
}

fn empty_media_params() -> Value {
    json!({ "media": "", "features": [] })
}

fn geolocation_params(g: &Geolocation) -> Value {
    json!({ "latitude": g.latitude, "longitude": g.longitude, "accuracy": g.accuracy })
}

fn network_conditions(offline: bool) -> Value {
    json!({ "offline": offline, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 })
}

fn network_conditions_by_rule(offline: bool) -> Value {
    let rules = if offline {
        json!([{ "urlPattern": "", "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 }])
    } else {
        json!([])
    };
    json!({ "offline": offline, "matchedNetworkConditions": rules })
}

fn auto_attach_params(wait_for_debugger: bool) -> Value {
    json!({ "autoAttach": true, "waitForDebuggerOnStart": wait_for_debugger, "flatten": true })
}

fn session_gone(error: &CdpError) -> bool {
    const GONE: &[&str] = &["Session with given id not found", "Debugger is not attached", "Inspected target navigated or closed"];
    file_chooser_session_gone(error)
        || matches!(error, CdpError::Unattachable(_))
        || matches!(error, CdpError::Protocol(m) if GONE.iter().any(|needle| m.contains(needle)))
}

async fn send_slot(
    cdp: &dyn Cdp,
    session: &str,
    slot: &mut Slot<Option<Value>>,
    desired: &Option<Value>,
    (method, params): (&'static str, Value),
) -> Result<(), CdpError> {
    *slot = Slot::Unknown;
    cdp.send(method, params, Some(session)).await?;
    *slot = Slot::Known(desired.clone());
    Ok(())
}

impl ChildEmulation {
    /// Whether any child-applicable override is in force, so new child targets should wait for it before running.
    pub(crate) fn active(&self) -> bool {
        let d = &self.desired;
        d.user_agent.is_some() || d.media.is_some() || d.geolocation.is_some() || d.touch.is_some() || d.offline
    }

    /// Whether any active override has not yet been confirmed on `generation`'s root session.
    pub(crate) fn has_pending_restore(&self, generation: u64) -> bool {
        OverrideField::ALL.iter().any(|&field| self.root[field.index()].applied_generation < generation && self.desired.is_set(field))
    }

    /// Drops tracked child sessions from the previous debugger attachment while keeping desired overrides to restore.
    pub(crate) fn reset_sessions_on_reattach(&mut self) {
        self.sessions.clear();
    }

    /// Registers an attached child target session, preserving its sync state if the relay replays an existing session.
    pub(crate) fn register_session(&mut self, session: String, kind: ChildKind) {
        if session.is_empty() {
            return;
        }
        let entry = self.sessions.entry(session).or_insert_with(|| TrackedSession { kind, sync: Arc::default() });
        if entry.kind != kind {
            *entry = TrackedSession { kind, sync: Arc::default() };
        }
    }

    pub(crate) fn remove_session(&mut self, session: &str) {
        self.sessions.remove(session);
    }

    fn contains_kind(&self, session: &str, kind: ChildKind) -> bool {
        self.sessions.get(session).is_some_and(|entry| entry.kind == kind)
    }

    fn session_lock(&self, session: &str) -> Option<(ChildKind, Arc<AsyncMutex<SessionSync>>)> {
        self.sessions.get(session).map(|entry| (entry.kind, entry.sync.clone()))
    }

    fn is_current(&self, session: &str, lock: &Arc<AsyncMutex<SessionSync>>) -> bool {
        self.sessions.get(session).is_some_and(|current| Arc::ptr_eq(&current.sync, lock))
    }

    fn begin_root(&mut self, field: OverrideField) -> Arc<AsyncMutex<()>> {
        let slot = &mut self.root[field.index()];
        slot.revision = slot.revision.wrapping_add(1);
        slot.lock.clone()
    }

    /// Records `change` after it succeeded on the root session of `applied_generation`.
    fn record(&mut self, change: &Emulation, applied_generation: u64) -> OverrideScope {
        let field = OverrideField::of(change);
        let scope = match change {
            Emulation::Viewport(vp) => {
                self.desired.viewport = vp.as_ref().map(viewport_params);
                OverrideScope::RootOnly
            }
            Emulation::Media(override_) => {
                let set = !override_.media.is_empty() || !override_.features.is_empty();
                self.desired.media = set.then(|| media_params(override_));
                OverrideScope::Children
            }
            Emulation::UserAgent(agent) => {
                let set = agent.as_deref().is_some_and(|a| !a.trim().is_empty());
                self.desired.user_agent = set.then(|| crate::ua::user_agent_override_params(agent.as_deref()));
                OverrideScope::Children
            }
            Emulation::Geolocation(geo) => {
                self.desired.geolocation = geo.as_ref().map(geolocation_params);
                OverrideScope::Children
            }
            Emulation::Touch(max_points) => {
                self.desired.touch = max_points.map(|n| json!({ "enabled": true, "maxTouchPoints": n }));
                OverrideScope::Children
            }
            Emulation::Offline(offline) => {
                self.desired.offline = *offline;
                OverrideScope::Children
            }
        };
        let slot = &mut self.root[field.index()];
        slot.revision = slot.revision.wrapping_add(1);
        slot.applied_generation = slot.applied_generation.max(applied_generation);
        scope
    }

    fn pending_restore(&self, field: OverrideField, generation: u64) -> Option<(u64, Arc<AsyncMutex<()>>, RootRestore)> {
        let slot = &self.root[field.index()];
        if slot.applied_generation >= generation {
            return None;
        }
        let cmd = self.desired.restore_command(field)?;
        Some((slot.revision, slot.lock.clone(), cmd))
    }

    fn mark_restored(&mut self, field: OverrideField, generation: u64, revision: u64) {
        let slot = &mut self.root[field.index()];
        if slot.revision == revision {
            slot.applied_generation = slot.applied_generation.max(generation);
        }
    }
}

impl Shared {
    /// Applies one emulation change to the root tab session, records it, and propagates it to attached child targets.
    ///
    /// If a debugger reattach happens while the root RPC is in flight, the change is re-applied on the new generation
    /// (up to `MAX_EMULATE_REATTACH_ATTEMPTS`) unless a newer `emulate` call for the same field superseded it, so
    /// `Ok(())` is never returned for an override that only landed on a dead attachment.
    pub(crate) async fn emulate(self: &Arc<Self>, change: Emulation) -> DriverResult<()> {
        let field = OverrideField::of(&change);
        let lock = self.state.lock().unwrap().emulation.begin_root(field);
        let root_guard = lock.lock().await;
        let mut attempt = 0;
        let (_offline_permit, propagate) = loop {
            let (start_gen, start_rev) = {
                let st = self.state.lock().unwrap();
                if st.closed {
                    return Err(DriverError::Closed(CloseReason::Closed));
                }
                (st.reattach_generation, st.emulation.root[field.index()].revision)
            };
            let offline_permit = self.send_root_emulation(&change).await?;
            let commit = {
                let mut st = self.state.lock().unwrap();
                if st.closed {
                    return Err(DriverError::Closed(CloseReason::Closed));
                }
                if st.reattach_generation == start_gen {
                    Ok(self.record_emulation_locked(&mut st, &change, start_gen))
                } else {
                    // `set_offline(true)` may have set `offline` after `reset_on_reattach` cleared it for the new root.
                    if matches!(change, Emulation::Offline(true)) {
                        self.network_domain.lock().unwrap().offline = false;
                    }
                    Err(st.emulation.root[field.index()].revision != start_rev)
                }
            };
            match commit {
                Ok(propagate) => break (offline_permit, propagate),
                Err(true) => return Err(DriverError::Stale),
                Err(false) => {
                    // Release the network lifecycle lock before retrying `set_offline`.
                    drop(offline_permit);
                    attempt += 1;
                    if attempt >= MAX_EMULATE_REATTACH_ATTEMPTS {
                        return Err(DriverError::Stale);
                    }
                }
            }
        };
        drop(root_guard);
        if let Some((sessions, toggled)) = propagate {
            self.propagate_emulation(sessions, toggled).await;
        }
        Ok(())
    }

    async fn send_root_emulation(&self, change: &Emulation) -> DriverResult<Option<OwnedMutexGuard<()>>> {
        match change {
            Emulation::Viewport(None) => {
                self.cdp.send("Emulation.clearDeviceMetricsOverride", json!({}), None).await.map_err(map_cdp_error)?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                self.cdp.send("Emulation.clearDeviceMetricsOverride", json!({}), None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Viewport(Some(v)) => {
                self.cdp.send("Emulation.setDeviceMetricsOverride", viewport_params(v), None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Media(override_) => {
                self.cdp.send("Emulation.setEmulatedMedia", media_params(override_), None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::UserAgent(agent) => {
                let params = crate::ua::user_agent_override_params(agent.as_deref());
                self.cdp.send("Emulation.setUserAgentOverride", params, None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Geolocation(None) => {
                self.cdp.send("Emulation.clearGeolocationOverride", json!({}), None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Geolocation(Some(geo)) => {
                self.cdp.send("Emulation.setGeolocationOverride", geolocation_params(geo), None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Touch(max_points) => {
                let params = json!({ "enabled": max_points.is_some(), "maxTouchPoints": max_points.unwrap_or(1) });
                self.cdp.send("Emulation.setTouchEmulationEnabled", params, None).await.map_err(map_cdp_error)?;
                Ok(None)
            }
            Emulation::Offline(offline) => Ok(Some(network::set_offline(self.cdp.as_ref(), &self.network_domain, *offline).await?)),
        }
    }

    fn record_emulation_locked(
        &self,
        st: &mut DriverState,
        change: &Emulation,
        applied_generation: u64,
    ) -> Option<(Vec<(String, ChildKind)>, bool)> {
        if st.emulation.record(change, applied_generation) == OverrideScope::RootOnly {
            return None;
        }
        let active = st.emulation.active();
        let mut guard = self.network_domain.lock().unwrap();
        let toggled = guard.emulating != active && !guard.capture;
        guard.emulating = active;
        guard.desired_offline = st.emulation.desired.offline;
        let sessions = st.emulation.sessions.iter().map(|(id, entry)| (id.clone(), entry.kind)).collect();
        Some((sessions, toggled))
    }

    /// Brings every attached child session in line with an emulation change the tab just took, and makes children
    /// that attach later start paused while any child-applicable override is in force.
    async fn propagate_emulation(self: &Arc<Self>, sessions: Vec<(String, ChildKind)>, toggled: bool) {
        if toggled {
            let wait = self.wait_for_debugger_on_start();
            let _ = self.cdp.send("Target.setAutoAttach", auto_attach_params(wait), None).await;
        }
        let mut tasks = JoinSet::new();
        for (session, kind) in sessions {
            let shared = Arc::clone(self);
            tasks.spawn(browse_core::run_internal(async move {
                if toggled && kind == ChildKind::Iframe {
                    let wait = shared.wait_for_debugger_on_start();
                    let _ = shared.cdp.send("Target.setAutoAttach", auto_attach_params(wait), Some(&session)).await;
                }
                shared.sync_child_emulation(&session).await;
            }));
        }
        while tasks.join_next().await.is_some() {}
    }

    /// Returns the current `reattach_generation` when any active root override still needs to be restored on it.
    pub(crate) fn pending_emulation_restore(&self) -> Option<u64> {
        let st = self.state.lock().unwrap();
        (!st.closed && st.emulation.has_pending_restore(st.reattach_generation)).then_some(st.reattach_generation)
    }

    /// Re-applies any active emulation override not yet confirmed on `generation`'s root session.
    ///
    /// Each field is fenced by `generation` and its own revision/lock, so a stale restore never overwrites a newer
    /// `emulate` call or a newer reattach. Fields that fail to apply stay pending so the next `ensure_page_enabled`
    /// retries them without blocking unrelated fields. Does nothing when no overrides are in force.
    pub(crate) async fn restore_root_emulation(&self, cdp: &dyn Cdp, generation: u64) {
        for field in OverrideField::ALL {
            let (expected_rev, lock) = {
                let st = self.state.lock().unwrap();
                if st.closed || st.reattach_generation != generation {
                    return;
                }
                let Some((rev, lock, _)) = st.emulation.pending_restore(field, generation) else {
                    continue;
                };
                (rev, lock)
            };
            let _guard = lock.lock().await;
            let cmd = {
                let st = self.state.lock().unwrap();
                if st.closed || st.reattach_generation != generation {
                    return;
                }
                match st.emulation.pending_restore(field, generation) {
                    Some((rev, _, cmd)) if rev == expected_rev => cmd,
                    _ => continue,
                }
            };
            let is_offline = matches!(cmd, RootRestore::Offline);
            let ok = match cmd {
                RootRestore::Command(method, params) => match cdp.send(method, params, None).await {
                    Ok(_) => true,
                    Err(err) if session_gone(&err) => return,
                    Err(_) => false,
                },
                RootRestore::Offline => match network::set_offline(cdp, &self.network_domain, true).await {
                    Ok(_permit) => true,
                    Err(DriverError::Closed(_) | DriverError::Unattachable(_)) => return,
                    Err(_) => false,
                },
            };
            if ok {
                let mut st = self.state.lock().unwrap();
                if st.reattach_generation == generation {
                    st.emulation.mark_restored(field, generation, expected_rev);
                } else if is_offline {
                    self.network_domain.lock().unwrap().offline = false;
                }
            }
        }
    }

    /// Applies worker-supported emulation overrides before resuming a paused worker target.
    pub(crate) async fn attach_worker(&self, session: String, kind: ChildKind, waiting: bool) {
        self.sync_child_emulation(&session).await;
        if waiting {
            self.wait_for_network_session(&session).await;
            self.resume_if_waiting(&session, Some(kind)).await;
        }
    }

    /// Converges one child session to the latest desired emulation overrides under that session's own lock.
    pub(crate) async fn sync_child_emulation(&self, session: &str) {
        let (kind, lock) = {
            let st = self.state.lock().unwrap();
            if st.closed {
                return;
            }
            let Some(entry) = st.emulation.session_lock(session) else {
                return;
            };
            entry
        };
        let mut sync = lock.lock().await;
        let mut failed = 0u8;
        let is_iframe = kind == ChildKind::Iframe;
        loop {
            let desired = {
                let st = self.state.lock().unwrap();
                if st.closed || !st.emulation.is_current(session, &lock) {
                    return;
                }
                st.emulation.desired.clone()
            };
            let (bit, res) = if failed & 1 == 0 && !sync.user_agent.matches(&desired.user_agent) {
                let params = desired.user_agent.clone().unwrap_or_else(|| crate::ua::user_agent_override_params(None));
                (1, send_slot(self.cdp.as_ref(), session, &mut sync.user_agent, &desired.user_agent, ("Emulation.setUserAgentOverride", params)).await)
            } else if is_iframe && failed & 2 == 0 && !sync.media.matches(&desired.media) {
                let params = desired.media.clone().unwrap_or_else(empty_media_params);
                (2, send_slot(self.cdp.as_ref(), session, &mut sync.media, &desired.media, ("Emulation.setEmulatedMedia", params)).await)
            } else if is_iframe && failed & 4 == 0 && !sync.geolocation.matches(&desired.geolocation) {
                let cmd = match &desired.geolocation {
                    Some(params) => ("Emulation.setGeolocationOverride", params.clone()),
                    None => ("Emulation.clearGeolocationOverride", json!({})),
                };
                (4, send_slot(self.cdp.as_ref(), session, &mut sync.geolocation, &desired.geolocation, cmd).await)
            } else if is_iframe && failed & 8 == 0 && !sync.touch.matches(&desired.touch) {
                let params = desired.touch.clone().unwrap_or_else(|| json!({ "enabled": false, "maxTouchPoints": 1 }));
                (8, send_slot(self.cdp.as_ref(), session, &mut sync.touch, &desired.touch, ("Emulation.setTouchEmulationEnabled", params)).await)
            } else if failed & 16 == 0 && !sync.offline.matches(&desired.offline) {
                (16, self.sync_child_offline(session, kind, &mut sync.offline, desired.offline).await)
            } else {
                return;
            };
            if let Err(err) = res {
                if session_gone(&err) {
                    return;
                }
                failed |= bit;
            }
        }
    }

    async fn sync_child_offline(&self, session: &str, kind: ChildKind, slot: &mut Slot<bool>, offline: bool) -> Result<(), CdpError> {
        *slot = Slot::Unknown;
        let (method, params) = kind.offline_command(offline);
        if offline {
            // Workers accept offline conditions without turning on `Network.enable`, avoiding worker event traffic.
            let enable = if kind == ChildKind::Iframe {
                let res = self.cdp.send("Network.enable", enable_params(), Some(session)).await;
                if res.as_ref().is_err_and(session_gone) {
                    return res.map(|_| ());
                }
                res.map(|_| ())
            } else {
                Ok(())
            };
            self.cdp.send(method, params, Some(session)).await?;
            enable?;
        } else {
            let reset = self.cdp.send(method, params, Some(session)).await;
            if reset.as_ref().is_err_and(session_gone) {
                return reset.map(|_| ());
            }
            // Disable `Network` on workers too when no capture is active: a capture that stopped while offline kept
            // the worker's `Network` domain enabled so Chromium's `NetworkHandler::Disable` would not clear offline.
            let disable = !self.network_domain.lock().unwrap().capture;
            if disable {
                self.cdp.send("Network.disable", json!({}), Some(session)).await?;
            }
            reset?;
        }
        *slot = Slot::Known(offline);
        Ok(())
    }

    /// Resumes a paused child target, retrying transient failures so a hiccup never leaves it frozen.
    pub(crate) async fn resume_if_waiting(&self, session: &str, kind: Option<ChildKind>) {
        let generation = self.state.lock().unwrap().reattach_generation;
        let alive = || {
            let st = self.state.lock().unwrap();
            let tracked_alive = match kind {
                Some(ChildKind::Iframe) => st.sessions.contains_key(session),
                Some(kind @ (ChildKind::DedicatedWorker | ChildKind::SharedOrServiceWorker)) => st.emulation.contains_kind(session, kind),
                None => true,
            };
            !st.closed && st.reattach_generation == generation && tracked_alive
        };
        for attempt in 0..=RESUME_BACKOFF_MS.len() {
            if !alive() {
                return;
            }
            match self.cdp.send("Runtime.runIfWaitingForDebugger", json!({}), Some(session)).await {
                Ok(_) => return,
                Err(err) if session_gone(&err) => return,
                Err(_) => {
                    let Some(&delay_ms) = RESUME_BACKOFF_MS.get(attempt) else { return };
                    if !alive() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use browse_core::{FrameId, MediaFeature, TabDriver};
    use tokio::sync::{Notify, broadcast};

    use super::*;
    use crate::{CdpEvent, CdpTabDriver, DEBUGGER_REATTACHED};

    type Gate = (Arc<Notify>, Arc<Notify>);
    type CallKey = (Option<String>, String);
    type ReplyQueue = VecDeque<Result<Value, CdpError>>;

    struct FakeCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Option<String>, Value)>>,
        gates: Mutex<HashMap<CallKey, VecDeque<Gate>>>,
        replies: Mutex<HashMap<CallKey, ReplyQueue>>,
        refuse_attach: AtomicBool,
    }

    impl FakeCdp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(64).0,
                sent: Mutex::new(Vec::new()),
                gates: Mutex::new(HashMap::new()),
                replies: Mutex::new(HashMap::new()),
                refuse_attach: AtomicBool::new(false),
            })
        }

        fn gate(&self, session: &str, method: &str) -> Gate {
            let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            self.gates.lock().unwrap().entry((Some(session.into()), method.into())).or_default().push_back(gate.clone());
            gate
        }

        fn gate_root(&self, method: &str) -> Gate {
            let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            self.gates.lock().unwrap().entry((None, method.into())).or_default().push_back(gate.clone());
            gate
        }

        fn reply(&self, session: &str, method: &str, result: Result<Value, CdpError>) {
            self.replies.lock().unwrap().entry((Some(session.into()), method.into())).or_default().push_back(result);
        }

        fn reply_root(&self, method: &str, result: Result<Value, CdpError>) {
            self.replies.lock().unwrap().entry((None, method.into())).or_default().push_back(result);
        }

        fn reattach(&self) {
            let _ = self.events.send(CdpEvent { method: DEBUGGER_REATTACHED.into(), params: json!({}), session_id: None });
        }

        fn attach(&self, session: &str, kind: &str, waiting: bool) {
            let _ = self.events.send(CdpEvent {
                method: "Target.attachedToTarget".into(),
                params: json!({
                    "sessionId": session,
                    "targetInfo": { "type": kind, "targetId": format!("frame-{session}") },
                    "waitingForDebugger": waiting,
                }),
                session_id: None,
            });
        }

        fn detach(&self, session: &str) {
            let _ = self.events.send(CdpEvent {
                method: "Target.detachedFromTarget".into(),
                params: json!({ "sessionId": session }),
                session_id: None,
            });
        }

        fn count(&self, session: &str, method: &str) -> usize {
            self.sent.lock().unwrap().iter().filter(|(m, s, _)| s.as_deref() == Some(session) && m == method).count()
        }

        fn methods_for(&self, session: &str) -> Vec<String> {
            self.sent.lock().unwrap().iter().filter(|(_, s, _)| s.as_deref() == Some(session)).map(|(m, _, _)| m.clone()).collect()
        }

        fn params_for(&self, session: Option<&str>, method: &str) -> Vec<Value> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, s, _)| s.as_deref() == session && m == method)
                .map(|(_, _, p)| p.clone())
                .collect()
        }

        fn user_agents(&self, session: &str) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, s, _)| s.as_deref() == Some(session) && m == "Emulation.setUserAgentOverride")
                .map(|(_, _, p)| p["userAgent"].as_str().unwrap_or_default().to_string())
                .collect()
        }
    }

    #[async_trait]
    impl Cdp for FakeCdp {
        async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), session.map(str::to_string), params));
            if self.refuse_attach.load(Ordering::SeqCst) {
                // Mirrors the relay announcing DEBUGGER_REATTACHED before a failing debugger.attach attempt.
                self.reattach();
                return Err(CdpError::Detached("Debugger is not attached".into()));
            }
            let key = (session.map(str::to_string), method.to_string());
            let gate = self.gates.lock().unwrap().get_mut(&key).and_then(VecDeque::pop_front);
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            let reply = self.replies.lock().unwrap().get_mut(&key).and_then(VecDeque::pop_front);
            reply.unwrap_or_else(|| {
                if method == "Page.getFrameTree" && session.is_none() {
                    Ok(json!({ "frameTree": { "frame": { "id": "main", "loaderId": "loader-main", "url": "https://example.com/" } } }))
                } else {
                    Ok(json!({}))
                }
            })
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for condition");
    }

    #[tokio::test]
    async fn a_new_child_gets_only_the_overrides_in_force_and_offline_respects_capture() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::UserAgent(Some("TestAgent/1.0".into()))).await.unwrap();
        driver.emulate(Emulation::Touch(Some(5))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.user_agents("s1"), ["TestAgent/1.0"]);
        assert_eq!(cdp.count("s1", "Emulation.setTouchEmulationEnabled"), 1);
        assert_eq!(cdp.count("s1", "Emulation.setGeolocationOverride"), 0);
        assert_eq!(cdp.count("s1", "Emulation.clearGeolocationOverride"), 0);
        assert_eq!(cdp.count("s1", "Network.enable"), 1);
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 1);

        driver.shared.network_domain.lock().unwrap().capture = true;
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);
        assert_eq!(cdp.count("s1", "Network.disable"), 0);

        driver.shared.network_domain.lock().unwrap().capture = false;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.disable"), 1);
    }

    #[tokio::test]
    async fn hung_child_does_not_block_sibling_attach_and_resume() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach("a", "iframe", false);
        until(|| cdp.count("a", "Target.setAutoAttach") == 1).await;

        let (entered_a, release_a) = cdp.gate("a", "Emulation.setUserAgentOverride");
        let emulate_task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await }
        });
        entered_a.notified().await;

        // While OOPIF A is stalled inside setUserAgentOverride, OOPIF B attaches, receives the override, and resumes.
        cdp.attach("b", "iframe", true);
        until(|| cdp.count("b", "Runtime.runIfWaitingForDebugger") == 1).await;
        assert_eq!(cdp.user_agents("b"), ["Agent/1"]);

        release_a.notify_one();
        emulate_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn resume_retries_transient_errors_and_stops_when_session_is_gone() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());

        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Protocol("Internal error".into())));
        cdp.attach("s1", "iframe", true);
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 3).await;

        // Non-iframe paused targets are not in `st.sessions`, so they must still resume and retry.
        cdp.reply("w1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.attach("w1", "worker", true);
        until(|| cdp.count("w1", "Runtime.runIfWaitingForDebugger") == 2).await;

        // Missing or detached session errors stop immediately without retrying.
        cdp.reply("missing", "Runtime.runIfWaitingForDebugger", Err(CdpError::Protocol("No session with given id".into())));
        driver.shared.resume_if_waiting("missing", None).await;
        assert_eq!(cdp.count("missing", "Runtime.runIfWaitingForDebugger"), 1);

        cdp.reply("detached", "Runtime.runIfWaitingForDebugger", Err(CdpError::Detached("Target closed".into())));
        driver.shared.resume_if_waiting("detached", None).await;
        assert_eq!(cdp.count("detached", "Runtime.runIfWaitingForDebugger"), 1);

        // A tracked iframe detached before a retry stops retrying and prunes its per-session sync entry.
        let (entered, release) = cdp.gate("s2", "Runtime.runIfWaitingForDebugger");
        cdp.reply("s2", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.attach("s2", "iframe", true);
        entered.notified().await;
        cdp.detach("s2");
        until(|| !driver.shared.state.lock().unwrap().sessions.contains_key("s2")).await;
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(cdp.count("s2", "Runtime.runIfWaitingForDebugger"), 1);
        assert!(!driver.shared.state.lock().unwrap().emulation.sessions.contains_key("s2"));
    }

    #[tokio::test]
    async fn concurrent_emulate_during_attach_converges_to_latest_override() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();

        let (entered, release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        cdp.attach("s1", "iframe", true);
        entered.notified().await;

        let update = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/2".into()))).await }
        });
        until(|| {
            driver.shared.state.lock().unwrap().emulation.desired.user_agent.as_ref().and_then(|v| v["userAgent"].as_str())
                == Some("Agent/2")
        })
        .await;

        release.notify_one();
        update.await.unwrap().unwrap();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 1).await;
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/2"]);
    }

    #[tokio::test]
    async fn failed_or_cancelled_user_agent_send_is_reconciled_on_retry_and_reset() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;

        // Failed send, then identical retry.
        cdp.reply("s1", "Emulation.setUserAgentOverride", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1"]);

        // Failed send, then reset to None.
        cdp.reply("s1", "Emulation.setUserAgentOverride", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::UserAgent(Some("Agent/2".into()))).await.unwrap();
        driver.emulate(Emulation::UserAgent(None)).await.unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", ""]);

        // Cancelled send from Known(None), then reset to None still clears the unknown remote state.
        let (entered, _release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/3".into()))).await }
        });
        entered.notified().await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), driver.emulate(Emulation::UserAgent(None))).await.unwrap().unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", "", "Agent/3", ""]);

        // Cancelled send, then identical retry resends the value.
        let (entered, _release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/4".into()))).await }
        });
        entered.notified().await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), driver.emulate(Emulation::UserAgent(Some("Agent/4".into()))))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", "", "Agent/3", "", "Agent/4", "Agent/4"]);
    }

    #[tokio::test]
    async fn pre_resume_frame_tree_merges_before_resume_and_does_not_overwrite_navigation() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        let id = FrameId::from("frame-s1");

        cdp.reply(
            "s1",
            "Page.getFrameTree",
            Ok(json!({ "frameTree": { "frame": { "id": "frame-s1", "loaderId": "L1", "url": "https://a.test/initial" } } })),
        );
        let (entered, release) = cdp.gate("s1", "Runtime.runIfWaitingForDebugger");
        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));

        cdp.attach("s1", "iframe", true);
        entered.notified().await;
        assert_eq!(driver.shared.state.lock().unwrap().frames.get(&id).map(|e| e.frame.url.clone()).as_deref(), Some("https://a.test/initial"));

        let _ = cdp.events.send(CdpEvent {
            method: "Page.frameNavigated".into(),
            params: json!({ "frame": { "id": "frame-s1", "loaderId": "L2", "url": "https://a.test/navigated" } }),
            session_id: Some("s1".into()),
        });
        until(|| driver.shared.state.lock().unwrap().frames.get(&id).is_some_and(|e| e.loader_id == "L2")).await;

        release.notify_one();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let st = driver.shared.state.lock().unwrap();
        let entry = &st.frames[&id];
        assert_eq!(entry.frame.url, "https://a.test/navigated");
        assert_eq!(entry.loader_id, "L2");
    }

    #[tokio::test]
    async fn inactive_emulation_keeps_wait_for_debugger_false() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        assert!(!driver.shared.wait_for_debugger_on_start());

        cdp.attach("plain", "iframe", false);
        until(|| cdp.count("plain", "Target.setAutoAttach") == 1).await;
        driver.emulate(Emulation::UserAgent(None)).await.unwrap();
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert!(!driver.shared.wait_for_debugger_on_start());

        let sent = cdp.sent.lock().unwrap();
        let waits: Vec<bool> = sent
            .iter()
            .filter(|(m, _, _)| m == "Target.setAutoAttach")
            .filter_map(|(_, _, p)| p["waitForDebuggerOnStart"].as_bool())
            .collect();
        assert_eq!(waits, [false]);
    }

    #[tokio::test]
    async fn transient_network_enable_failure_still_sends_offline_before_resume() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        cdp.reply("s1", "Network.enable", Err(CdpError::Timeout(10)));
        let (entered, release) = cdp.gate("s1", "Network.emulateNetworkConditions");
        cdp.attach("s1", "iframe", true);
        entered.notified().await;

        assert_eq!(cdp.count("s1", "Network.enable"), 1);
        assert_eq!(cdp.count("s1", "Runtime.runIfWaitingForDebugger"), 0);
        let offline_sent = cdp.sent.lock().unwrap().iter().any(|(m, s, p)| {
            s.as_deref() == Some("s1") && m == "Network.emulateNetworkConditions" && p["offline"].as_bool() == Some(true)
        });
        assert!(offline_sent);

        release.notify_one();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 1).await;

        // The slot stays Unknown after the failed enable, so the next sync reconciles it.
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.enable"), 2);
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);

        // A terminal enable error stops without sending offline conditions to the gone session.
        cdp.reply("s2", "Network.enable", Err(CdpError::Detached("Target closed".into())));
        cdp.attach("s2", "iframe", false);
        until(|| cdp.count("s2", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.count("s2", "Network.enable"), 1);
        assert_eq!(cdp.count("s2", "Network.emulateNetworkConditions"), 0);
    }

    #[tokio::test]
    async fn transient_offline_reset_failure_disables_only_without_capture_and_retries() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 1);

        // With capture off, a transient reset failure still disables Network and leaves the slot Unknown for retry.
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);
        assert_eq!(cdp.count("s1", "Network.disable"), 1);
        let lock = driver.shared.state.lock().unwrap().emulation.sessions["s1"].sync.clone();
        assert!(matches!(lock.lock().await.offline, Slot::Unknown));

        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 3);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
        assert!(matches!(lock.lock().await.offline, Slot::Known(false)));

        // With capture on, a transient reset failure leaves Network enabled and still retries on the next sync.
        driver.shared.network_domain.lock().unwrap().capture = true;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 4);
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 5);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
        assert!(matches!(lock.lock().await.offline, Slot::Unknown));

        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 6);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);

        // A terminal reset error skips Network.disable even when capture is off.
        driver.shared.network_domain.lock().unwrap().capture = false;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Detached("Target closed".into())));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 8);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
    }

    #[tokio::test]
    async fn media_emulation_propagates_to_iframes_and_resets_cleanly() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach("early", "iframe", false);
        until(|| cdp.count("early", "Target.setAutoAttach") == 1).await;

        let dark_print = MediaOverride {
            media: "print".into(),
            features: vec![MediaFeature { name: "prefers-color-scheme".into(), value: "dark".into() }],
        };
        driver.emulate(Emulation::Media(dark_print)).await.unwrap();
        assert!(driver.shared.wait_for_debugger_on_start());

        let expected = json!({ "media": "print", "features": [{ "name": "prefers-color-scheme", "value": "dark" }] });
        assert_eq!(cdp.params_for(Some("early"), "Emulation.setEmulatedMedia"), vec![expected.clone()]);

        cdp.attach("late", "iframe", true);
        until(|| cdp.count("late", "Runtime.runIfWaitingForDebugger") == 1).await;
        let late_methods = cdp.methods_for("late");
        let media_pos = late_methods.iter().position(|m| m == "Emulation.setEmulatedMedia").unwrap();
        let resume_pos = late_methods.iter().position(|m| m == "Runtime.runIfWaitingForDebugger").unwrap();
        assert!(media_pos < resume_pos);
        assert_eq!(cdp.params_for(Some("late"), "Emulation.setEmulatedMedia"), vec![expected.clone()]);

        driver.emulate(Emulation::Media(MediaOverride::default())).await.unwrap();
        assert!(!driver.shared.wait_for_debugger_on_start());
        let cleared = json!({ "media": "", "features": [] });
        assert_eq!(cdp.params_for(Some("early"), "Emulation.setEmulatedMedia"), vec![expected.clone(), cleared.clone()]);
        assert_eq!(cdp.params_for(Some("late"), "Emulation.setEmulatedMedia"), vec![expected, cleared]);

        cdp.attach("after", "iframe", false);
        until(|| cdp.count("after", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.count("after", "Emulation.setEmulatedMedia"), 0);
    }

    #[tokio::test]
    async fn workers_get_only_supported_overrides_before_resume_and_resume_on_error() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver
            .emulate(Emulation::Viewport(Some(ViewportOverride { width: 800, height: 600, device_scale_factor: 2.0, mobile: true })))
            .await
            .unwrap();
        driver
            .emulate(Emulation::Media(MediaOverride {
                media: "screen".into(),
                features: vec![MediaFeature { name: "prefers-color-scheme".into(), value: "dark".into() }],
            }))
            .await
            .unwrap();
        driver.emulate(Emulation::UserAgent(Some("WorkerAgent/1.0".into()))).await.unwrap();
        driver
            .emulate(Emulation::Geolocation(Some(Geolocation { latitude: 37.77, longitude: -122.41, accuracy: 25.0 })))
            .await
            .unwrap();
        driver.emulate(Emulation::Touch(Some(5))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        let cases = [
            ("w1", "worker", "Network.emulateNetworkConditionsByRule", "Network.emulateNetworkConditions"),
            ("sw1", "service_worker", "Network.emulateNetworkConditions", "Network.emulateNetworkConditionsByRule"),
            ("sh1", "shared_worker", "Network.emulateNetworkConditions", "Network.emulateNetworkConditionsByRule"),
        ];
        for (session, kind, expected_net, wrong_net) in cases {
            cdp.attach(session, kind, true);
            until(|| cdp.count(session, "Runtime.runIfWaitingForDebugger") == 1).await;
            assert!(!driver.shared.state.lock().unwrap().sessions.contains_key(session));

            let methods = cdp.methods_for(session);
            let ua_pos = methods.iter().position(|m| m == "Emulation.setUserAgentOverride").unwrap();
            let net_pos = methods.iter().position(|m| m == expected_net).unwrap();
            let resume_pos = methods.iter().position(|m| m == "Runtime.runIfWaitingForDebugger").unwrap();
            assert!(ua_pos < resume_pos, "{session}: {methods:?}");
            assert!(net_pos < resume_pos, "{session}: {methods:?}");
            assert_eq!(cdp.user_agents(session), ["WorkerAgent/1.0"]);
            assert_eq!(cdp.count(session, wrong_net), 0, "{session} received {wrong_net}");
            let net_params = cdp.params_for(Some(session), expected_net);
            if kind == "worker" {
                assert_eq!(
                    net_params[0],
                    json!({
                        "offline": true,
                        "matchedNetworkConditions": [{ "urlPattern": "", "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 }],
                    })
                );
            } else {
                assert_eq!(net_params[0]["offline"], json!(true));
            }

            for forbidden in [
                "Emulation.setEmulatedMedia",
                "Emulation.setGeolocationOverride",
                "Emulation.clearGeolocationOverride",
                "Emulation.setTouchEmulationEnabled",
                "Emulation.setDeviceMetricsOverride",
                "Page.enable",
                "Target.setAutoAttach",
                "Network.enable",
                "Network.disable",
            ] {
                assert_eq!(cdp.count(session, forbidden), 0, "{session} received {forbidden}");
            }
        }

        // Subsequent updates propagate to attached workers; resetting offline disables Network only when no capture runs.
        driver.emulate(Emulation::UserAgent(Some("WorkerAgent/2.0".into()))).await.unwrap();
        driver.shared.network_domain.lock().unwrap().capture = true;
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.user_agents("w1"), ["WorkerAgent/1.0", "WorkerAgent/2.0"]);
        let w1_rules = cdp.params_for(Some("w1"), "Network.emulateNetworkConditionsByRule");
        assert_eq!(w1_rules.len(), 2);
        assert_eq!(w1_rules[1], json!({ "offline": false, "matchedNetworkConditions": [] }));
        let sw1_offline: Vec<bool> = cdp
            .params_for(Some("sw1"), "Network.emulateNetworkConditions")
            .into_iter()
            .filter_map(|p| p["offline"].as_bool())
            .collect();
        assert_eq!(sw1_offline, [true, false]);
        for session in ["w1", "sw1", "sh1"] {
            assert_eq!(cdp.count(session, "Network.disable"), 0, "{session} disabled during capture");
        }

        driver.emulate(Emulation::Offline(true)).await.unwrap();
        driver.shared.network_domain.lock().unwrap().capture = false;
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        for session in ["w1", "sw1", "sh1"] {
            assert_eq!(cdp.count(session, "Network.disable"), 1, "{session} should disable after offline ends");
        }

        // An unsupported/failing worker override never stalls Runtime.runIfWaitingForDebugger.
        cdp.reply(
            "w_err",
            "Emulation.setUserAgentOverride",
            Err(CdpError::Protocol("'Emulation.setUserAgentOverride' wasn't found".into())),
        );
        cdp.attach("w_err", "worker", true);
        until(|| cdp.count("w_err", "Runtime.runIfWaitingForDebugger") == 1).await;

        // Detaching a worker removes it from emulation tracking.
        cdp.detach("w1");
        until(|| !driver.shared.state.lock().unwrap().emulation.sessions.contains_key("w1")).await;
        driver.emulate(Emulation::UserAgent(Some("WorkerAgent/3.0".into()))).await.unwrap();
        assert_eq!(cdp.user_agents("w1"), ["WorkerAgent/1.0", "WorkerAgent/2.0"]);
        assert_eq!(cdp.user_agents("sw1"), ["WorkerAgent/1.0", "WorkerAgent/2.0", "WorkerAgent/3.0"]);

        // Reattach clears remaining tracked worker sessions.
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 1).await;
        assert!(driver.shared.state.lock().unwrap().emulation.sessions.is_empty());
    }

    #[tokio::test]
    async fn reattach_restores_lazily_without_clobbering_newer_emulate() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());

        // No overrides set: reattach sends nothing.
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 1).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(cdp.sent.lock().unwrap().is_empty());

        // Viewport alone is root-only and does not pause new child targets.
        driver
            .emulate(Emulation::Viewport(Some(ViewportOverride { width: 800, height: 600, device_scale_factor: 1.0, mobile: false })))
            .await
            .unwrap();
        assert!(!driver.shared.wait_for_debugger_on_start());

        driver
            .emulate(Emulation::Media(MediaOverride {
                media: String::new(),
                features: vec![MediaFeature { name: "prefers-color-scheme".into(), value: "dark".into() }],
            }))
            .await
            .unwrap();
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        // DEBUGGER_REATTACHED alone sends nothing; restore runs lazily inside ensure_page_enabled.
        let before = cdp.sent.lock().unwrap().len();
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(cdp.sent.lock().unwrap().len(), before);
        assert_eq!(driver.shared.pending_emulation_restore(), Some(2));

        // While Media is being restored, a newer UserAgent emulate completes and must not be clobbered by Agent/1.
        let (media_entered, media_release) = cdp.gate_root("Emulation.setEmulatedMedia");
        let ensure = tokio::spawn({
            let driver = driver.clone();
            let cdp = cdp.clone();
            async move { driver.shared.ensure_page_enabled(cdp.as_ref()).await }
        });
        media_entered.notified().await;

        driver.emulate(Emulation::UserAgent(Some("Agent/2".into()))).await.unwrap();
        media_release.notify_one();
        ensure.await.unwrap().unwrap();
        assert!(driver.shared.network_domain.lock().unwrap().offline);
        assert_eq!(driver.shared.pending_emulation_restore(), None);

        let after: Vec<(String, Value)> = cdp.sent.lock().unwrap()[before..]
            .iter()
            .filter(|(_, s, _)| s.is_none())
            .map(|(m, _, p)| (m.clone(), p.clone()))
            .collect();
        assert!(after.iter().any(|(m, p)| m == "Target.setAutoAttach" && p["waitForDebuggerOnStart"] == json!(true)));
        assert!(after.iter().any(|(m, p)| m == "Network.emulateNetworkConditions" && p["offline"] == json!(true)));
        assert_eq!(after.iter().filter(|(m, _)| m == "Emulation.setDeviceMetricsOverride").count(), 1);
        assert_eq!(after.iter().filter(|(m, _)| m == "Emulation.setEmulatedMedia").count(), 1);
        let root_uas: Vec<&str> = after
            .iter()
            .filter(|(m, _)| m == "Emulation.setUserAgentOverride")
            .filter_map(|(_, p)| p["userAgent"].as_str())
            .collect();
        assert_eq!(root_uas, ["Agent/2"]);

        // Calling ensure_page_enabled again for the same generation is a no-op.
        let settled = cdp.sent.lock().unwrap().len();
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(cdp.sent.lock().unwrap().len(), settled);

        // If a newer UserAgent emulate arrives while the UserAgent restore itself is in flight, the newer call lands last.
        let before2 = cdp.sent.lock().unwrap().len();
        let (ua_entered, ua_release) = cdp.gate_root("Emulation.setUserAgentOverride");
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 3).await;
        let ensure2 = tokio::spawn({
            let driver = driver.clone();
            let cdp = cdp.clone();
            async move { driver.shared.ensure_page_enabled(cdp.as_ref()).await }
        });
        ua_entered.notified().await;
        let prev_rev = driver.shared.state.lock().unwrap().emulation.root[OverrideField::UserAgent.index()].revision;
        let update = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/3".into()))).await }
        });
        until(|| driver.shared.state.lock().unwrap().emulation.root[OverrideField::UserAgent.index()].revision > prev_rev).await;
        ua_release.notify_one();
        ensure2.await.unwrap().unwrap();
        update.await.unwrap().unwrap();
        let root_uas2: Vec<String> = cdp.sent.lock().unwrap()[before2..]
            .iter()
            .filter(|(m, s, _)| s.is_none() && m == "Emulation.setUserAgentOverride")
            .filter_map(|(_, _, p)| p["userAgent"].as_str().map(str::to_string))
            .collect();
        assert_eq!(root_uas2, ["Agent/2", "Agent/3"]);

        // A failed field restore stays pending so the next ensure_page_enabled retries only that field.
        let before3 = cdp.sent.lock().unwrap().len();
        cdp.reply_root("Emulation.setDeviceMetricsOverride", Err(CdpError::Timeout(10)));
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 4).await;
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(driver.shared.pending_emulation_restore(), Some(4));
        let root_count = |method: &str| {
            cdp.sent.lock().unwrap()[before3..].iter().filter(|(m, s, _)| s.is_none() && m == method).count()
        };
        assert_eq!(root_count("Emulation.setDeviceMetricsOverride"), 1);
        assert_eq!(root_count("Emulation.setUserAgentOverride"), 1);

        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(driver.shared.pending_emulation_restore(), None);
        assert_eq!(root_count("Emulation.setDeviceMetricsOverride"), 2);
        assert_eq!(root_count("Emulation.setUserAgentOverride"), 1);
        assert_eq!(root_count("Page.getFrameTree"), 1);
    }

    #[tokio::test]
    async fn reattach_with_persistently_refused_attach_does_not_loop() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        cdp.refuse_attach.store(true, Ordering::SeqCst);
        let before = cdp.sent.lock().unwrap().len();
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 1).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(cdp.sent.lock().unwrap().len(), before);

        // Even when a caller triggers ensure_page_enabled and the refused send announces another DEBUGGER_REATTACHED,
        // it fails on the first probe without looping or sending any emulation restore commands.
        assert!(driver.shared.ensure_page_enabled(cdp.as_ref()).await.is_err());
        until(|| driver.shared.state.lock().unwrap().reattach_generation >= 2).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        let refused: Vec<String> = cdp.sent.lock().unwrap()[before..].iter().map(|(m, _, _)| m.clone()).collect();
        assert_eq!(refused, ["Page.setLifecycleEventsEnabled"]);
        assert!(driver.shared.pending_emulation_restore().is_some());

        // Once attachment succeeds again, the next ensure_page_enabled restores the pending overrides.
        cdp.refuse_attach.store(false, Ordering::SeqCst);
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(driver.shared.pending_emulation_restore(), None);
        assert!(driver.shared.network_domain.lock().unwrap().offline);
        assert_eq!(
            cdp.sent.lock().unwrap()[before..]
                .iter()
                .filter(|(m, s, _)| s.is_none() && m == "Emulation.setUserAgentOverride")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn in_flight_emulate_reapplies_across_reattach_and_ensure_page_enabled() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();

        let (vp_entered, vp_release) = cdp.gate_root("Emulation.setDeviceMetricsOverride");
        let task = tokio::spawn({
            let driver = driver.clone();
            async move {
                driver
                    .emulate(Emulation::Viewport(Some(ViewportOverride {
                        width: 1024,
                        height: 768,
                        device_scale_factor: 2.0,
                        mobile: false,
                    })))
                    .await
            }
        });
        vp_entered.notified().await;

        // Reattach and complete ensure_page_enabled while desired.viewport is still None.
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 1).await;
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(driver.shared.state.lock().unwrap().recovered_generation, 1);
        assert_eq!(cdp.params_for(None, "Emulation.setDeviceMetricsOverride").len(), 1);

        // Old g0 RPC succeeds; emulate must re-apply on g1 before returning Ok.
        vp_release.notify_one();
        task.await.unwrap().unwrap();
        let calls = cdp.params_for(None, "Emulation.setDeviceMetricsOverride");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["width"], json!(1024));
        assert_eq!(driver.shared.state.lock().unwrap().emulation.root[OverrideField::Viewport.index()].applied_generation, 1);
        assert_eq!(driver.shared.pending_emulation_restore(), None);

        // If the re-apply on a newer generation fails, emulate returns Err and does not mark it applied.
        let (vp2_entered, vp2_release) = cdp.gate_root("Emulation.setDeviceMetricsOverride");
        let task2 = tokio::spawn({
            let driver = driver.clone();
            async move {
                driver
                    .emulate(Emulation::Viewport(Some(ViewportOverride {
                        width: 640,
                        height: 480,
                        device_scale_factor: 1.0,
                        mobile: true,
                    })))
                    .await
            }
        });
        vp2_entered.notified().await;
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 2).await;
        cdp.reply_root("Emulation.setDeviceMetricsOverride", Ok(json!({})));
        cdp.reply_root("Emulation.setDeviceMetricsOverride", Err(CdpError::Detached("Debugger is not attached".into())));
        vp2_release.notify_one();
        assert!(task2.await.unwrap().is_err());
        let st = driver.shared.state.lock().unwrap();
        assert_eq!(st.emulation.root[OverrideField::Viewport.index()].applied_generation, 1);
        assert_eq!(st.emulation.desired.viewport.as_ref().map(|v| &v["width"]), Some(&json!(1024)));
        drop(st);
        assert_eq!(driver.shared.pending_emulation_restore(), Some(2));
    }

    #[tokio::test]
    async fn viewport_params_sets_screen_metrics_only_for_sized_mobile_viewports() {
        let portrait = ViewportOverride { width: 390, height: 844, device_scale_factor: 3.0, mobile: true };
        let expected_portrait = json!({
            "width": 390,
            "height": 844,
            "deviceScaleFactor": 3.0,
            "mobile": true,
            "screenWidth": 390,
            "screenHeight": 844,
            "screenOrientation": { "type": "portraitPrimary", "angle": 0 },
        });
        assert_eq!(viewport_params(&portrait), expected_portrait);

        let landscape = ViewportOverride { width: 844, height: 390, device_scale_factor: 3.0, mobile: true };
        assert_eq!(
            viewport_params(&landscape),
            json!({
                "width": 844,
                "height": 390,
                "deviceScaleFactor": 3.0,
                "mobile": true,
                "screenWidth": 844,
                "screenHeight": 390,
                "screenOrientation": { "type": "landscapePrimary", "angle": 90 },
            })
        );

        let square = ViewportOverride { width: 500, height: 500, device_scale_factor: 2.0, mobile: true };
        assert_eq!(
            viewport_params(&square)["screenOrientation"],
            json!({ "type": "portraitPrimary", "angle": 0 })
        );

        for (width, height, mobile) in [(0, 844, true), (390, 0, true), (0, 0, true), (1280, 720, false), (600, 900, false)] {
            let params = viewport_params(&ViewportOverride { width, height, device_scale_factor: 1.0, mobile });
            assert_eq!(
                params,
                json!({ "width": width, "height": height, "deviceScaleFactor": 1.0, "mobile": mobile }),
                "({width}, {height}, mobile={mobile})"
            );
        }

        // The full mobile payload is sent on emulate and re-sent identically on reattach restore.
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Viewport(Some(portrait))).await.unwrap();
        cdp.reattach();
        until(|| driver.shared.state.lock().unwrap().reattach_generation == 1).await;
        driver.shared.ensure_page_enabled(cdp.as_ref()).await.unwrap();
        assert_eq!(cdp.params_for(None, "Emulation.setDeviceMetricsOverride"), vec![expected_portrait.clone(), expected_portrait]);
    }
}
