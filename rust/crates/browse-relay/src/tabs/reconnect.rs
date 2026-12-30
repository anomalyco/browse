//! Link disconnect, reconnect inventory reconciliation, and detached-tab handoff for extension links.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::WireError;
use serde_json::json;
use tokio::sync::oneshot;

use crate::link::{CloseCause, Link, RpcError};
use crate::protocol::CAPABILITY_TAB_RELEASE;
use crate::relay::{DIRECT_TAB_BASE, Handoff, KnownOwner, Owner, Relay, State, Tab};
use crate::rlog;

use super::{Attach, DebuggerFailure, PriorTab, Release, classify_reattach_failure, remove_tab_locked, stale_already_attached};

/// How long a reconnecting browser's announced tabs may take before it counts as connected anyway.
const INVENTORY_GRACE: Duration = Duration::from_millis(1500);
/// How long a waiting handoff stays alive on an `Away` tab before closing so a vanished browser or unrecovered
/// transient reconnect failure cannot strand the waiter for the full handoff timeout. Covers one 30 s MV3 reconnect
/// alarm (`extensionReconnectAlarmPeriodMs`) plus margin.
pub(crate) const AWAY_HANDOFF_TTL: Duration = Duration::from_secs(35);

pub(crate) type DetachedTab = (Tab, Option<oneshot::Sender<&'static str>>);

/// Best-effort `debugger.detach` when `setup_tab` attached a tab itself and fails (or is dropped) before publishing it,
/// so a hung tab whose `Page.enable` times out does not stay attached as a zombie in the extension.
pub(super) struct DetachGuard<'a> {
    relay: &'a Relay,
    link: &'a Arc<Link>,
    tab: i64,
    local: i64,
    take_back_gen: u64,
    armed: bool,
}

impl<'a> DetachGuard<'a> {
    pub(super) fn new(relay: &'a Relay, link: &'a Arc<Link>, tab: i64, local: i64, take_back_gen: u64, armed: bool) -> Self {
        Self { relay, link, tab, local, take_back_gen, armed }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DetachGuard<'_> {
    fn drop(&mut self) {
        if !self.armed || std::thread::panicking() || !self.link.accepts_commands() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Validate link, local mapping, publication, and take-back generation and enqueue under one `State` lock
        // (lock order: `Relay::state` -> `Link::pending`) so a newly published or re-lent tab cannot be detached.
        let call = {
            let st = self.relay.st();
            if !st.is_current_link(self.link)
                || st.local_tab_for(self.link, self.tab) != Some(self.local)
                || st.tabs.contains_key(&self.tab)
            {
                return;
            }
            let (revoked, current_gen) = self.link.take_back_state(self.tab);
            let params = if revoked {
                json!({ "tabId": self.local, "takenBack": true })
            } else if current_gen != self.take_back_gen || !self.link.supports(CAPABILITY_TAB_RELEASE) {
                // Without `tab-release`, a plain `debugger.detach` means "finished" and closes tracked agent tabs.
                return;
            } else {
                // Release instead of finishing so a transient timeout keeps tracked agent tabs open for recovery.
                json!({ "tabId": self.local, "release": true })
            };
            let Ok(call) = self.link.enqueue("debugger.detach", params, None) else {
                return;
            };
            call
        };
        handle.spawn(async move {
            let _ = call.wait().await;
        });
    }
}

/// A pending reconnect or inventory attach was cancelled because its tab was closed or lost retained ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconnectCancelled(pub i64);

impl std::fmt::Display for ReconnectCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tab {} was closed while reconnecting", self.0)
    }
}

impl std::error::Error for ReconnectCancelled {}

/// Why a reconnect or inventory tab must not be published under the publication lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishBlock {
    TakenBack { detach: bool },
    Tombstoned,
    OwnershipLost { detach: bool },
}

impl PublishBlock {
    pub(super) fn apply(self, relay: &Relay, link: &Arc<Link>, tab: i64, local: i64) -> ReconnectCancelled {
        match self {
            Self::TakenBack { detach } => {
                if detach {
                    relay.ext_best_effort_on(link, tab, local, "debugger.detach", json!({ "takenBack": true }));
                }
            }
            Self::Tombstoned => {
                rlog!("extension.inventory.orphan", tabId = tab, reason = "closed while its browser was away");
                relay.ext_best_effort_on(link, tab, local, "tabs.remove", json!({}));
            }
            Self::OwnershipLost { detach: true } => {
                relay.ext_best_effort_on(link, tab, local, "debugger.detach", json!({}));
            }
            Self::OwnershipLost { detach: false } => {}
        }
        ReconnectCancelled(tab)
    }
}

/// Resolved intent for a `toolbar.clicked` event, decided in wire order before spawning async work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolbarIntent {
    /// Direct `Relay::toolbar_clicked` call without a link.
    Toggle,
    /// Bare click on an active tab waiting on a handoff; never lends or takes the tab back.
    ContinueHandoff,
    /// Idempotent lend fenced to `generation`; never toggles an active tab off.
    Lend { generation: u64 },
    /// Idempotent take-back fenced to `generation`; never lends and never continues a handoff.
    Release { detach: bool, generation: u64 },
}

/// Snapshot of the link, take-back generation, and attachment epoch a reattach attempt started against.
#[derive(Clone, Copy)]
pub(super) struct ReattachFence<'a> {
    pub(super) link: Option<&'a Arc<Link>>,
    pub(super) take_back_gen: Option<u64>,
    pub(super) epoch: u64,
}

impl ReattachFence<'_> {
    /// True when the link was replaced, the tab was taken back or entered a newer generation, or a newer
    /// attachment replaced `epoch`.
    pub(super) fn is_stale(self, st: &State, tab: i64) -> bool {
        self.link.is_some_and(|l| !st.is_current_link(l) || self.take_back_gen.is_some_and(|g| l.take_back_state(tab) != (false, g)))
            || st.tabs.get(&tab).is_some_and(|entry| entry.attachment_epoch != self.epoch)
    }
}

/// True when a lost-tab reconnect no longer has retained ownership and is not waiting on a tombstone close.
pub(super) fn reconnect_gone(st: &State, link_key: &str, tab: i64, target_id: &str) -> bool {
    !st.tabs.reconnect_owner(link_key, target_id).is_some_and(|k| k.tab == tab)
        && !st.tabs.is_tombstoned(link_key, target_id)
}

/// Which reconnect/inventory ownership rule [`check_reconnect_publish`] enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconnectCheck {
    Inventory { reclaimed: bool },
    Reconnect,
}

/// Rechecks take-back generation, tombstones, and retained ownership under the publication lock before publishing.
pub(super) fn check_reconnect_publish(
    st: &State,
    link: &Link,
    tab: i64,
    target_id: &str,
    check: Option<ReconnectCheck>,
    already_attached: bool,
    take_back_gen: u64,
) -> Option<PublishBlock> {
    let (revoked, current_gen) = link.take_back_state(tab);
    if revoked || current_gen != take_back_gen {
        return Some(PublishBlock::TakenBack { detach: revoked });
    }
    let link_key = link.key.as_str();
    let detach = || !already_attached && !st.tabs.contains_key(&tab);
    if st.tabs.is_tombstoned(link_key, target_id) {
        return Some(if check.is_some() { PublishBlock::Tombstoned } else { PublishBlock::OwnershipLost { detach: detach() } });
    }
    match check? {
        ReconnectCheck::Reconnect if !st.tabs.reconnect_owner(link_key, target_id).is_some_and(|k| k.tab == tab) => {
            Some(PublishBlock::OwnershipLost { detach: detach() })
        }
        ReconnectCheck::Inventory { reclaimed: true }
            if st.tabs.reconnect_owner(link_key, target_id).is_none() && st.tabs.restorable(link_key, target_id).is_none() =>
        {
            Some(PublishBlock::OwnershipLost { detach: detach() })
        }
        ReconnectCheck::Reconnect | ReconnectCheck::Inventory { .. } => None,
    }
}

/// Whether a reconnect or inventory setup error is transient so retained ownership should be kept.
pub(super) fn is_transient_reconnect_error(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<RpcError>() {
        Some(RpcError::NotConnected(_) | RpcError::Timeout { .. }) => true,
        Some(RpcError::Closed { cause, .. }) => *cause == CloseCause::Disconnected,
        Some(RpcError::Wire { kind, .. }) => matches!(
            kind,
            WireError::ProtectedUi { .. }
                | WireError::Detached { .. }
                | WireError::NotAttached
                | WireError::AlreadyAttached { .. }
                | WireError::ForeignDebugger
                | WireError::Timeout { .. }
                | WireError::Disconnected
                | WireError::Overloaded
        ),
        None => false,
    }
}

/// Removes `link` from `st.links`, snapshots non-closing tabs for reclaim, and detaches its tab state under the
/// same lock so replacement cannot expose stale tabs; returns `None` if already gone.
pub(crate) fn detach_link_locked(st: &mut crate::relay::State, link: &Arc<Link>) -> Option<Vec<DetachedTab>> {
    let before = st.links.len();
    st.links.retain(|l| !Arc::ptr_eq(l, link));
    if st.links.len() == before { return None; }
    st.last_disconnected.insert(link.key.clone(), Instant::now());
    let ids: Vec<i64> = st.tabs.values().filter(|t| t.link_key() == link.key && !t.is_direct()).map(Tab::id).collect();
    let why = lost_reason("extension-disconnected");
    Some(ids.into_iter().filter_map(|id| {
        let removed = st.tabs.detach_to_away(id, why)?;
        let done = removed.handoff.and_then(|mut handoff| handoff.done.take());
        Some((removed.tab, done))
    }).collect())
}

impl Relay {
    /// The extension re-announced an attached tab (after pairing): set it up, restoring who owned it.
    pub fn queue_inventory(self: &Arc<Self>, link: &Arc<Link>, tab: i64, agent: bool) {
        link.announced.lock().unwrap().insert(tab);
        if agent {
            link.announced_agent.lock().unwrap().insert(tab);
        }
        link.inventory_transient.lock().unwrap().remove(&tab);
        link.inventory_pending.lock().unwrap().insert(tab);
        let take_back_gen = link.take_back_state(tab).1;
        let relay = self.clone();
        let owner = link.clone();
        let handle = tokio::spawn(async move {
            let link = owner;
            let attach = Attach::inventory(tab, agent).with_take_back_gen(take_back_gen);
            for attempt in 0..3 {
                match relay.setup_tab_on(&link, attach.clone()).await {
                    Ok(_) => break,
                    Err(error) if error.is::<ReconnectCancelled>() || link.take_back_state(tab) != (false, take_back_gen) => {
                        let (revoked, current_gen) = link.take_back_state(tab);
                        if revoked || current_gen == take_back_gen {
                            link.announced.lock().unwrap().remove(&tab);
                            link.announced_agent.lock().unwrap().remove(&tab);
                            if link.is_ready() {
                                let mut st = relay.st();
                                if st.is_current_link(&link) && !st.tabs.contains_key(&tab) {
                                    st.release_seeded_tab(tab);
                                }
                            }
                        }
                        break;
                    }
                    Err(error)
                        if attempt == 2
                            || matches!(
                                error.downcast_ref::<RpcError>(),
                                Some(RpcError::Timeout { .. } | RpcError::Wire { kind: WireError::Timeout { .. }, .. })
                            ) =>
                    {
                        rlog!("extension.inventory.failed", tabId = tab, error = error.to_string());
                        let transient = is_transient_reconnect_error(&error);
                        // Coordinate with `link_ready` under `st` so a transient failure before `mark_ready` is
                        // recorded in `inventory_transient` rather than losing its reconnect owner on reconciliation.
                        let detach_local = {
                            let mut st = relay.st();
                            link.inventory_pending.lock().unwrap().remove(&tab);
                            if link.take_back_state(tab) != (false, take_back_gen) {
                                None
                            } else if !link.is_ready() {
                                if transient || !link.accepts_commands() {
                                    link.inventory_transient.lock().unwrap().insert(tab);
                                }
                                None
                            } else if st.is_current_link(&link) && !st.tabs.contains_key(&tab) {
                                if !transient && link.accepts_commands() {
                                    st.tabs.retain_reconnect(|_, known| !(known.browser == link.key && known.tab == tab));
                                }
                                let local = st.local_tab_for(&link, tab);
                                if !st.tabs.has_reconnect_owner(tab) {
                                    st.release_seeded_tab(tab);
                                }
                                local
                            } else {
                                None
                            }
                        };
                        if let Some(local) = detach_local {
                            relay.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({}));
                        }
                        break;
                    }
                    Err(_) => {
                        if !relay.st().is_current_link(&link) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                    }
                }
            }
            link.inventory_pending.lock().unwrap().remove(&tab);
            relay.browsers_changed();
        });
        link.inventory.lock().unwrap().push(handle);
    }

    /// The extension finished announcing its tabs: reconcile, then the browser counts as connected.
    pub async fn link_ready(self: &Arc<Self>, link: Arc<Link>) {
        // A tab that is slow to set up (a frozen page) finishes on its own: it doesn't hold the browser back.
        let handles: Vec<_> = std::mem::take(&mut *link.inventory.lock().unwrap());
        let deadline = tokio::time::Instant::now() + INVENTORY_GRACE;
        for handle in handles {
            let _ = tokio::time::timeout_at(deadline, handle).await;
        }
        let release_orphaned = link.supports(CAPABILITY_TAB_RELEASE);
        let (slow_tabs, failed, orphaned, detached, lost, own, has_update_notice) = {
            let mut st = self.st();
            if !st.is_current_link(&link) {
                return;
            }
            let still_pending: HashSet<i64> = link.inventory_pending.lock().unwrap().clone();
            let announced: HashSet<i64> = link.announced.lock().unwrap().clone();
            // A toolbar click sent right after `ready` can be lending its tab already. That lend publishes the tab or
            // detaches it itself, so it isn't failed inventory.
            let lending: HashSet<i64> = announced.iter().copied().filter(|&tab| link.has_pending_lend(tab)).collect();
            let agent: HashSet<i64> = std::mem::take(&mut *link.announced_agent.lock().unwrap());
            let transient_failed: HashSet<i64> = link.inventory_transient.lock().unwrap().clone();
            let slow_tabs: Vec<i64> = still_pending.iter().copied().collect();
            let failed: Vec<(i64, Option<i64>)> = announced
                .iter()
                .copied()
                .filter(|id| !st.tabs.contains_key(id) && !still_pending.contains(id) && !lending.contains(id))
                .map(|tab| (tab, st.local_tab_for(&link, tab)))
                .collect();
            let missing: Vec<i64> = st
                .tabs
                .values()
                .filter(|t| t.link_key() == link.key && !t.is_direct() && !announced.contains(&t.id()))
                .map(Tab::id)
                .collect();
            let orphaned: Vec<(i64, Option<i64>)> = st
                .tabs
                .values()
                .filter(|t| t.link_key() == link.key && !t.is_direct() && agent.contains(&t.id()) && t.owner == Owner::User)
                .map(|t| (t.id(), st.local_tab_for(&link, t.id())))
                .collect();
            let mut detached = Vec::new();
            for tab in missing {
                let (removed, done) = remove_tab_locked(&mut st, tab, "inventory-missing");
                detached.push((tab, "inventory-missing", removed, done));
            }
            let orphan_reason = if release_orphaned { "released" } else { "orphaned" };
            for &(tab, _) in &orphaned {
                let (removed, done) = remove_tab_locked(&mut st, tab, orphan_reason);
                detached.push((tab, orphan_reason, removed, done));
            }
            let own: Vec<i64> = st.tabs.values().filter(|t| t.link_key() == link.key && !t.is_direct()).map(Tab::id).collect();
            let already_ready = link.is_ready();
            let lost: Vec<(String, KnownOwner, u64)> = st
                .tabs
                .reconnect_owners()
                .filter_map(|(target, known)| {
                    if known.browser != link.key
                        || announced.contains(&known.tab)
                        || st.owner_key(known.tab) != Some(link.key.as_str())
                    {
                        return None;
                    }
                    let (revoked, generation) = link.take_back_state(known.tab);
                    (!revoked).then(|| (target.to_string(), known.clone(), generation))
                })
                .collect();
            let keep_targets: HashSet<&str> = lost.iter().map(|(target, _, _)| target.as_str()).collect();
            if still_pending.is_empty() {
                st.tabs.clear_tombstones_for(&link.key);
            }
            // Keep lost, still-pending, and transiently failed entries until setup_tab_on publishes them or fails
            // definitively on this link, so a rapid replacement can still recover their ownership.
            st.tabs.retain_reconnect(|target, known| {
                known.browser != link.key
                    || keep_targets.contains(target)
                    || still_pending.contains(&known.tab)
                    || transient_failed.contains(&known.tab)
            });
            let mut keep_tabs = still_pending;
            keep_tabs.extend(lost.iter().map(|(_, known, _)| known.tab));
            keep_tabs.extend(transient_failed);
            // Registry tabs this browser didn't announce again are gone (the browser restarted since).
            st.drop_unrestored(&link.key, &keep_tabs, &lending);
            st.last_connected = Some(Instant::now());
            let has_update_notice = st.update_notice.is_some();
            let lost = if already_ready { Vec::new() } else { lost };
            if !lost.is_empty() {
                let mut pending = link.inventory_pending.lock().unwrap();
                for (_, known, _) in &lost {
                    pending.insert(known.tab);
                }
            }
            link.mark_ready();
            (slow_tabs, failed, orphaned, detached, lost, own, has_update_notice)
        };
        if !slow_tabs.is_empty() {
            rlog!("extension.inventory.slow", tabs = slow_tabs.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        }
        for (tab, reason, removed, handoff_done) in detached {
            if let Some(done) = handoff_done { let _ = done.send("closed"); }
            if let Some(removed) = removed {
                rlog!("target.detached", tabId = tab, reason = reason, owner = removed.owner.name());
            }
        }
        for (tab, local) in failed {
            rlog!("extension.inventory.dropped", tabId = tab);
            if let Some(local) = local {
                self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({}));
            }
        }
        for (tab, local) in orphaned {
            if release_orphaned {
                rlog!("extension.inventory.released", tabId = tab, reason = "agent tab browse has no record of");
                if let Some(local) = local {
                    self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({ "release": true }));
                    self.ext_best_effort_on(&link, tab, local, "pageStatus.clear", json!({}));
                    self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": false }));
                }
            } else if let Some(local) = local {
                self.ext_best_effort_on(&link, tab, local, "tabs.remove", json!({}));
            }
        }
        // Tabs the browser didn't announce again (its debugger went with the connection): attach them again, as
        // they were.
        for (target, known, take_back_gen) in lost {
            let relay = self.clone();
            let link = link.clone();
            tokio::spawn(async move {
                let tab = known.tab;
                // This is the tab as it was, not a new one: a keepOpen warning already reached the agent.
                let attach = Attach::reconnect(tab, PriorTab::from_known(known), target.clone()).with_take_back_gen(take_back_gen);
                for attempt in 0..3u64 {
                    match relay.setup_tab_on(&link, attach.clone()).await {
                        // setup_tab_on removes target from reconnect_owners under its publish lock.
                        Ok(_) => {
                            rlog!("extension.reconnect.reattached", tabId = tab);
                            break;
                        }
                        Err(error) => {
                            let transient = is_transient_reconnect_error(&error);
                            let retry = transient && attempt < 2 && {
                                let st = relay.st();
                                st.is_current_link(&link)
                                    && link.accepts_commands()
                                    && link.take_back_state(tab) == (false, take_back_gen)
                                    && st.tabs.reconnect_owner(&link.key, &target).is_some_and(|k| k.tab == tab)
                                    && st.tabs.has_handoff(tab)
                            };
                            if retry {
                                tokio::time::sleep(Duration::from_millis(250 * (attempt + 1))).await;
                                continue;
                            }
                            let dropped = !transient && {
                                let mut st = relay.st();
                                st.is_current_link(&link)
                                    && link.accepts_commands()
                                    && st.tabs.reconnect_owner(&link.key, &target).is_some_and(|k| k.tab == tab)
                                    && st.tabs.remove_reconnect(&link.key, &target).is_some()
                            };
                            if dropped {
                                relay.schedule_persist();
                            }
                            rlog!("extension.reconnect.lost", tabId = tab, target = target, error = error.to_string());
                            break;
                        }
                    }
                }
                link.inventory_pending.lock().unwrap().remove(&tab);
                relay.browsers_changed();
            });
        }
        self.send_relay_settings(Some(&link));
        if self.st().is_current_link(&link) {
            if has_update_notice {
                self.send_update_notice(&link);
            }
            for tab in own {
                self.refresh_presentation(tab, true);
            }
        }
        self.schedule_persist();
        rlog!("browsers", connected = self.st().links.iter().map(|l| l.id.clone()).collect::<Vec<_>>().join(", "));
        self.browsers_changed();
    }

    /// Resolves a `toolbar.clicked` event in wire order, synchronously blocking any in-flight inventory or reconnect
    /// setup from resurrecting a tab the user took back.
    pub(crate) fn prepare_toolbar_click(
        self: &Arc<Self>,
        link: &Arc<Link>,
        tab: i64,
        lending: Option<bool>,
    ) -> Option<ToolbarIntent> {
        let (intent, persist) = {
            let mut st = self.st();
            if !st.is_current_link(link) {
                return None;
            }
            let active = st.tabs.contains_key(&tab);
            let handoff = active && st.tabs.has_handoff(tab);
            let pending_inventory = link.inventory_pending.lock().unwrap().contains(&tab)
                || link.inventory_transient.lock().unwrap().contains(&tab);
            let pending_lend = link.has_pending_lend(tab);
            if lending.is_none() && handoff {
                link.announced.lock().unwrap().insert(tab);
                (ToolbarIntent::ContinueHandoff, false)
            } else if match lending {
                Some(false) => true,
                Some(true) => false,
                // Resolve bare clicks synchronously in wire order: an active (non-handoff), unpublished user lend, or
                // still-reconnecting tab is a take-back, so a second click or reconciliation can never re-lend it.
                None => active || pending_inventory || pending_lend || st.tabs.has_reconnect_owner(tab),
            } {
                let generation = link.mark_taken_back(tab);
                let was_announced = link.announced.lock().unwrap().remove(&tab);
                link.announced_agent.lock().unwrap().remove(&tab);
                link.inventory_transient.lock().unwrap().remove(&tab);
                let mut was_away = false;
                if !active {
                    let why = lost_reason("taken-back-by-user");
                    was_away = st.tabs.remove_away(tab, why);
                    if !was_away {
                        st.tabs.record_gone(tab, why);
                    }
                }
                (ToolbarIntent::Release { detach: active || was_announced || pending_inventory || pending_lend || was_away, generation }, was_away)
            } else {
                let generation = link.begin_lend(tab);
                link.announced.lock().unwrap().insert(tab);
                (ToolbarIntent::Lend { generation }, false)
            }
        };
        if persist {
            self.schedule_persist();
        }
        Some(intent)
    }

    /// Runs a resolved `toolbar.clicked` intent: complete a handoff, take the tab back, or lend it.
    pub(crate) async fn toolbar_clicked_with(
        self: &Arc<Self>,
        link: Option<&Arc<Link>>,
        tab: i64,
        intent: ToolbarIntent,
    ) {
        struct LendGuard<'a> {
            link: &'a Link,
            tab: i64,
            generation: u64,
        }
        impl Drop for LendGuard<'_> {
            fn drop(&mut self) {
                self.link.finish_lend(self.tab, self.generation);
            }
        }
        let _lend_guard = match (link, intent) {
            (Some(link), ToolbarIntent::Lend { generation }) => Some(LendGuard { link: link.as_ref(), tab, generation }),
            _ => None,
        };
        if let (Some(link), ToolbarIntent::Lend { generation }) = (link, intent) {
            if link.take_back_state(tab) != (false, generation) {
                return;
            }
            // Wait for any in-flight take-back detach to finish removing the old epoch before checking whether the
            // tab is still registered, so an explicit re-lend during detach re-attaches instead of returning early.
            link.wait_detach(tab).await;
        }
        if let Some(link) = link {
            let stale = match intent {
                ToolbarIntent::Lend { generation } => link.take_back_state(tab) != (false, generation),
                ToolbarIntent::Release { generation, .. } => link.take_back_state(tab) != (true, generation),
                ToolbarIntent::ContinueHandoff | ToolbarIntent::Toggle => false,
            };
            if stale {
                return;
            }
        }
        let (registered, handoff, busy) = {
            let st = self.st();
            if link.is_some_and(|l| !st.is_current_link(l)) {
                return;
            }
            (st.tabs.contains_key(&tab), st.tabs.has_handoff(tab), st.tab_busy(tab))
        };
        if intent == ToolbarIntent::ContinueHandoff {
            if registered && handoff {
                rlog!("handoff.completed", tabId = tab, from = "toolbar");
                self.finish_handoff(tab, "continued");
            }
            return;
        }
        if handoff && intent == ToolbarIntent::Toggle {
            rlog!("handoff.completed", tabId = tab, from = "toolbar");
            self.finish_handoff(tab, "continued");
            return;
        }
        if registered {
            if matches!(intent, ToolbarIntent::Lend { .. }) {
                return;
            }
            if busy {
                rlog!("call.stopped", tabId = tab, from = "toolbar");
                self.stop_calls(tab, &format!("The user took tab {tab} back (browse toolbar button) while this ran, so it was stopped. Don't use that tab again unless the user lends it back; ask the user how to continue."));
            }
            let expected_gen = match intent {
                ToolbarIntent::Release { generation, .. } => Some(generation),
                _ => None,
            };
            if let Err(error) = self.take_back_tab_inner(link, tab, expected_gen).await {
                rlog!("toolbar.toggle_failed", tabId = tab, error = error.to_string());
            }
            return;
        }
        if let ToolbarIntent::Release { detach, generation } = intent {
            let target = {
                let mut st = self.st();
                if link.is_some_and(|l| !st.is_current_link(l) || l.take_back_state(tab) != (true, generation)) {
                    return;
                }
                let target = if detach {
                    match link {
                        Some(link) => st.local_tab_for(link, tab).map(|local| (link.clone(), local)),
                        None => st.browser_tab(tab),
                    }
                } else {
                    None
                };
                if !st.tabs.contains_key(&tab) {
                    st.tabs.record_gone(tab, lost_reason("taken-back-by-user"));
                    st.release_seeded_tab(tab);
                }
                target
            };
            if let Some((link, local)) = target {
                self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({ "takenBack": true }));
                self.ext_best_effort_on(&link, tab, local, "pageStatus.clear", json!({}));
                self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": false }));
            }
            return;
        }
        let attach = match intent {
            ToolbarIntent::Lend { generation } => Attach::user_lend(tab).with_take_back_gen(generation),
            _ => Attach::user_lend(tab),
        };
        let result = match link {
            Some(link) => self.setup_tab_on(link, attach).await,
            None => self.setup_tab(attach).await,
        };
        if let Err(error) = result {
            rlog!("toolbar.attach_failed", tabId = tab, error = error.to_string());
        }
    }

    /// Detaches a tab the user took back and removes only the attachment epoch observed before detaching, so a
    /// concurrent newer lend on the same tab id is never lost.
    pub(super) async fn take_back_tab_inner(
        self: &Arc<Self>,
        expected_link: Option<&Arc<Link>>,
        tab: i64,
        expected_gen: Option<u64>,
    ) -> anyhow::Result<()> {
        let (target, expected_epoch) = {
            let st = self.st();
            let expected_epoch = st.tabs.get(&tab).map(|entry| entry.attachment_epoch);
            let direct = tab >= DIRECT_TAB_BASE || st.tabs.get(&tab).is_some_and(Tab::is_direct);
            if direct {
                (None, expected_epoch)
            } else {
                let resolved = match expected_link {
                    Some(link) if st.is_current_link(link) => st.local_tab_for(link, tab).map(|local| (link.clone(), local)),
                    Some(_) => None,
                    None => st.browser_tab(tab),
                };
                let Some((link, local)) = resolved else {
                    drop(st);
                    if expected_gen.is_some() {
                        self.remove_taken_back_fenced(expected_link, tab, expected_epoch, expected_gen, false);
                    }
                    return Err(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into()).into());
                };
                if !link.begin_detach(tab, expected_gen) {
                    return Ok(());
                }
                (Some((link, local)), expected_epoch)
            }
        };
        struct DetachGuard<'a> {
            link: &'a Link,
            tab: i64,
        }
        impl Drop for DetachGuard<'_> {
            fn drop(&mut self) {
                self.link.finish_detach(self.tab);
            }
        }
        let _detach_guard = target.as_ref().map(|(link, _)| DetachGuard { link: link.as_ref(), tab });
        if let Some((ref link, local)) = target
            && let Err(error) = self.ext_tab_on(link, tab, local, "debugger.detach", json!({ "takenBack": true })).await
        {
            if expected_gen.is_some() {
                self.remove_taken_back_fenced(Some(link), tab, expected_epoch, expected_gen, false);
            }
            return Err(error.into());
        }
        self.remove_taken_back_fenced(target.as_ref().map(|(l, _)| l), tab, expected_epoch, expected_gen, true);
        Ok(())
    }

    fn remove_taken_back_fenced(
        self: &Arc<Self>,
        expected_link: Option<&Arc<Link>>,
        tab: i64,
        expected_epoch: Option<u64>,
        expected_gen: Option<u64>,
        detached: bool,
    ) {
        let (removed, handoff_done, target, update_extension, dropped_away) = {
            let mut st = self.st();
            let still_revoked = expected_gen.is_none_or(|g| expected_link.is_none_or(|l| l.take_back_state(tab) == (true, g)));
            let current_link = expected_link.is_none_or(|l| st.is_current_link(l));
            if !current_link {
                let dropped = !detached
                    && still_revoked
                    && !st.tabs.contains_key(&tab)
                    && st.tabs.remove_away(tab, lost_reason("taken-back-by-user"));
                if !dropped {
                    return;
                }
                (None, None, None, false, true)
            } else if !detached && !still_revoked {
                return;
            } else {
                let current_epoch = st.tabs.get(&tab).map(|entry| entry.attachment_epoch);
                if current_epoch.is_none() {
                    let dropped = !detached && still_revoked && st.tabs.remove_away(tab, lost_reason("taken-back-by-user"));
                    if !dropped {
                        return;
                    }
                    (None, None, None, false, true)
                } else if current_epoch != expected_epoch {
                    return;
                } else {
                    let update_extension = detached && still_revoked;
                    let direct = tab >= DIRECT_TAB_BASE || st.tabs.get(&tab).is_some_and(Tab::is_direct);
                    let target = if update_extension && !direct {
                        match expected_link {
                            Some(link) => st.local_tab_for(link, tab).map(|local| (link.clone(), local)),
                            None => st.browser_tab(tab),
                        }
                    } else {
                        None
                    };
                    let (removed, handoff_done) = remove_tab_locked(&mut st, tab, "taken-back-by-user");
                    (removed, handoff_done, target, update_extension, false)
                }
            }
        };
        if dropped_away {
            self.schedule_persist();
            return;
        }
        self.finish_remove_tab(tab, removed, handoff_done, target, Release { update_extension, gone: true, ..Release::default() }, "taken-back-by-user");
    }

    /// A browser's socket closed: its tabs go, remembering who owned them so a reconnect gives them back.
    pub fn link_closed(self: &Arc<Self>, link: &Arc<Link>, reason: &str) {
        link.disconnected(reason);
        let Some(detached) = detach_link_locked(&mut self.st(), link) else { return };
        self.finish_link_closed(link, detached, reason);
    }

    pub(crate) fn finish_link_closed(self: &Arc<Self>, link: &Arc<Link>, detached: Vec<DetachedTab>, reason: &str) {
        let had_tabs = !detached.is_empty();
        let mut away_tabs = Vec::new();
        for (removed, handoff_done) in detached {
            let tab = removed.id();
            if let Some(done) = handoff_done {
                let _ = done.send("closed");
            } else {
                away_tabs.push(tab);
            }
            rlog!("target.detached", tabId = tab, reason = "extension-disconnected", owner = removed.owner.name());
        }
        if !away_tabs.is_empty() {
            self.schedule_away_handoff_expiry(&away_tabs, AWAY_HANDOFF_TTL);
        }
        if had_tabs { self.schedule_persist(); }
        rlog!("extension.close", browser = link.id.clone(), reason = reason);
        self.browsers_changed();
    }

    pub(crate) fn schedule_away_handoff_expiry(self: &Arc<Self>, tabs: &[i64], ttl: Duration) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let tokens: Vec<(i64, u64)> = {
            let st = self.st();
            tabs.iter().filter_map(|&tab| st.tabs.away_handoff_token(tab).map(|token| (tab, token))).collect()
        };
        if tokens.is_empty() {
            return;
        }
        let relay = self.clone();
        handle.spawn(async move {
            let stopped = relay.stopped.notified();
            tokio::pin!(stopped);
            stopped.as_mut().enable();
            if relay.is_stopping() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(ttl) => {}
                _ = &mut stopped => return,
            }
            let expired: Vec<(i64, Handoff)> = {
                let mut st = relay.st();
                tokens.iter().filter_map(|&(tab, token)| st.tabs.take_away_handoff(tab, token).map(|h| (tab, h))).collect()
            };
            for (tab, mut handoff) in expired {
                rlog!("handoff.away_expired", tabId = tab, handoffId = handoff.id.clone());
                if let Some(done) = handoff.done.take() {
                    let _ = done.send("closed");
                }
            }
        });
    }

    pub(super) fn finish_remove_away(
        self: &Arc<Self>,
        tab: i64,
        known: KnownOwner,
        target: Option<(Arc<Link>, i64)>,
        options: Release,
        reason: &str,
    ) {
        if options.update_extension && let Some((link, local)) = target {
            self.ext_best_effort_on(&link, tab, local, "pageStatus.clear", json!({}));
            if !(options.released_by_user && known.owner == Owner::Relay) {
                self.ext_best_effort_on(&link, tab, local, "tabs.ungroup", json!({}));
            }
            self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": false }));
        }
        rlog!("target.detached", tabId = tab, reason = reason, owner = known.owner.name());
        self.schedule_persist();
    }

    pub(super) async fn setup_reattach(self: &Arc<Self>, expected: Option<&Arc<Link>>, attach: &mut Attach) -> anyhow::Result<()> {
        let pinned = if expected.is_none() { self.st().browser_tab(attach.tab).map(|(l, _)| l) } else { None };
        let expected = expected.or(pinned.as_ref());
        if attach.take_back_gen.is_none() && let Some(link) = expected {
            let (revoked, generation) = link.take_back_state(attach.tab);
            if revoked { return Err(ReconnectCancelled(attach.tab).into()); }
            attach.take_back_gen = Some(generation);
        }
        match self.setup_tab_inner(expected, attach.clone()).await {
            Ok(_) => Ok(()),
            Err(error) if !attach.already_attached && matches!(classify_reattach_failure(&error), DebuggerFailure::AlreadyAttached) => {
                attach.already_attached = true;
                self.setup_tab_inner(expected, attach.clone()).await.map(|_| ())
            }
            Err(error) if attach.already_attached && stale_already_attached(&error) => {
                attach.already_attached = false;
                match self.setup_tab_inner(expected, attach.clone()).await {
                    Ok(_) => Ok(()),
                    Err(retry_err) if matches!(classify_reattach_failure(&retry_err), DebuggerFailure::AlreadyAttached) => {
                        attach.already_attached = true;
                        Err(error)
                    }
                    Err(retry_err) => Err(retry_err),
                }
            }
            Err(error) => Err(error),
        }
    }
}

pub(super) fn lost_reason(reason: &str) -> &'static str {
    match reason {
        "tab-closed" => "the tab was closed in the browser",
        "target-closed" => "it was closed with the tabs tool",
        "released" => "it was given back to the user",
        "attach-failed" => "browse couldn't attach to it",
        "closed-while-away" | "orphaned" => "it was closed while its browser was away",
        "inventory-missing" => "its browser no longer has it",
        "released-by-user" => "the user dismissed the browser's debugging bar",
        "taken-back-by-user" => "the user took it back with the browse toolbar button",
        "target-missing" => "Chrome no longer has it",
        "debugger-detached" => "Chrome detached browse from it",
        "idle" => "it was idle, so browse closed it",
        "browser-disconnected" => "its browser disconnected",
        "driver-disconnected" => "its browser was disconnected from browse",
        _ => "browse lost it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{ErrorOrigin, LinkInfo, Timeouts};
    use crate::paths::Paths;
    use crate::relay::RelayConfig;
    use browse_core::ws::{OUTBOUND_CAPACITY, WRITE_TIMEOUT, WsActor, WsEvents};
    use browse_core::{TabOptions, TabState};
    use futures_util::StreamExt as _;
    use serde_json::Value;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::Role;

    fn test_relay(label: &str) -> (Arc<Relay>, Paths) {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-{label}-{}", browse_core::rand::random_hex(6))));
        let relay = Relay::new(RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();
        (relay, paths)
    }

    async fn attach_link(
        relay: &Arc<Relay>,
        duplex_bytes: usize,
        write_timeout: Duration,
        timeouts: Timeouts,
    ) -> (Arc<Link>, WsEvents, WebSocketStream<DuplexStream>) {
        attach_link_with_caps(relay, duplex_bytes, write_timeout, timeouts, HashSet::new()).await
    }

    async fn attach_link_with_caps(
        relay: &Arc<Relay>,
        duplex_bytes: usize,
        write_timeout: Duration,
        timeouts: Timeouts,
        capabilities: HashSet<String>,
    ) -> (Arc<Link>, WsEvents, WebSocketStream<DuplexStream>) {
        let (server, client) = tokio::io::duplex(duplex_bytes);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let client_ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (ws, events) = WsActor::spawn(server_ws, write_timeout);
        let link = Arc::new(Link::new(
            LinkInfo {
                key: "key-1".into(),
                id: "chrome".into(),
                name: "Chrome".into(),
                generation: 1,
                version: None,
                build: None,
                origin: None,
                protocol: crate::protocol::compatibility(Some(&json!(crate::protocol::EXTENSION_PROTOCOL_VERSION))),
                capabilities,
                local: true,
            },
            ws,
            timeouts,
        ));
        relay.st().links.push(link.clone());
        (link, events, client_ws)
    }

    fn known_owner(tab: i64) -> KnownOwner {
        KnownOwner {
            tab,
            owner: Owner::Relay,
            browser: "key-1".into(),
            options: TabOptions::default(),
            opener: None,
            state: Arc::new(TabState::default()),
            created_at: String::new(),
            chosen: None,
        }
    }

    #[test]
    fn classifies_transient_vs_definitive_reconnect_errors() {
        let transient = [
            anyhow::Error::from(RpcError::Timeout { message: "timed out".into(), ms: None }),
            anyhow::Error::from(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into())),
            anyhow::Error::from(RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay }),
            anyhow::Error::from(RpcError::Closed { message: "Extension disconnected".into(), cause: CloseCause::Disconnected, interrupted: true }),
            anyhow::Error::from(RpcError::protected_ui("blocked".into(), false)),
            anyhow::Error::from(RpcError::protected_ui("blocked".into(), true)),
            anyhow::Error::from(RpcError::from_wire("Cannot access a chrome-extension:// URL of different extension", None)),
            anyhow::Error::from(RpcError::from_wire("Detached while handling command", None)),
            anyhow::Error::from(RpcError::from_wire("Debugger is not attached to the tab with id: 41.", None)),
            anyhow::Error::from(RpcError::from_wire("Another debugger is already attached", None)),
            anyhow::Error::from(RpcError::from_wire("Page.enable was cut off when another extension's UI took the debugger; browse is attached again", None)),
        ];
        for err in &transient {
            assert!(is_transient_reconnect_error(err), "expected transient: {err}");
        }

        let definitive = [
            anyhow::Error::from(RpcError::Closed { message: "Target closed: tab 1 no longer exists".into(), cause: CloseCause::TargetClosed, interrupted: true }),
            anyhow::Error::from(RpcError::Closed { message: "Target crashed: tab 1".into(), cause: CloseCause::TargetCrashed, interrupted: true }),
            anyhow::Error::from(RpcError::unattachable("stuck on error page".into(), false)),
            anyhow::Error::from(RpcError::from_wire("Cannot attach to this target", None)),
            anyhow::Error::from(RpcError::from_wire("No tab with given id 1", None)),
            anyhow::Error::from(RpcError::from_wire("Cannot access a chrome:// URL", None)),
            anyhow::Error::from(RpcError::from_wire("Node is not attached to a document", None)),
            anyhow::anyhow!("Tab 1 shows another page now"),
            anyhow::Error::from(ReconnectCancelled(1)),
        ];
        for err in &definitive {
            assert!(!is_transient_reconnect_error(err), "expected definitive: {err}");
        }
    }

    #[tokio::test]
    async fn lost_tab_keeps_ownership_on_queue_saturation_and_timeout() {
        // 1. Outbound queue saturation (SendError::Full) on a live, current link.
        let (relay, paths) = test_relay("reconnect-full");
        let (link, _events, _peer) = attach_link(&relay, 64, Duration::from_secs(10), relay.timeouts.clone()).await;
        let filler = json!({ "pad": "x".repeat(256) });
        link.send_raw(&filler);
        tokio::time::sleep(Duration::from_millis(10)).await;
        for _ in 0..=OUTBOUND_CAPACITY {
            link.send_raw(&filler);
        }
        let full_err = Err(RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay });
        assert_eq!(link.call("tabs.get", json!({}), None).await, full_err);

        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 40), 40);
            assert!(st.tabs.insert_reconnect("T-full".into(), known_owner(40)));
        }
        relay.link_ready(link.clone()).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(link.call("tabs.get", json!({}), None).await, full_err);
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-full").map(|k| k.tab), Some(40));
            assert!(!st.tabs.contains_key(&40));
        }
        let _ = std::fs::remove_dir_all(&paths.data);

        // 2. Timeout on Emulation.setFocusEmulationEnabled stays typed as RpcError::Timeout and keeps ownership.
        let (relay, paths) = test_relay("reconnect-timeout");
        let mut timeouts = relay.timeouts.clone();
        timeouts.debugger = Duration::from_millis(150);
        timeouts.liveness = Duration::from_secs(10);
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, timeouts).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 41), 41);
            assert!(st.tabs.insert_reconnect("T-timeout".into(), known_owner(41)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_focus = false;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "expected focus-emulation timeout ping");
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            match next.expect("peer open").expect("ws frame") {
                Message::Ping(_) if saw_focus => break,
                Message::Text(text) => {
                    let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
                    let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                    let is_focus = msg.get("method").and_then(Value::as_str) == Some("debugger.sendCommand")
                        && msg.pointer("/params/method").and_then(Value::as_str) == Some("Emulation.setFocusEmulationEnabled");
                    if is_focus {
                        saw_focus = true;
                        continue;
                    }
                    link.handle_response(&json!({ "id": id, "result": {} }));
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-timeout").map(|k| k.tab), Some(41));
            assert!(!st.tabs.contains_key(&41));
        }
        let _ = std::fs::remove_dir_all(&paths.data);

        // 3. Mid-setup "Debugger is not attached to the tab" keeps ownership while a missing tab drops it.
        let (relay, paths) = test_relay("reconnect-not-attached");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 43), 43);
            assert_eq!(st.relay_tab_id("key-1", 44), 44);
            assert!(st.tabs.insert_reconnect("T-detached".into(), known_owner(43)));
            assert!(st.tabs.insert_reconnect("T-missing".into(), known_owner(44)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut replied_detached = false;
        let mut missing_id = None;
        loop {
            if replied_detached && relay.st().tabs.reconnect_owner("key-1", "T-missing").is_none() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "expected tabs 43 and 44 to settle");
            if replied_detached && let Some(id) = missing_id.take() {
                link.handle_response(&json!({ "id": id, "error": "No tab with given id 44." }));
                tokio::task::yield_now().await;
                continue;
            }
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            let is_page_enable = msg.get("method").and_then(Value::as_str) == Some("debugger.sendCommand")
                && msg.pointer("/params/method").and_then(Value::as_str) == Some("Page.enable");
            if tab_id == Some(44) {
                missing_id = Some(id);
            } else if tab_id == Some(43) && is_page_enable {
                link.handle_response(&json!({ "id": id, "error": "Debugger is not attached to the tab with id: 43." }));
                replied_detached = true;
            } else {
                link.handle_response(&json!({ "id": id, "result": {} }));
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-detached").map(|k| k.tab), Some(43));
            assert!(st.tabs.reconnect_owner("key-1", "T-missing").is_none());
            assert!(!st.tabs.contains_key(&43));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn lost_tab_tombstoned_mid_flight_is_not_published_and_is_removed() {
        let (relay, paths) = test_relay("reconnect-tombstone");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 42), 42);
            assert!(st.tabs.insert_reconnect("T-tomb".into(), known_owner(42)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_remove = false;
        while tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            if method == Some("tabs.remove") && tab_id == Some(42) {
                saw_remove = true;
                break;
            }
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            if method == Some("debugger.attach") && tab_id == Some(42) {
                let mut st = relay.st();
                assert!(st.tabs.tombstone("key-1", "T-tomb"));
            }
            let is_target_info = method == Some("debugger.sendCommand")
                && msg.pointer("/params/method").and_then(Value::as_str) == Some("Target.getTargetInfo");
            let result = if is_target_info {
                json!({ "targetInfo": { "targetId": "T-tomb", "type": "page", "url": "about:blank", "title": "" } })
            } else {
                json!({})
            };
            link.handle_response(&json!({ "id": id, "result": result }));
        }
        assert!(saw_remove, "expected tabs.remove for tombstoned tab 42");
        tokio::task::yield_now().await;
        {
            let st = relay.st();
            assert!(!st.tabs.contains_key(&42));
            assert!(!st.tabs.has_any_reconnect());
            assert!(st.tabs.is_tombstoned("key-1", "T-tomb"));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn transient_inventory_failure_before_ready_keeps_reconnect_owner() {
        let (relay, paths) = test_relay("inventory-transient-pre-ready");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 43), 43);
            assert_eq!(st.relay_tab_id("key-1", 44), 44);
            assert!(st.tabs.insert_reconnect("T-trans".into(), known_owner(43)));
            assert!(st.tabs.insert_reconnect("T-def".into(), known_owner(44)));
        }
        relay.queue_inventory(&link, 43, true);
        relay.queue_inventory(&link, 44, true);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while link.inventory_pending() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            let error = match tab_id {
                Some(43) => "Another debugger is already attached",
                Some(44) => "No tab with given id 44",
                _ => continue,
            };
            link.handle_response(&json!({ "id": id, "error": error }));
        }
        assert!(!link.inventory_pending(), "both inventory tasks should finish before link_ready");
        assert!(!link.is_ready());

        relay.link_ready(link.clone()).await;
        {
            let st = relay.st();
            assert!(st.tabs.reconnect_owner("key-1", "T-trans").is_some(), "transient failure must retain reconnect owner");
            assert!(st.tabs.reconnect_owner("key-1", "T-def").is_none(), "definitive failure must drop reconnect owner");
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    fn reply_setup_rpc(link: &Link, msg: &Value, target_id: &str) {
        let Some(id) = msg.get("id").and_then(Value::as_u64) else { return };
        let is_target_info = msg.get("method").and_then(Value::as_str) == Some("debugger.sendCommand")
            && msg.pointer("/params/method").and_then(Value::as_str) == Some("Target.getTargetInfo");
        let result = if is_target_info {
            json!({ "targetInfo": { "targetId": target_id, "type": "page", "url": "https://example.com/", "title": "Example" } })
        } else {
            json!({})
        };
        link.handle_response(&json!({ "id": id, "result": result }));
    }

    #[tokio::test]
    async fn toolbar_release_blocks_inflight_inventory_and_keeps_agent_tab_open() {
        let (relay, paths) = test_relay("toolbar-release-inventory");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 50), 50);
            assert!(st.tabs.insert_reconnect("T-50".into(), known_owner(50)));
        }
        relay.queue_inventory(&link, 50, true);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut sent_release = false;
        let mut saw_taken_back_detach = false;
        let mut saw_plain_detach = false;
        let mut saw_remove = false;
        let mut saw_attach = false;
        while (link.inventory_pending() || !saw_taken_back_detach) && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            if tab_id == Some(50) {
                match method {
                    Some("debugger.sendCommand") if !sent_release => {
                        sent_release = true;
                        let click = json!({ "method": "toolbar.clicked", "params": { "tabId": 50, "lending": false } });
                        crate::extension::handle(&relay, &link, &click.to_string());
                    }
                    Some("debugger.detach") => {
                        if msg.pointer("/params/takenBack") == Some(&Value::Bool(true)) {
                            saw_taken_back_detach = true;
                        } else {
                            saw_plain_detach = true;
                        }
                    }
                    Some("tabs.remove") => saw_remove = true,
                    Some("debugger.attach") => saw_attach = true,
                    _ => {}
                }
            }
            reply_setup_rpc(&link, &msg, "T-50");
        }
        relay.link_ready(link.clone()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(sent_release && saw_taken_back_detach, "expected takenBack detach for tab 50");
        assert!(!saw_plain_detach && !saw_remove && !saw_attach, "agent tab must stay open and never be re-attached");
        {
            let st = relay.st();
            assert!(!st.tabs.contains_key(&50) && !st.tabs.is_away(50));
            assert_eq!(st.tabs.gone_tab(50).map(|g| g.why.as_str()), Some(lost_reason("taken-back-by-user")));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn toolbar_release_blocks_lost_reconnect_and_never_lends_absent_tab() {
        let (relay, paths) = test_relay("toolbar-release-away");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 51), 51);
            assert!(st.tabs.insert_reconnect("T-51".into(), known_owner(51)));
        }
        relay.link_ready(link.clone()).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut sent_releases = false;
        let mut detach_51 = 0usize;
        let mut attach_52 = false;
        let mut saw_remove = false;
        while tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else {
                if sent_releases && detach_51 >= 1 {
                    break;
                }
                continue;
            };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            if method == Some("debugger.attach") && tab_id == Some(51) && !sent_releases {
                sent_releases = true;
                for id in [51, 52] {
                    let click = json!({ "method": "toolbar.clicked", "params": { "tabId": id, "lending": false } });
                    crate::extension::handle(&relay, &link, &click.to_string());
                }
            } else if method == Some("debugger.attach") && tab_id == Some(52) {
                attach_52 = true;
            } else if method == Some("debugger.detach") && tab_id == Some(51) {
                assert_eq!(msg.pointer("/params/takenBack"), Some(&Value::Bool(true)));
                detach_51 += 1;
            } else if method == Some("tabs.remove") {
                saw_remove = true;
            }
            reply_setup_rpc(&link, &msg, "T-51");
        }
        assert!(sent_releases && detach_51 >= 1 && !attach_52 && !saw_remove);
        {
            let st = relay.st();
            for id in [51, 52] {
                assert!(!st.tabs.contains_key(&id) && !st.tabs.is_away(id));
                assert_eq!(st.tabs.gone_tab(id).map(|g| g.why.as_str()), Some(lost_reason("taken-back-by-user")));
            }
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn legacy_toggle_during_inventory_takes_back_and_explicit_lend_is_idempotent() {
        let (relay, paths) = test_relay("toolbar-legacy-and-lend");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 53), 53);
        // Old extension + fresh relay: debugger.attached followed immediately by bare toolbar.clicked (no lending).
        relay.queue_inventory(&link, 53, false);
        crate::extension::handle(&relay, &link, &json!({ "method": "toolbar.clicked", "params": { "tabId": 53 } }).to_string());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_detach = false;
        while (link.inventory_pending() || !saw_detach) && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.get("method").and_then(Value::as_str) == Some("debugger.detach") {
                assert_eq!(msg.pointer("/params/takenBack"), Some(&Value::Bool(true)));
                saw_detach = true;
            }
            reply_setup_rpc(&link, &msg, "T-53");
        }
        assert!(saw_detach && !relay.st().tabs.contains_key(&53));
        assert_eq!(relay.st().tabs.gone_tab(53).map(|g| g.why.as_str()), Some(lost_reason("taken-back-by-user")));

        // Explicit lend clears taken_back and attaches; a duplicate explicit lend must not toggle it off.
        let lend = json!({ "method": "toolbar.clicked", "params": { "tabId": 53, "lending": true } }).to_string();
        crate::extension::handle(&relay, &link, &lend);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !relay.st().tabs.contains_key(&53) && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            reply_setup_rpc(&link, &msg, "T-53");
        }
        assert_eq!(relay.st().tabs.get(&53).map(|t| t.owner), Some(Owner::User));

        crate::extension::handle(&relay, &link, &lend);
        let settle_until = tokio::time::Instant::now() + Duration::from_millis(80);
        while tokio::time::Instant::now() < settle_until {
            let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(Duration::from_millis(20), peer.next()).await else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            assert_ne!(msg.get("method").and_then(Value::as_str), Some("debugger.detach"), "explicit lend must not toggle off");
            reply_setup_rpc(&link, &msg, "T-53");
        }
        assert!(relay.st().tabs.contains_key(&53));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn toolbar_release_fences_inflight_user_lend_reattach_and_stale_generation() {
        let (relay, paths) = test_relay("toolbar-fence-generations");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 54), 54);
            assert_eq!(st.relay_tab_id("key-1", 55), 55);
            assert_eq!(st.relay_tab_id("key-1", 56), 56);
        }

        // 1. In-flight UserLend (tab 54) is cancelled and detached when taken back mid-setup.
        let lend_task = {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move { relay.setup_tab_on(&link, Attach::user_lend(54)).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut revoked_54 = false;
        let mut detached_54 = false;
        while (!lend_task.is_finished() || !detached_54) && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.pointer("/params/tabId").and_then(Value::as_i64) == Some(54) {
                match msg.get("method").and_then(Value::as_str) {
                    Some("debugger.attach") if !revoked_54 => {
                        revoked_54 = true;
                        let click = json!({ "method": "toolbar.clicked", "params": { "tabId": 54, "lending": false } });
                        crate::extension::handle(&relay, &link, &click.to_string());
                    }
                    Some("debugger.detach") => {
                        assert_eq!(msg.pointer("/params/takenBack"), Some(&Value::Bool(true)));
                        detached_54 = true;
                    }
                    _ => {}
                }
            }
            reply_setup_rpc(&link, &msg, "T-54");
        }
        assert!(revoked_54 && detached_54);
        assert!(lend_task.await.unwrap().unwrap_err().is::<ReconnectCancelled>());
        assert!(!relay.st().tabs.contains_key(&54));

        // 2. In-flight Reattach (tab 55) taken back after Target.getTargetInfo is blocked at the publication lock.
        let reattach_task = {
            let relay = relay.clone();
            let link = link.clone();
            let attach = Attach::reattach(55, PriorTab::new(Owner::Relay), false, false, Some("T-55".into()));
            tokio::spawn(async move { relay.setup_tab_on(&link, attach).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut revoked_55 = false;
        let mut detached_55 = false;
        while (!reattach_task.is_finished() || !detached_55) && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.pointer("/params/tabId").and_then(Value::as_i64) == Some(55) {
                if !revoked_55 && msg.pointer("/params/method").and_then(Value::as_str) == Some("Target.setAutoAttach") {
                    revoked_55 = true;
                    link.mark_taken_back(55);
                } else if msg.get("method").and_then(Value::as_str) == Some("debugger.detach") {
                    assert_eq!(msg.pointer("/params/takenBack"), Some(&Value::Bool(true)));
                    detached_55 = true;
                }
            }
            reply_setup_rpc(&link, &msg, "T-55");
        }
        assert!(revoked_55 && detached_55);
        assert!(reattach_task.await.unwrap().unwrap_err().is::<ReconnectCancelled>());
        assert!(!relay.st().tabs.contains_key(&55));

        // 3. Stale Reattach (tab 56) after take-back + newer re-lend is rejected without detaching the newer lend.
        let stale_task = {
            let relay = relay.clone();
            let link = link.clone();
            let attach = Attach::reattach(56, PriorTab::new(Owner::Relay), false, false, Some("T-56".into()));
            tokio::spawn(async move { relay.setup_tab_on(&link, attach).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut cycled_56 = false;
        let mut detached_56 = false;
        while !stale_task.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.pointer("/params/tabId").and_then(Value::as_i64) == Some(56) {
                if !cycled_56 && msg.get("method").and_then(Value::as_str) == Some("debugger.attach") {
                    cycled_56 = true;
                    link.mark_taken_back(56);
                    link.clear_taken_back(56);
                } else if msg.get("method").and_then(Value::as_str) == Some("debugger.detach") {
                    detached_56 = true;
                }
            }
            reply_setup_rpc(&link, &msg, "T-56");
        }
        assert!(cycled_56);
        assert!(stale_task.await.unwrap().unwrap_err().is::<ReconnectCancelled>());
        let settle_until = tokio::time::Instant::now() + Duration::from_millis(60);
        while tokio::time::Instant::now() < settle_until {
            let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(Duration::from_millis(20), peer.next()).await else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.pointer("/params/tabId").and_then(Value::as_i64) == Some(56)
                && msg.get("method").and_then(Value::as_str) == Some("debugger.detach")
            {
                detached_56 = true;
            }
            reply_setup_rpc(&link, &msg, "T-56");
        }
        assert!(!detached_56 && !relay.st().tabs.contains_key(&56));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn legacy_bare_click_on_active_tab_resolves_synchronously_and_preserves_handoff() {
        let (relay, paths) = test_relay("toolbar-legacy-active");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 57), 57);
        assert_eq!(relay.st().relay_tab_id("key-1", 58), 58);

        // Attach tabs 57 and 58 as active user-lent tabs.
        for (id, target) in [(57, "T-57"), (58, "T-58")] {
            let task = {
                let relay = relay.clone();
                let link = link.clone();
                tokio::spawn(async move { relay.setup_tab_on(&link, Attach::user_lend(id)).await })
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !task.is_finished() && tokio::time::Instant::now() < deadline {
                let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
                let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
                let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
                reply_setup_rpc(&link, &msg, target);
            }
            assert_eq!(task.await.unwrap().unwrap(), id);
        }

        // Bare click on active non-handoff tab 57 resolves to Release synchronously; removing it before execution
        // (as link_ready reconciliation can) must NOT re-lend it.
        let intent_57 = relay.prepare_toolbar_click(&link, 57, None).expect("intent");
        assert!(matches!(intent_57, ToolbarIntent::Release { detach: true, .. }));
        relay.remove_tab(57, Release { gone: true, ..Release::default() }, "inventory-missing");
        relay.toolbar_clicked_with(Some(&link), 57, intent_57).await;

        let settle_until = tokio::time::Instant::now() + Duration::from_millis(80);
        let mut saw_detach_57 = false;
        while tokio::time::Instant::now() < settle_until {
            let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(Duration::from_millis(20), peer.next()).await else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.pointer("/params/tabId").and_then(Value::as_i64) == Some(57) {
                let method = msg.get("method").and_then(Value::as_str);
                assert_ne!(method, Some("debugger.attach"), "bare click on removed active tab must not re-lend");
                if method == Some("debugger.detach") {
                    assert_eq!(msg.pointer("/params/takenBack"), Some(&Value::Bool(true)));
                    saw_detach_57 = true;
                }
            }
            reply_setup_rpc(&link, &msg, "T-57");
        }
        assert!(saw_detach_57 && !relay.st().tabs.contains_key(&57));
        assert_eq!(relay.st().tabs.gone_tab(57).map(|g| g.why.as_str()), Some(lost_reason("taken-back-by-user")));

        // Bare click on active tab 58 waiting on a handoff resolves to ContinueHandoff and finishes it without
        // marking the tab taken back.
        let (tx, rx) = tokio::sync::oneshot::channel();
        relay
            .st()
            .tabs
            .start_handoff(
                58,
                crate::relay::Handoff {
                    id: "h-58".into(),
                    tab: 58,
                    target_id: "T-58".into(),
                    message: "continue".into(),
                    started_at: String::new(),
                    pid: None,
                    done: Some(tx),
                    terminal: Arc::new(std::sync::OnceLock::new()),
                },
            )
            .unwrap();
        let intent_58 = relay.prepare_toolbar_click(&link, 58, None).expect("intent");
        assert_eq!(intent_58, ToolbarIntent::ContinueHandoff);
        assert!(!link.take_back_state(58).0);
        relay.toolbar_clicked_with(Some(&link), 58, intent_58).await;
        assert_eq!(rx.await.unwrap(), "continued");
        assert!(relay.st().tabs.contains_key(&58));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn bare_click_during_unpublished_lend_releases_and_failed_lend_clears_pending() {
        let (relay, paths) = test_relay("toolbar-pending-lend");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 59), 59);

        let first = relay.prepare_toolbar_click(&link, 59, None).expect("first intent");
        assert_eq!(first, ToolbarIntent::Lend { generation: 0 });
        assert!(link.has_pending_lend(59));

        // A second bare click before the first UserLend publishes resolves as Release, not another Lend.
        let second = relay.prepare_toolbar_click(&link, 59, None).expect("second intent");
        assert_eq!(second, ToolbarIntent::Release { detach: true, generation: 1 });
        assert!(!link.has_pending_lend(59));
        // Running the superseded first Lend is a no-op and does not clear a later lend.
        relay.toolbar_clicked_with(Some(&link), 59, first).await;

        // A failed UserLend drops its pending marker so the next bare click lends again instead of releasing.
        let third = relay.prepare_toolbar_click(&link, 59, None).expect("third intent");
        assert_eq!(third, ToolbarIntent::Lend { generation: 1 });
        let lend_task = {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move { relay.toolbar_clicked_with(Some(&link), 59, third).await })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !lend_task.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                link.handle_response(&json!({ "id": id, "error": "Cannot access a chrome:// URL" }));
            }
        }
        lend_task.await.unwrap();
        assert!(!link.has_pending_lend(59));
        assert_eq!(relay.prepare_toolbar_click(&link, 59, None), Some(ToolbarIntent::Lend { generation: 1 }));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn link_ready_keeps_a_toolbar_lend_still_in_flight() {
        let (relay, paths) = test_relay("toolbar-lend-ready");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        // Tab 63 is new to this relay; tab 64's id was seeded from the previous relay's registry.
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 63), 63);
            st.load_restorable(vec![crate::registry::PersistedTab {
                tab: 64,
                local_tab: Some(64),
                target_id: "T-64".into(),
                browser_key: "key-1".into(),
                opener: None,
                options: TabOptions::default(),
                created_at: String::new(),
                chosen: None,
                lent: true,
            }]);
        }

        let lends: Vec<_> = [63, 64]
            .into_iter()
            .map(|tab| {
                let intent = relay.prepare_toolbar_click(&link, tab, Some(true)).expect("intent");
                assert_eq!(intent, ToolbarIntent::Lend { generation: 0 });
                let relay = relay.clone();
                let link = link.clone();
                tokio::spawn(async move { relay.toolbar_clicked_with(Some(&link), tab, intent).await })
            })
            .collect();

        // Hold both lends at Page.enable (attached, not published yet), reconcile, then let them finish.
        let mut held = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        // Keep reading a little after the lends finish, so a late detach is seen too.
        let mut settle = 3;
        while settle > 0 && tokio::time::Instant::now() < deadline {
            if lends.iter().all(|lend| lend.is_finished()) {
                settle -= 1;
            }
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            assert_ne!(msg.get("method").and_then(Value::as_str), Some("debugger.detach"), "the lend must not be detached: {msg}");
            if msg.pointer("/params/method").and_then(Value::as_str) == Some("Page.enable") {
                held.push(msg);
                if held.len() == 2 {
                    relay.link_ready(link.clone()).await;
                    for msg in &held {
                        reply_setup_rpc(&link, msg, "");
                    }
                }
                continue;
            }
            let target = format!("T-{}", msg.pointer("/params/tabId").and_then(Value::as_i64).unwrap_or_default());
            reply_setup_rpc(&link, &msg, &target);
        }
        assert_eq!(held.len(), 2, "expected Page.enable for both tabs");
        for lend in lends {
            lend.await.unwrap();
        }
        {
            let st = relay.st();
            for tab in [63, 64] {
                assert_eq!(st.tabs.get(&tab).map(|t| t.owner), Some(Owner::User), "tab {tab} is lent");
                assert_eq!(st.local_tab_for(&link, tab), Some(tab), "tab {tab} keeps its id");
            }
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn setup_reattach_retry_does_not_adopt_newer_generation() {
        let (relay, paths) = test_relay("setup-reattach-gen");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 60), 60);

        let task = {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move {
                let mut attach = Attach::reattach(60, PriorTab::new(Owner::Relay), false, false, Some("T-60".into()));
                relay.setup_reattach(Some(&link), &mut attach).await
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_attach = false;
        while !task.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.get("method").and_then(Value::as_str) == Some("debugger.attach") {
                saw_attach = true;
                link.mark_taken_back(60);
                link.clear_taken_back(60);
                let id = msg.get("id").and_then(Value::as_u64).expect("rpc id");
                link.handle_response(&json!({ "id": id, "error": "Another debugger is already attached to the tab with id: 60." }));
                continue;
            }
            panic!("stale setup_reattach retry must not send {:?}", msg.get("method"));
        }
        assert!(saw_attach);
        assert!(task.await.unwrap().unwrap_err().is::<ReconnectCancelled>());
        assert!(!relay.st().tabs.contains_key(&60));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn take_back_tab_does_not_remove_concurrent_newer_lend() {
        let (relay, paths) = test_relay("take-back-fenced");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 61), 61);

        let attach_once = |relay: Arc<Relay>, link: Arc<Link>| {
            tokio::spawn(async move { relay.setup_tab_on(&link, Attach::user_lend(61)).await })
        };
        let first = attach_once(relay.clone(), link.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !first.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            reply_setup_rpc(&link, &msg, "T-61");
        }
        assert_eq!(first.await.unwrap().unwrap(), 61);
        let first_epoch = relay.st().tabs[&61].attachment_epoch;

        let release = relay.prepare_toolbar_click(&link, 61, Some(false)).expect("release");
        let take_back = {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move { relay.toolbar_clicked_with(Some(&link), 61, release).await })
        };
        let mut detach_id = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while detach_id.is_none() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.get("method").and_then(Value::as_str) == Some("debugger.detach") {
                detach_id = msg.get("id").and_then(Value::as_u64);
            } else {
                reply_setup_rpc(&link, &msg, "T-61");
            }
        }
        let detach_id = detach_id.expect("debugger.detach rpc");

        // While debugger.detach is in flight, an explicit toolbar re-lend waits for detach instead of returning early
        // on the still-registered old epoch, then re-attaches once the detach completes.
        let lend = relay.prepare_toolbar_click(&link, 61, Some(true)).expect("lend");
        assert_eq!(lend, ToolbarIntent::Lend { generation: 1 });
        let relend = {
            let relay = relay.clone();
            let link = link.clone();
            tokio::spawn(async move { relay.toolbar_clicked_with(Some(&link), 61, lend).await })
        };
        // Drain any lingering post-attach presentation RPCs from the first lend (refresh_presentation sends
        // action.setBadge, pageStatus.set, and tabs.ungroup sequentially in a background task); re-lend itself
        // must not attach while debugger.detach is still in flight.
        let settle_until = tokio::time::Instant::now() + Duration::from_millis(80);
        while tokio::time::Instant::now() < settle_until {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(20), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            assert!(
                matches!(method, Some("action.setAttached" | "action.setBadge" | "pageStatus.set" | "tabs.ungroup")),
                "re-lend must wait for in-flight debugger.detach before attaching, got {msg}"
            );
            if method == Some("action.setAttached") {
                assert_ne!(msg.pointer("/params/attached").and_then(Value::as_bool), Some(false));
            }
            reply_setup_rpc(&link, &msg, "T-61");
        }
        assert!(!relend.is_finished(), "re-lend must not return early while detach is in flight");

        link.handle_response(&json!({ "id": detach_id, "result": {} }));
        take_back.await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !relend.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            if msg.get("method").and_then(Value::as_str) == Some("action.setAttached") {
                assert_ne!(msg.pointer("/params/attached").and_then(Value::as_bool), Some(false));
            }
            reply_setup_rpc(&link, &msg, "T-61");
        }
        relend.await.unwrap();
        let second_epoch = relay.st().tabs.get(&61).expect("re-lent tab kept").attachment_epoch;
        assert_ne!(second_epoch, first_epoch);
        assert!(!link.has_pending_lend(61));
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn on_demand_reattach_does_not_block_newer_lend_after_page_refresh() {
        let (relay, paths) = test_relay("on-demand-reattach-fence");
        let caps = HashSet::from([crate::protocol::CAPABILITY_TAB_PAGES.to_string()]);
        let (link, _events, mut peer) = attach_link_with_caps(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone(), caps).await;
        assert_eq!(relay.st().relay_tab_id("key-1", 62), 62);

        let attach_once = |relay: Arc<Relay>, link: Arc<Link>| {
            tokio::spawn(async move { relay.setup_tab_on(&link, Attach::user_lend(62)).await })
        };
        let first = attach_once(relay.clone(), link.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !first.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            reply_setup_rpc(&link, &msg, "T-62");
        }
        assert_eq!(first.await.unwrap().unwrap(), 62);
        {
            let mut st = relay.st();
            let ext = st.tabs.get_mut(&62).and_then(Tab::extension_mut).expect("extension tab");
            let _ = ext.apply_attach(crate::relay::AttachEvent::Detached(crate::relay::DetachCause::Transient));
        }

        let recover = {
            let relay = relay.clone();
            tokio::spawn(async move { relay.try_reattach_now(62).await })
        };
        let mut pages_id = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while pages_id.is_none() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            match msg.get("method").and_then(Value::as_str) {
                Some("debugger.attach") => {
                    let id = msg.get("id").and_then(Value::as_u64).expect("rpc id");
                    link.handle_response(&json!({ "id": id, "error": "Cannot attach to this target.", "err": { "code": "unattachable" } }));
                }
                Some("tabs.pages") => {
                    pages_id = msg.get("id").and_then(Value::as_u64);
                }
                _ => reply_setup_rpc(&link, &msg, "T-62"),
            }
        }
        let pages_id = pages_id.expect("tabs.pages rpc");

        // While tabs.pages is in flight, the user takes the tab back and lends it again.
        link.mark_taken_back(62);
        link.clear_taken_back(62);
        let relend = attach_once(relay.clone(), link.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !relend.is_finished() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            reply_setup_rpc(&link, &msg, "T-62");
        }
        assert_eq!(relend.await.unwrap().unwrap(), 62);

        link.handle_response(&json!({ "id": pages_id, "result": { "pages": { "62": { "url": "https://stale.example/", "title": "Stale" } } } }));
        let err = recover.await.unwrap().expect_err("stale recovery must return gone");
        assert!(matches!(err, RpcError::Closed { cause: CloseCause::TargetClosed, .. }), "got {err:?}");
        {
            let st = relay.st();
            let entry = st.tabs.get(&62).expect("newer lend kept");
            assert_eq!(entry.url, "https://example.com/");
            let ext = entry.extension().expect("extension tab");
            assert!(!ext.attach.is_detached());
            assert!(ext.attach.block_cause().is_none());
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn hung_lost_tab_page_enable_timeout_detaches_without_blocking_healthy_tab() {
        let (relay, paths) = test_relay("reconnect-hung-page-enable");
        let mut timeouts = relay.timeouts.clone();
        timeouts.debugger = Duration::from_millis(150);
        timeouts.liveness = Duration::from_secs(10);
        let caps = HashSet::from([crate::protocol::CAPABILITY_TAB_RELEASE.to_string()]);
        let (link, _events, mut peer) = attach_link_with_caps(&relay, 4096, WRITE_TIMEOUT, timeouts, caps).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 50), 50);
            assert_eq!(st.relay_tab_id("key-1", 51), 51);
            assert!(st.tabs.insert_reconnect("T-hung".into(), known_owner(50)));
            assert!(st.tabs.insert_reconnect("T-ok".into(), known_owner(51)));
        }
        relay.link_ready(link.clone()).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_hung_enable = false;
        let mut saw_hung_detach = false;
        while tokio::time::Instant::now() < deadline {
            if saw_hung_detach && relay.st().tabs.contains_key(&51) {
                break;
            }
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            if method == Some("debugger.detach") && tab_id == Some(50) {
                assert_eq!(msg.pointer("/params/release"), Some(&Value::Bool(true)), "transient timeout must release, not finish, tab 50");
                saw_hung_detach = true;
                link.handle_response(&json!({ "id": id, "result": {} }));
                continue;
            }
            let cdp = (method == Some("debugger.sendCommand")).then(|| msg.pointer("/params/method").and_then(Value::as_str)).flatten();
            if tab_id == Some(50) && cdp == Some("Page.enable") {
                saw_hung_enable = true;
                // Leave unanswered so Page.enable times out like a frozen restored renderer.
                continue;
            }
            let result = if tab_id == Some(51) && cdp == Some("Target.getTargetInfo") {
                json!({ "targetInfo": { "targetId": "T-ok", "type": "page", "url": "https://example.com/", "title": "OK" } })
            } else {
                json!({})
            };
            link.handle_response(&json!({ "id": id, "result": result }));
        }

        assert!(saw_hung_enable, "expected Page.enable on hung tab 50");
        assert!(saw_hung_detach, "expected best-effort debugger.detach after Page.enable timed out on tab 50");
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands(), "hung tab must not kill the link");
            assert!(st.tabs.contains_key(&51), "healthy tab 51 must reattach despite hung tab 50");
            assert!(!st.tabs.contains_key(&50), "hung tab 50 must not be published");
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-hung").map(|k| k.tab), Some(50), "transient timeout keeps reconnect owner");
            assert!(st.tabs.reconnect_owner("key-1", "T-ok").is_none());
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }
}
