//! In-app panes: one private tab table per scope of an OpenCode Desktop host, beside the shared one. A pane tab's id
//! says which pane owns it, so ownership never needs a lookup.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use browse_core::{BrowserDriver, BrowserEvent, DriverError, DriverResult, ScopeId, SessionId, TabOptions, TargetId};
use tokio::sync::broadcast;

use super::{CallTracker, DriverEntry, HANDOFF_EVENT_CAP, HandoffEvent, KnownBrowser, Owner, Relay, State, Tab, TabTable};
use crate::config::{IN_APP, IN_APP_KEY, IN_APP_NAME, is_reserved_name};

/// Pane tab ids start here, far above direct ids, and stay inside JavaScript's safe integers.
pub const PANE_TAB_BASE: i64 = 10_000_000_000_000;
/// Tab ids one pane incarnation may hand out.
pub const PANE_TAB_STRIDE: i64 = 1_000_000;
pub const PANE_TAB_MAX: i64 = PANE_TAB_BASE + (u32::MAX as i64 - 1) * PANE_TAB_STRIDE + (PANE_TAB_STRIDE - 1);

/// A subagent can call just before its host announces it: how long an explicit in-app request waits for that.
pub(crate) const LATE_SESSION_WAIT: Duration = Duration::from_millis(250);
pub(crate) const IN_APP_UNAVAILABLE: &str =
    "The in-app browser is only available inside an OpenCode Desktop session that provides one. Omit browser to use an external browser.";
const REVOKED: &str = "The in-app browser session this ran in closed, so it was stopped.";

/// What every table of a pane that no longer exists looks like.
static NO_TABS: LazyLock<TabTable> = LazyLock::new(TabTable::new);

/// One incarnation of a scope's pane. Never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaneId(pub NonZeroU32);

impl std::fmt::Display for PaneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabOwner {
    Shared,
    Pane(PaneId),
}

impl TabOwner {
    pub fn of(tab: i64) -> Self {
        if (PANE_TAB_BASE..=PANE_TAB_MAX).contains(&tab) {
            let idx = ((tab - PANE_TAB_BASE) / PANE_TAB_STRIDE) as u32;
            Self::Pane(PaneId(NonZeroU32::new(idx + 1).expect("idx < u32::MAX")))
        } else {
            Self::Shared
        }
    }

    pub fn is_pane(self) -> bool {
        matches!(self, Self::Pane(_))
    }

    /// The prefix of this owner's handoff cursors.
    pub fn cursor_scope(self, instance: &str) -> String {
        match self {
            Self::Shared => instance.to_string(),
            Self::Pane(pane) => format!("{instance}-p{pane}"),
        }
    }
}

/// Who a call comes from.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Caller {
    #[default]
    Shared,
    OpenCode(SessionId),
}

impl Caller {
    pub fn session(&self) -> Option<&SessionId> {
        match self {
            Self::Shared => None,
            Self::OpenCode(session) => Some(session),
        }
    }
}

/// Finished handoffs of one owner, newest last.
#[derive(Default)]
pub struct HandoffRing {
    /// The last sequence number given out (0 = none yet).
    pub seq: u64,
    pub events: VecDeque<HandoffEvent>,
}

pub(crate) fn push_capped(events: &mut VecDeque<HandoffEvent>, event: HandoffEvent) {
    if events.len() >= HANDOFF_EVENT_CAP {
        events.pop_front();
    }
    events.push_back(event);
}

impl HandoffRing {
    fn record(&mut self, scope: &str, handoff_id: String, tab: i64, outcome: &str) -> HandoffEvent {
        let recorded_at_ms = browse_core::time::now_ms();
        self.seq += 1;
        let seq = self.seq;
        let event = HandoffEvent {
            seq,
            cursor: crate::presentation::format_handoff_cursor(scope, seq),
            event_id: format!("handoff-{scope}-{seq}"),
            handoff_id,
            tab,
            outcome: outcome.to_string(),
            recorded_at_ms,
            timestamp: browse_core::time::iso(recorded_at_ms),
        };
        push_capped(&mut self.events, event.clone());
        event
    }
}

/// The browser behind one pane, which the host's transport implements. Calls made under the relay's state lock
/// (`is_target_live`, `revoke`, `detach`) must not block or take that lock.
#[async_trait]
pub trait PaneDriver: BrowserDriver {
    /// Opens a blank tab for exactly this session.
    async fn open_for(&self, session: &SessionId, options: &TabOptions) -> DriverResult<TargetId>;
    /// Whether the host still has `target` open.
    fn is_target_live(&self, target: &TargetId) -> bool;
    /// The pane is gone for good: every later command for its tabs fails.
    fn revoke(&self);
    /// The revoked pane's tabs are forgotten here without asking the host to close them.
    fn detach(&self) {
        self.revoke();
    }
    /// Brings `target` to the front; `Unsupported` when the host can't.
    async fn focus(&self, _target: &TargetId) -> DriverResult<()> {
        Err(DriverError::Unsupported("tabs.focus"))
    }
    /// Whether a tab's real URL comes from the frame tree rather than `location.href`.
    fn url_from_frame_tree(&self) -> bool {
        false
    }
}

pub struct Pane {
    pub id: PaneId,
    pub scope: ScopeId,
    pub host_reg_id: u64,
    pub members: BTreeSet<SessionId>,
    pub entry: Arc<DriverEntry>,
    pub driver: Arc<dyn PaneDriver>,
    pub tabs: TabTable,
    pub handoffs: HandoffRing,
    next_slot: u32,
}

impl Pane {
    pub fn alloc_tab(&mut self) -> anyhow::Result<i64> {
        if i64::from(self.next_slot) >= PANE_TAB_STRIDE {
            bail!("This in-app browser session opened too many tabs. Reopen the session to open more.");
        }
        let id = PANE_TAB_BASE + i64::from(self.id.0.get() - 1) * PANE_TAB_STRIDE + i64::from(self.next_slot);
        self.next_slot += 1;
        Ok(id)
    }
}

/// The connected host that provides panes.
#[derive(Clone, Debug)]
pub struct PaneHost {
    pub reg_id: u64,
    pub prefer_in_app: bool,
    pub version: Option<String>,
}

/// Bookkeeping beside `State.panes`.
pub struct PaneRegistry {
    pub host: Option<PaneHost>,
    /// The connection behind `host`.
    pub(crate) in_app: Option<Arc<crate::in_app::InAppHost>>,
    session_to_pane: HashMap<SessionId, PaneId>,
    next_pane: u32,
    /// Swallows writes for tabs of panes that are gone.
    sink: TabTable,
    /// The last sequence number of recently revoked panes, for handoffs that finish just after.
    revoked_seqs: VecDeque<(PaneId, u64)>,
}

impl Default for PaneRegistry {
    fn default() -> Self {
        let seed = u32::from_le_bytes(browse_core::rand::random_bytes::<4>()) % 0x00FF_FFFF + 1;
        Self { host: None, in_app: None, session_to_pane: HashMap::new(), next_pane: seed, sink: TabTable::new(), revoked_seqs: VecDeque::new() }
    }
}

impl PaneRegistry {
    fn revoked_seq(&self, pane: PaneId) -> u64 {
        self.revoked_seqs.iter().find(|(id, _)| *id == pane).map_or(0, |(_, seq)| *seq)
    }

    fn note_revoked(&mut self, pane: PaneId, seq: u64) {
        if seq == 0 {
            return;
        }
        self.revoked_seqs.retain(|(id, _)| *id != pane);
        if self.revoked_seqs.len() >= HANDOFF_EVENT_CAP {
            self.revoked_seqs.pop_front();
        }
        self.revoked_seqs.push_back((pane, seq));
    }
}

/// What a change to the panes leaves to do once the state lock is released. It carries the revoked panes whole, since
/// dropping what tools kept for a tab can take that lock: drop this only outside it.
#[must_use]
#[derive(Default)]
pub struct PaneChanges {
    started: Vec<(Arc<DriverEntry>, broadcast::Receiver<BrowserEvent>)>,
    revoked: Vec<RevokedPane>,
}

/// What becomes of a revoked pane's tabs in its host.
enum Remains {
    /// They are only forgotten here.
    Forgotten,
    /// These close there, with any the relay never published.
    Closed(Vec<(Owner, TargetId)>),
}

struct RevokedPane {
    /// Its tabs' states and drivers included.
    pane: Pane,
    remains: Remains,
}

impl PaneChanges {
    pub(crate) fn merge(&mut self, mut other: Self) {
        self.started.append(&mut other.started);
        self.revoked.append(&mut other.revoked);
    }
}

fn stop_pane_calls(calls: &mut CallTracker, gone: &HashSet<PaneId>, session: Option<&SessionId>) {
    if gone.is_empty() || calls.running.is_empty() {
        return;
    }
    let hit = |tab: &i64| matches!(TabOwner::of(*tab), TabOwner::Pane(pane) if gone.contains(&pane));
    let held = |id: &u64| [calls.chosen.get(id), calls.user_waits.get(id)].into_iter().flatten().any(hit);
    let picked: Vec<u64> = calls
        .running
        .iter()
        .filter(|(id, call)| session.is_none_or(|s| call.session.as_ref() == Some(s)) && (call.opening_panes.iter().any(|p| gone.contains(p)) || call.tabs.iter().any(hit) || held(id)))
        .map(|(id, _)| *id)
        .collect();
    calls.stop_ids(&picked, REVOKED);
}

impl State {
    pub fn table_for(&self, owner: TabOwner) -> &TabTable {
        match owner {
            TabOwner::Shared => &self.tabs,
            TabOwner::Pane(pane) => self.panes.get(&pane).map_or(&NO_TABS, |pane| &pane.tabs),
        }
    }

    pub fn table_for_mut(&mut self, owner: TabOwner) -> &mut TabTable {
        match owner {
            TabOwner::Shared => &mut self.tabs,
            TabOwner::Pane(pane) => match self.panes.get_mut(&pane) {
                Some(pane) => &mut pane.tabs,
                None => {
                    self.pane_registry.sink = TabTable::new();
                    &mut self.pane_registry.sink
                }
            },
        }
    }

    pub fn table_of(&self, tab: i64) -> &TabTable {
        self.table_for(TabOwner::of(tab))
    }

    pub fn table_of_mut(&mut self, tab: i64) -> &mut TabTable {
        self.table_for_mut(TabOwner::of(tab))
    }

    pub fn all_tables(&self) -> impl Iterator<Item = &TabTable> {
        std::iter::once(&self.tabs).chain(self.panes.values().map(|pane| &pane.tabs))
    }

    pub fn ring_of(&self, tab: i64) -> &HandoffRing {
        match TabOwner::of(tab) {
            TabOwner::Shared => &self.handoffs,
            TabOwner::Pane(pane) => self.panes.get(&pane).map_or(&*NO_EVENTS, |pane| &pane.handoffs),
        }
    }

    /// The live pane `caller` belongs to now.
    pub fn pane_of(&self, caller: &Caller) -> Option<&Pane> {
        self.panes.get(self.pane_registry.session_to_pane.get(caller.session()?)?)
    }

    pub fn may_name(&self, caller: &Caller, tab: i64) -> bool {
        match TabOwner::of(tab) {
            TabOwner::Shared => true,
            TabOwner::Pane(pane) => self.pane_of(caller).is_some_and(|own| own.id == pane),
        }
    }

    /// The tables `caller` sees: the shared one and its own pane's.
    pub fn visible_tables(&self, caller: &Caller) -> impl Iterator<Item = &TabTable> {
        std::iter::once(&self.tabs).chain(self.pane_of(caller).map(|pane| &pane.tabs))
    }

    pub(crate) fn record_handoff(&mut self, instance: &str, handoff_id: String, tab: i64, outcome: &str) -> HandoffEvent {
        let owner = TabOwner::of(tab);
        let scope = owner.cursor_scope(instance);
        let TabOwner::Pane(pane) = owner else {
            return self.handoffs.record(&scope, handoff_id, tab, outcome);
        };
        let event = match self.panes.get_mut(&pane) {
            Some(live) => live.handoffs.record(&scope, handoff_id, tab, outcome),
            None => {
                // Finished while its pane was revoked; sequence numbers keep growing.
                let mut ring = HandoffRing { seq: self.pane_registry.revoked_seq(pane), events: VecDeque::new() };
                let event = ring.record(&scope, handoff_id, tab, outcome);
                self.pane_registry.note_revoked(pane, ring.seq);
                event
            }
        };
        push_capped(&mut self.pane_handoff_index, event.clone());
        event
    }

    /// The retained pane handoff event with this id. The id is a 128-bit capability, compared in constant time.
    pub(crate) fn pane_handoff_event(&self, handoff_id: &str) -> Option<(PaneId, HandoffEvent)> {
        // A live ring only holds more once the index has evicted some of its events.
        let full = self.pane_handoff_index.len() >= HANDOFF_EVENT_CAP;
        let live = self.panes.values().filter(|_| full).flat_map(|pane| pane.handoffs.events.iter());
        let mut found = None;
        for event in self.pane_handoff_index.iter().rev().chain(live) {
            if crate::secrets::secrets_equal(&event.handoff_id, Some(handoff_id)) && found.is_none() {
                found = Some(event);
            }
        }
        let found = found?;
        match TabOwner::of(found.tab) {
            TabOwner::Pane(pane) => Some((pane, found.clone())),
            TabOwner::Shared => None,
        }
    }

    /// Makes `host` the provider of panes, replacing any earlier one and revoking its panes.
    pub fn install_pane_host(&mut self, instance: &str, host: PaneHost) -> PaneChanges {
        let changes = self.remove_pane_host(instance);
        self.pane_registry.host = Some(host);
        changes
    }

    fn remove_pane_host(&mut self, instance: &str) -> PaneChanges {
        let Some(host) = self.pane_registry.host.take() else { return PaneChanges::default() };
        let ids = self.panes.values().filter(|pane| pane.host_reg_id == host.reg_id).map(|pane| pane.id).collect();
        self.retire_panes(instance, &ids, false)
    }

    /// The host registered as `reg_id` went away; its panes go with it. Nothing happens for an older host.
    pub fn drop_pane_host(&mut self, instance: &str, reg_id: u64) -> PaneChanges {
        if self.pane_registry.host.as_ref().is_none_or(|host| host.reg_id != reg_id) {
            return PaneChanges::default();
        }
        self.remove_pane_host(instance)
    }

    /// Applies the host's full map of sessions to scopes. `make` builds the driver for each new scope.
    pub fn sync_panes(
        &mut self,
        instance: &str,
        port: u16,
        reg_id: u64,
        prefer_in_app: bool,
        sessions: &HashMap<SessionId, ScopeId>,
        mut make: impl FnMut(PaneId, &ScopeId) -> Arc<dyn PaneDriver>,
    ) -> PaneChanges {
        let Some(host) = self.pane_registry.host.as_mut().filter(|host| host.reg_id == reg_id) else { return PaneChanges::default() };
        host.prefer_in_app = prefer_in_app;
        let version = host.version.clone();
        let mut wanted: HashMap<&ScopeId, BTreeSet<SessionId>> = HashMap::new();
        for (session, scope) in sessions {
            wanted.entry(scope).or_default().insert(session.clone());
        }
        let (mut gone, mut joined) = (HashSet::new(), Vec::new());
        for pane in self.panes.values_mut() {
            let Some(members) = wanted.remove(&pane.scope) else {
                gone.insert(pane.id);
                continue;
            };
            if pane.members == members {
                continue;
            }
            let here = HashSet::from([pane.id]);
            for left in pane.members.difference(&members) {
                stop_pane_calls(&mut self.calls, &here, Some(left));
                self.pane_registry.session_to_pane.remove(left);
            }
            joined.extend(members.difference(&pane.members).map(|session| (session.clone(), pane.id)));
            pane.members = members;
        }
        let mut changes = self.retire_panes(instance, &gone, true);
        for (scope, members) in wanted {
            let Some(id) = NonZeroU32::new(self.pane_registry.next_pane).map(PaneId) else { break };
            // After u32::MAX no pane is made again, so an id is never reused.
            self.pane_registry.next_pane = id.0.get().checked_add(1).unwrap_or(0);
            let driver = make(id, scope);
            let events = driver.events();
            let mut entry = DriverEntry::new(
                format!("{IN_APP_KEY}:{id}"),
                IN_APP.into(),
                IN_APP_NAME.into(),
                version.clone(),
                Some(format!("ws://127.0.0.1:{port}/in-app")),
                true,
                driver.clone(),
            );
            entry.owner = TabOwner::Pane(id);
            entry.protocol = "cdp-in-app".into();
            entry.transport = "in-app".into();
            let entry = Arc::new(entry);
            changes.started.push((entry.clone(), events));
            joined.extend(members.iter().map(|session| (session.clone(), id)));
            let pane = Pane {
                id,
                scope: scope.clone(),
                host_reg_id: reg_id,
                members,
                entry,
                driver,
                tabs: TabTable::new(),
                handoffs: HandoffRing::default(),
                next_slot: 0,
            };
            self.panes.insert(id, pane);
        }
        // Only now, once every session that moved has left its old pane.
        self.pane_registry.session_to_pane.extend(joined);
        changes
    }

    fn retire_panes(&mut self, instance: &str, ids: &HashSet<PaneId>, close_remote: bool) -> PaneChanges {
        let mut revoked = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(pane) = self.panes.remove(id) else { continue };
            revoked.push(self.take_pane(instance, pane, close_remote));
        }
        // By what was removed: `ids` may name a pane revoked before.
        let index = &mut self.pane_registry.session_to_pane;
        if self.panes.is_empty() {
            index.clear();
        } else {
            for RevokedPane { pane, .. } in &revoked {
                for member in &pane.members {
                    if index.get(member) == Some(&pane.id) {
                        index.remove(member);
                    }
                }
            }
        }
        stop_pane_calls(&mut self.calls, ids, None);
        PaneChanges { started: Vec::new(), revoked }
    }

    /// Ends a pane already out of `panes`. Its tabs stay in its table, which goes with the result.
    fn take_pane(&mut self, instance: &str, mut pane: Pane, close_remote: bool) -> RevokedPane {
        pane.entry.disconnect();
        if close_remote {
            pane.driver.revoke();
        } else {
            pane.driver.detach();
        }
        let mut close = Vec::new();
        for tab in pane.tabs.values() {
            if let Some(observer) = tab.direct().and_then(|direct| direct.observer.as_ref()) {
                observer.abort();
            }
            if close_remote {
                close.push((tab.owner, TargetId::from(tab.target_id())));
            }
        }
        let waiting: Vec<i64> = pane.tabs.handoffs().map(|handoff| handoff.tab).collect();
        let scope = TabOwner::Pane(pane.id).cursor_scope(instance);
        for tab in waiting {
            let Some(mut handoff) = pane.tabs.take_handoff(tab) else { continue };
            if handoff.terminal.set("closed").is_ok() {
                push_capped(&mut self.pane_handoff_index, pane.handoffs.record(&scope, handoff.id, tab, "closed"));
            }
            if let Some(done) = handoff.done.take() {
                let _ = done.send("closed");
            }
        }
        self.pane_registry.note_revoked(pane.id, pane.handoffs.seq);
        RevokedPane { pane, remains: if close_remote { Remains::Closed(close) } else { Remains::Forgotten } }
    }

    /// Driver entry of `caller`'s live pane.
    pub fn pane_entry(&self, caller: &Caller) -> Option<Arc<DriverEntry>> {
        self.pane_of(caller).map(|pane| pane.entry.clone())
    }

    /// A new id for a tab `entry` drives, opened for `session` if that one still belongs to its pane.
    pub(crate) fn alloc_tab_for(&mut self, entry: &DriverEntry, target: &TargetId, session: Option<&SessionId>) -> anyhow::Result<i64> {
        match entry.owner {
            TabOwner::Shared => Ok(self.alloc_direct_tab_id(&entry.key)),
            TabOwner::Pane(pane) => {
                let pane = self.panes.get_mut(&pane).filter(|_| entry.connected()).ok_or_else(|| anyhow!("Browser '{}' disconnected.", entry.id))?;
                if session.is_some_and(|session| !pane.members.contains(session)) {
                    bail!(IN_APP_UNAVAILABLE);
                }
                if !pane.driver.is_target_live(target) {
                    return Err(DriverError::Closed(browse_core::CloseReason::Closed).into());
                }
                pane.alloc_tab()
            }
        }
    }

    /// Gives known browsers whose saved id is now reserved another one.
    pub(crate) fn remap_reserved_ids(known: &mut std::collections::BTreeMap<String, KnownBrowser>) {
        let mut taken: HashSet<String> = known.values().map(|k| k.id.clone()).collect();
        taken.insert(IN_APP.into());
        for browser in known.values_mut().filter(|k| is_reserved_name(&k.id)) {
            let mut base = browser.id.trim().to_ascii_lowercase();
            // A suffix doesn't free an id that is reserved by its prefix.
            if is_reserved_name(&format!("{base}-2")) {
                base = IN_APP.into();
            }
            let (mut n, mut id) = (2, format!("{base}-2"));
            while is_reserved_name(&id) || taken.contains(&id) {
                n += 1;
                id = format!("{base}-{n}");
            }
            taken.insert(id.clone());
            browser.id = id;
        }
    }
}

static NO_EVENTS: LazyLock<HandoffRing> = LazyLock::new(HandoffRing::default);

impl Relay {
    /// Finishes what a change to the panes began under the state lock.
    pub fn apply_pane_changes(self: &Arc<Self>, changes: PaneChanges) {
        for (entry, events) in changes.started {
            if entry.connected() {
                self.follow_driver(&entry, events);
                if !entry.connected() {
                    entry.disconnect();
                }
            }
        }
        self.handoff_events_notify.notify_waiters();
        self.sessions_notify.notify_waiters();
        self.browsers_changed();
        for RevokedPane { pane, remains } in changes.revoked {
            let driver = pane.driver.clone();
            drop(pane);
            let Remains::Closed(close) = remains else { continue };
            let Ok(runtime) = tokio::runtime::Handle::try_current() else { continue };
            runtime.spawn(async move {
                let closes = close.iter().map(|(owner, target)| async {
                    let _ = match owner {
                        Owner::Relay => driver.close(target).await,
                        Owner::User => driver.release(target).await,
                    };
                });
                let _ = tokio::time::timeout(Duration::from_secs(10), futures_util::future::join_all(closes)).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), driver.shutdown()).await;
            });
        }
    }

    /// Ends one pane for good. With `close_remote` its tabs close in the host too.
    pub fn revoke_pane(self: &Arc<Self>, pane: PaneId, close_remote: bool) {
        let changes = self.st().retire_panes(&self.instance_id, &HashSet::from([pane]), close_remote);
        self.apply_pane_changes(changes);
    }

    /// Runs a pane change for the host under the state lock, then finishes it.
    pub fn change_panes(self: &Arc<Self>, change: impl FnOnce(&mut State) -> PaneChanges) {
        let changes = change(&mut self.st());
        self.apply_pane_changes(changes);
    }

    /// Whether new tabs without a `browser` open in-app: the host prefers it, or no external browser is connected,
    /// paired, recorded or preferred.
    pub(crate) fn pane_is_default(&self, st: &State, external_known: bool) -> bool {
        st.pane_registry.host.as_ref().is_some_and(|host| {
            host.prefer_in_app
                || !(external_known
                    || st.preferred_browser.is_some()
                    || !st.links.is_empty()
                    || !st.drivers.is_empty()
                    || !st.connecting.is_empty()
                    || !st.known.is_empty()
                    || std::env::var_os("OPENCODE_BROWSER_BIDI_URL").is_some_and(|url| !url.is_empty()))
        })
    }

    /// What `pane_is_default` needs from disk, read outside the state lock.
    pub(crate) fn external_known(&self) -> bool {
        let st = self.st();
        if st.pane_registry.host.as_ref().is_none_or(|host| host.prefer_in_app) {
            return false;
        }
        drop(st);
        !crate::pairing::read_browser_pairings(&self.paths).is_empty() || !crate::firefox::read_recorded(&self.paths).is_empty()
    }

    /// `pane_is_default` for a caller with a live pane.
    pub(crate) fn pane_default_for(&self, caller: &Caller) -> bool {
        if self.st().pane_of(caller).is_none() {
            return false;
        }
        let known = self.external_known();
        self.pane_is_default(&self.st(), known)
    }

    /// Whether `caller` is a session that a connected host hasn't announced.
    pub(crate) fn may_be_late(&self, caller: &Caller) -> bool {
        let st = self.st();
        caller.session().is_some() && st.pane_registry.host.is_some() && st.pane_of(caller).is_none()
    }

    /// Waits until `deadline` for the host to announce `caller`, which may have called just before.
    pub(crate) async fn await_pane(&self, caller: &Caller, deadline: tokio::time::Instant) {
        let wait = async {
            loop {
                let changed = self.sessions_notify.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if !self.may_be_late(caller) {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout_at(deadline, wait).await;
    }

    /// Opens a blank tab in the pane `entry` drives, for exactly `session` while it still belongs there.
    pub(crate) async fn open_in_pane(&self, entry: &DriverEntry, options: &TabOptions, session: Option<&SessionId>) -> anyhow::Result<TargetId> {
        let TabOwner::Pane(id) = entry.owner else { bail!("Browser '{}' disconnected.", entry.id) };
        let (driver, session) = {
            let st = self.st();
            let pane = st.panes.get(&id).ok_or_else(|| anyhow!("Browser '{}' disconnected.", entry.id))?;
            // Without a caller: the scope's root session, else its first live member.
            let chosen = match session {
                Some(session) => pane.members.get(session),
                None => pane.members.iter().find(|m| m.as_str() == pane.scope.as_str()).or(pane.members.first()),
            };
            (pane.driver.clone(), chosen.cloned().ok_or_else(|| anyhow!("{IN_APP_UNAVAILABLE}"))?)
        };
        driver.open_for(&session, options).await.map_err(|error| anyhow!("Couldn't open a tab in {}: {error}", entry.name))
    }

    /// Relay shutdown: every pane's tabs close, briefly.
    pub(crate) async fn shutdown_panes(self: &Arc<Self>, limit: Duration) {
        let panes: Vec<(Arc<DriverEntry>, Vec<i64>)> =
            self.st().panes.values().map(|pane| (pane.entry.clone(), pane.tabs.values().map(Tab::id).collect())).collect();
        let each = panes.iter().map(|(entry, tabs)| async move {
            entry.disconnect();
            let _ = tokio::time::timeout(limit, futures_util::future::join_all(tabs.iter().map(|tab| self.close_or_release_why(*tab, "driver-disconnected")))).await;
            let _ = tokio::time::timeout(limit, entry.driver.shutdown()).await;
            self.driver_gone(entry, "driver-disconnected");
        });
        futures_util::future::join_all(each).await;
        self.st().pane_registry.host = None;
        crate::in_app::shutdown(self, limit).await;
    }
}

/// Marks the running call as opening a tab in a pane, so revoking the pane stops it. Each open of a call counts on
/// its own: several can run at once inside one `execute`.
pub(crate) struct OpeningInPane<'a> {
    marked: Option<(&'a Relay, u64, PaneId)>,
}

impl<'a> OpeningInPane<'a> {
    pub(crate) fn begin(relay: &'a Relay, owner: TabOwner) -> Self {
        let (TabOwner::Pane(pane), Ok(id)) = (owner, crate::serve::CALL.try_with(|id| *id)) else { return Self { marked: None } };
        let marked = relay.st().calls.running.get_mut(&id).map(|call| {
            call.opening_panes.push(pane);
            (relay, id, pane)
        });
        Self { marked }
    }
}

impl Drop for OpeningInPane<'_> {
    fn drop(&mut self) {
        if let Some((relay, id, pane)) = self.marked
            && let Some(call) = relay.st().calls.running.get_mut(&id)
            && let Some(at) = call.opening_panes.iter().position(|p| *p == pane)
        {
            call.opening_panes.swap_remove(at);
        }
    }
}
