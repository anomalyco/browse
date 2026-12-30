//! Single invariant-preserving owner of every tab's lifecycle phase, indices, tombstones, gone history, and
//! caller-chosen id reservations.
//!
//! Collapses the relay's active tabs, handoffs, presentation state, reconnect records, restorable registry entries,
//! tombstones, gone ring buffer, and chosen-id reservations into one table with private maps so they cannot drift.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Index;
use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::{TabOptions, TabState};

use super::{GoneTab, Handoff, KnownOwner, Owner, Presented, SYNTHETIC_TAB_BASE, Tab, TabIdMap, TabTransport};
use crate::registry::PersistedTab;

/// How many gone tabs are remembered.
pub const GONE_KEPT: usize = 64;

/// How long a `tabs new` chosen-id reservation holds before expiring.
pub const CHOSEN_RESERVATION_TTL: Duration = Duration::from_secs(120);

/// A tab whose browser is currently away (disconnected, or held across a relay restart).
pub enum AwayTab {
    Reconnect { target_id: String, known: KnownOwner, handoff: Option<Box<Handoff>>, away_token: u64 },
    Restorable(PersistedTab),
}

impl AwayTab {
    pub fn tab_id(&self) -> i64 {
        match self {
            Self::Reconnect { known, .. } => known.tab,
            Self::Restorable(held) => held.tab,
        }
    }

    pub fn browser_key(&self) -> &str {
        match self {
            Self::Reconnect { known, .. } => &known.browser,
            Self::Restorable(held) => &held.browser_key,
        }
    }

    pub fn target_id(&self) -> &str {
        match self {
            Self::Reconnect { target_id, .. } => target_id,
            Self::Restorable(held) => &held.target_id,
        }
    }

    pub fn chosen(&self) -> Option<&str> {
        match self {
            Self::Reconnect { known, .. } => known.chosen.as_deref(),
            Self::Restorable(held) => held.chosen.as_deref(),
        }
    }

    fn clear_chosen(&mut self) {
        match self {
            Self::Reconnect { known, .. } => known.chosen = None,
            Self::Restorable(held) => held.chosen = None,
        }
    }

    pub fn options(&self) -> &TabOptions {
        match self {
            Self::Reconnect { known, .. } => &known.options,
            Self::Restorable(held) => &held.options,
        }
    }

    pub fn is_relay_owned(&self) -> bool {
        match self {
            Self::Reconnect { known, .. } => known.owner == Owner::Relay,
            Self::Restorable(held) => !held.lent,
        }
    }

    fn handoff(&self) -> Option<&Handoff> {
        match self {
            Self::Reconnect { handoff, .. } => handoff.as_deref(),
            Self::Restorable(_) => None,
        }
    }

    fn take_handoff(&mut self) -> Option<Handoff> {
        match self {
            Self::Reconnect { handoff, .. } => handoff.take().map(|h| *h),
            Self::Restorable(_) => None,
        }
    }

    fn into_handoff(self) -> Option<Handoff> {
        match self {
            Self::Reconnect { handoff, .. } => handoff.map(|h| *h),
            Self::Restorable(_) => None,
        }
    }
}

fn close_handoff(handoff: Option<Handoff>) {
    if let Some(mut handoff) = handoff
        && let Some(done) = handoff.done.take()
    {
        let _ = done.send("closed");
    }
}

/// Non-closing lifecycle state of an active tab.
pub enum ActiveState {
    Live,
    Handoff(Box<Handoff>),
    Crashed,
}

impl ActiveState {
    fn into_handoff(self) -> Option<Handoff> {
        match self {
            Self::Handoff(handoff) => Some(*handoff),
            Self::Live | Self::Crashed => None,
        }
    }

    fn handoff(&self) -> Option<&Handoff> {
        match self {
            Self::Handoff(handoff) => Some(handoff),
            Self::Live | Self::Crashed => None,
        }
    }
}

/// An active tab slot in [`TabTable`]. A non-empty `closing` list means one or more close attempts are in flight, so an
/// empty-token closing state is unrepresentable.
pub struct ActiveTab {
    tab: Tab,
    presented: Presented,
    state: ActiveState,
    closing: Vec<CloseToken>,
}

impl ActiveTab {
    fn is_closing(&self) -> bool {
        !self.closing.is_empty()
    }
}

/// Closed-ADT lifecycle phase of a tab slot in [`TabTable`].
pub enum TabPhase {
    Active(Box<ActiveTab>),
    Away(Box<AwayTab>),
}

impl TabPhase {
    #[cfg(debug_assertions)]
    fn tab_id(&self) -> i64 {
        match self {
            Self::Active(active) => active.tab.id,
            Self::Away(away) => away.tab_id(),
        }
    }

    fn active(&self) -> Option<&ActiveTab> {
        match self {
            Self::Active(active) => Some(active),
            Self::Away(_) => None,
        }
    }

    fn active_mut(&mut self) -> Option<&mut ActiveTab> {
        match self {
            Self::Active(active) => Some(active),
            Self::Away(_) => None,
        }
    }

    fn into_active(self) -> Option<ActiveTab> {
        match self {
            Self::Active(active) => Some(*active),
            Self::Away(_) => None,
        }
    }

    fn away(&self) -> Option<&AwayTab> {
        match self {
            Self::Away(away) => Some(away),
            Self::Active(_) => None,
        }
    }

    fn into_away(self) -> Option<AwayTab> {
        match self {
            Self::Away(away) => Some(*away),
            Self::Active(_) => None,
        }
    }

    fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    fn tab(&self) -> Option<&Tab> {
        self.active().map(|a| &a.tab)
    }

    fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_mut().map(|a| &mut a.tab)
    }

    fn open_tab(&self) -> Option<&Tab> {
        self.active().filter(|a| !a.is_closing()).map(|a| &a.tab)
    }

    fn open_tab_mut(&mut self) -> Option<&mut Tab> {
        self.active_mut().filter(|a| !a.is_closing()).map(|a| &mut a.tab)
    }

    fn handoff(&self) -> Option<&Handoff> {
        match self {
            Self::Active(active) => active.state.handoff(),
            Self::Away(away) => away.handoff(),
        }
    }

    fn into_handoff(self) -> Option<Handoff> {
        match self {
            Self::Active(active) => active.state.into_handoff(),
            Self::Away(away) => away.into_handoff(),
        }
    }

    fn options(&self) -> &TabOptions {
        match self {
            Self::Active(active) => &active.tab.options,
            Self::Away(away) => away.options(),
        }
    }

    fn chosen(&self) -> Option<&str> {
        match self {
            Self::Active(active) => active.tab.chosen.as_deref(),
            Self::Away(away) => away.chosen(),
        }
    }

    /// Extension (non-direct) target key indexed in `TabTable::by_target`. Direct-driver tabs are excluded because
    /// distinct direct browsers can reuse small target ids such as `"1"`.
    fn indexed_target(&self) -> Option<(&str, &str)> {
        match self {
            Self::Active(active) => (!active.tab.is_direct()).then_some((active.tab.link_key.as_str(), active.tab.target_id.as_str())),
            Self::Away(away) => Some((away.browser_key(), away.target_id())),
        }
    }
}

/// An active tab removed or detached from [`TabTable`], together with any handoff that must be notified.
pub struct RemovedTab {
    pub tab: Tab,
    pub handoff: Option<Handoff>,
}

/// Why [`TabTable::start_handoff`] refused to start a handoff on a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartHandoffError {
    NotAttached,
    Crashed,
    Closing,
}

/// Opaque ownership token for a `tabs new` chosen-id reservation, so a late/expired caller cannot release or consume a
/// newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChosenToken(u64);

/// A caller-chosen tab id paired with the [`ChosenToken`] owning its active reservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenClaim {
    pub id: String,
    pub token: ChosenToken,
}

/// How a newly published tab requests a caller-chosen id, making a token without an id unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChosenId {
    /// Unreserved (reattach, reconnect, inventory reclaim, or direct `create_tab` caller); dropped if already held.
    Unreserved(String),
    /// Backed by a `tabs new` reservation; publication fails with [`PublishError::ChosenLost`] if lost.
    Reserved(ChosenClaim),
}

impl ChosenId {
    pub fn reserved_id(&self) -> Option<&str> {
        match self {
            Self::Reserved(claim) => Some(&claim.id),
            Self::Unreserved(_) => None,
        }
    }
}

/// Sealed identity fields of a [`Tab`], validated and stamped once by [`TabTable`] on publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabKey {
    pub id: i64,
    pub link_key: String,
    pub target_id: String,
    pub chosen: Option<ChosenId>,
}

/// Non-key fields supplied when publishing a [`Tab`] into [`TabTable`].
pub struct TabInit {
    pub url: String,
    pub title: String,
    pub owner: Owner,
    pub options: TabOptions,
    pub opener: Option<i64>,
    pub state: Arc<TabState>,
    pub busy_keys: HashSet<String>,
    pub warnings: Vec<String>,
    pub created_at: String,
    pub attachment_epoch: u64,
    pub nav_seq: u64,
    pub main_frame: Option<String>,
    pub last_used: Instant,
    pub last_used_at: String,
    pub fresh_popup: bool,
    pub driver: Option<Arc<dyn browse_core::TabDriver>>,
    pub transport: TabTransport,
}

impl TabInit {
    fn into_tab(self, id: i64, link_key: String, target_id: String, chosen: Option<String>) -> Tab {
        Tab {
            id,
            link_key,
            target_id,
            url: self.url,
            title: self.title,
            owner: self.owner,
            chosen,
            options: self.options,
            opener: self.opener,
            state: self.state,
            busy_keys: self.busy_keys,
            warnings: self.warnings,
            created_at: self.created_at,
            attachment_epoch: self.attachment_epoch,
            nav_seq: self.nav_seq,
            main_frame: self.main_frame,
            last_used: self.last_used,
            last_used_at: self.last_used_at,
            fresh_popup: self.fresh_popup,
            driver: self.driver,
            transport: self.transport,
        }
    }
}

#[cfg(test)]
impl TabInit {
    pub(crate) fn test_extension(target_id: &str, attachment_epoch: u64) -> Self {
        let (events, _) = tokio::sync::broadcast::channel(4);
        Self {
            url: "about:blank".into(),
            title: String::new(),
            owner: Owner::Relay,
            options: TabOptions::default(),
            opener: None,
            state: Arc::new(TabState::default()),
            busy_keys: HashSet::new(),
            warnings: Vec::new(),
            created_at: String::new(),
            attachment_epoch,
            nav_seq: 0,
            main_frame: Some(target_id.into()),
            last_used: Instant::now(),
            last_used_at: String::new(),
            fresh_popup: false,
            driver: None,
            transport: TabTransport::Extension(Box::new(super::ExtensionTab::new(events, None))),
        }
    }
}

/// Opaque ownership token for an in-flight [`TabTable::begin_close`] attempt, so overlapping or stale closes cannot
/// reopen another close or remove a replacement tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseToken(u64);

/// Outcome of atomically checking and reserving a caller-chosen tab id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReserveChosen {
    Reserved(ChosenToken),
    Live(i64),
    Away(i64),
    Busy,
}

/// Why [`TabTable::publish_reserved`] or [`TabTable::publish_with`] refused to insert a tab without modifying the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishError {
    /// The extension `(browser_key, target_id)` was tombstoned while away.
    Tombstoned,
    /// The caller's [`ChosenToken`] no longer owns an unexpired reservation for its chosen id.
    ChosenLost,
}

struct ChosenReservation {
    token: ChosenToken,
    at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetEntry {
    Slot(i64),
    Tombstoned,
}

/// Invariant-preserving store for all relay tabs across active, away, tombstoned, and recently-gone states.
#[derive(Default)]
pub struct TabTable {
    slots: HashMap<i64, TabPhase>,
    /// Extension (non-direct) targets keyed by `(browser_key, target_id)`.
    by_target: HashMap<(String, String), TargetEntry>,
    /// Unique caller-chosen id -> slot id across all `slots` (including `Closing` so rollback cannot collide).
    by_chosen: HashMap<String, i64>,
    /// Bounded ring of recently removed tabs (cap [`GONE_KEPT`]).
    gone: VecDeque<GoneTab>,
    /// Chosen ids a `tabs new` is currently opening (TTL [`CHOSEN_RESERVATION_TTL`]).
    reserved_chosen: HashMap<String, ChosenReservation>,
    next_chosen_token: u64,
    next_close_token: u64,
    next_away_token: u64,
}

impl Index<&i64> for TabTable {
    type Output = Tab;

    fn index(&self, tab: &i64) -> &Self::Output {
        self.get(tab).unwrap_or_else(|| panic!("no active tab with id {tab}"))
    }
}

impl TabTable {
    pub fn new() -> Self {
        Self::default()
    }

    // --- Active-tab read/mutate accessors (Live | Handoff | Crashed | Closing) ---

    pub fn get(&self, tab: &i64) -> Option<&Tab> {
        self.slots.get(tab).and_then(TabPhase::tab)
    }

    /// Mutable access to an active tab; indexed identity fields and `transport` are sealed to `crate::relay`.
    pub fn get_mut(&mut self, tab: &i64) -> Option<&mut Tab> {
        self.slots.get_mut(tab).and_then(TabPhase::tab_mut)
    }

    pub fn contains_key(&self, tab: &i64) -> bool {
        self.slots.get(tab).is_some_and(TabPhase::is_active)
    }

    pub fn values(&self) -> impl Iterator<Item = &Tab> {
        self.slots.values().filter_map(TabPhase::tab)
    }

    /// Number of active (non-away) tabs, including any currently closing.
    pub fn active_count(&self) -> usize {
        self.slots.values().filter(|phase| phase.is_active()).count()
    }

    // --- Open-tab & phase queries ---

    /// Active and not closing (`Live | Handoff | Crashed`).
    pub fn is_open(&self, tab: i64) -> bool {
        self.get_open(tab).is_some()
    }

    pub fn get_open(&self, tab: i64) -> Option<&Tab> {
        self.slots.get(&tab).and_then(TabPhase::open_tab)
    }

    pub fn get_open_mut(&mut self, tab: i64) -> Option<&mut Tab> {
        self.slots.get_mut(&tab).and_then(TabPhase::open_tab_mut)
    }

    pub fn open_values(&self) -> impl Iterator<Item = &Tab> {
        self.slots.values().filter_map(TabPhase::open_tab)
    }

    pub fn is_closing(&self, tab: i64) -> bool {
        self.slots.get(&tab).and_then(TabPhase::active).is_some_and(ActiveTab::is_closing)
    }

    pub fn is_closing_with(&self, tab: i64, token: CloseToken) -> bool {
        self.slots.get(&tab).and_then(TabPhase::active).is_some_and(|a| a.closing.contains(&token))
    }

    pub fn is_crashed(&self, tab: i64) -> bool {
        self.slots.get(&tab).and_then(TabPhase::active).is_some_and(|a| matches!(a.state, ActiveState::Crashed))
    }

    pub fn is_away(&self, tab: i64) -> bool {
        matches!(self.slots.get(&tab), Some(TabPhase::Away(_)))
    }

    /// The browser key holding an away tab, or `None` if the tab is not away.
    pub fn away_browser_key(&self, tab: i64) -> Option<&str> {
        self.slots.get(&tab).and_then(TabPhase::away).map(AwayTab::browser_key)
    }

    /// Browser keys of all currently away tabs (may contain duplicates).
    pub fn away_browser_keys(&self) -> impl Iterator<Item = &str> {
        self.slots.values().filter_map(TabPhase::away).map(AwayTab::browser_key)
    }

    /// The tab's options across every known phase (active, closing, or away), or `None` if gone/unknown.
    pub fn options(&self, tab: i64) -> Option<&TabOptions> {
        self.slots.get(&tab).map(TabPhase::options)
    }

    // --- Presentation state (active tabs only; dropped automatically on remove/detach) ---

    pub fn presented(&self, tab: i64) -> Option<&Presented> {
        self.slots.get(&tab).and_then(TabPhase::active).map(|a| &a.presented)
    }

    pub fn presented_mut(&mut self, tab: i64) -> Option<&mut Presented> {
        self.slots.get_mut(&tab).and_then(TabPhase::active_mut).map(|a| &mut a.presented)
    }

    // --- Handoffs ---

    pub fn handoff(&self, tab: i64) -> Option<&Handoff> {
        self.slots.get(&tab).and_then(TabPhase::handoff)
    }

    pub fn has_handoff(&self, tab: i64) -> bool {
        self.handoff(tab).is_some()
    }

    pub fn has_any_handoff(&self) -> bool {
        self.slots.values().any(|phase| phase.handoff().is_some())
    }

    pub fn handoffs(&self) -> impl Iterator<Item = &Handoff> {
        self.slots.values().filter_map(TabPhase::handoff)
    }

    /// Starts (or replaces) a handoff on a `Live` or `Handoff` tab, returning any replaced handoff so the caller
    /// cancels it. Refuses closing, `Crashed`, `Away`, and missing tabs.
    pub fn start_handoff(&mut self, tab: i64, handoff: Handoff) -> Result<Option<Handoff>, StartHandoffError> {
        let Some(active) = self.slots.get_mut(&tab).and_then(TabPhase::active_mut) else {
            return Err(StartHandoffError::NotAttached);
        };
        if active.is_closing() {
            return Err(StartHandoffError::Closing);
        }
        if matches!(active.state, ActiveState::Crashed) {
            return Err(StartHandoffError::Crashed);
        }
        let previous = std::mem::replace(&mut active.state, ActiveState::Handoff(Box::new(handoff))).into_handoff();
        self.debug_assert_invariants();
        Ok(previous)
    }

    /// Removes and returns the waiting handoff on `tab` (active or away), restoring `Live` for an active tab while
    /// preserving any in-flight close tokens.
    pub fn take_handoff(&mut self, tab: i64) -> Option<Handoff> {
        let taken = match self.slots.get_mut(&tab)? {
            TabPhase::Active(active) => {
                if !matches!(active.state, ActiveState::Handoff(_)) {
                    return None;
                }
                std::mem::replace(&mut active.state, ActiveState::Live).into_handoff()
            }
            TabPhase::Away(away) => away.take_handoff(),
        };
        if taken.is_some() {
            self.debug_assert_invariants();
        }
        taken
    }

    /// Removes and returns the active handoff on `tab` only if its id matches `id`.
    pub fn take_handoff_if_id(&mut self, tab: i64, id: &str) -> Option<Handoff> {
        if self.handoff(tab).is_some_and(|h| h.id == id) {
            self.take_handoff(tab)
        } else {
            None
        }
    }

    // --- Active lifecycle transitions ---

    /// Test helper that publishes `(key, init)` and panics on [`PublishError`].
    #[cfg(test)]
    pub fn publish(&mut self, key: TabKey, init: TabInit) -> Vec<Handoff> {
        self.publish_reserved(key, init).expect("test publish failed")
    }

    /// Publishes a tab with sealed `key` and body `init`, preserving `Handoff`, in-flight close tokens, and `Presented`
    /// on a same-target reattach and returning every `Handoff` displaced by a different target or evicted duplicate
    /// slot. Returns `Err` without modifying the table when an extension target is tombstoned or a reserved claim was
    /// lost.
    pub fn publish_reserved(&mut self, key: TabKey, init: TabInit) -> Result<Vec<Handoff>, PublishError> {
        let direct = matches!(init.transport, TabTransport::Direct(_));
        self.publish_with_checked_at(key, direct, Instant::now(), |_| init)
    }

    /// Like [`Self::publish_reserved`] for an extension tab, giving `build` ownership of any previous active `Tab` in
    /// slot `key.id` so a same-target reattach can reuse its event stream, handles, and state without an intermediate
    /// gap. Validates tombstone and any [`ChosenClaim`] before removing the previous slot or invoking `build`.
    pub fn publish_with(
        &mut self,
        key: TabKey,
        build: impl FnOnce(Option<Tab>) -> TabInit,
    ) -> Result<Vec<Handoff>, PublishError> {
        self.publish_with_checked_at(key, false, Instant::now(), build)
    }

    fn publish_with_checked_at(
        &mut self,
        key: TabKey,
        direct: bool,
        now: Instant,
        build: impl FnOnce(Option<Tab>) -> TabInit,
    ) -> Result<Vec<Handoff>, PublishError> {
        if !direct && self.is_tombstoned(&key.link_key, &key.target_id) {
            return Err(PublishError::Tombstoned);
        }
        if let Some(ChosenId::Reserved(claim)) = &key.chosen
            && !self.owns_chosen_at(&claim.id, claim.token, now)
        {
            return Err(PublishError::ChosenLost);
        }
        Ok(self.publish_with_at(key, direct, now, build))
    }

    fn publish_with_at(
        &mut self,
        key: TabKey,
        direct: bool,
        now: Instant,
        build: impl FnOnce(Option<Tab>) -> TabInit,
    ) -> Vec<Handoff> {
        let id = key.id;
        let (prev_chosen, prev_key, prev_tab, prev_handoff, prev_presented, prev_closing) = match self.remove_slot_unindexed(id) {
            Some(TabPhase::Active(active)) => {
                let active = *active;
                let chosen = active.tab.chosen.clone();
                let key = (active.tab.link_key.clone(), active.tab.target_id.clone(), active.tab.is_direct());
                (chosen, Some(key), Some(active.tab), active.state.into_handoff(), Some(active.presented), active.closing)
            }
            Some(TabPhase::Away(away)) => {
                let away = *away;
                let chosen = away.chosen().map(str::to_string);
                let key = (away.browser_key().to_string(), away.target_id().to_string(), false);
                (chosen, Some(key), None, away.into_handoff(), None, Vec::new())
            }
            None => (None, None, None, None, None, Vec::new()),
        };
        let init = build(prev_tab);
        let (requested_chosen, chosen_token) = match key.chosen {
            Some(ChosenId::Reserved(claim)) => (Some(claim.id), Some(claim.token)),
            Some(ChosenId::Unreserved(chosen)) => (Some(chosen), None),
            None => (None, None),
        };
        let mut tab = init.into_tab(id, key.link_key, key.target_id, requested_chosen);
        debug_assert_eq!(tab.is_direct(), direct, "publish_with returned mismatched transport kind");

        let mut ended = Vec::new();
        let same_target = prev_key
            .as_ref()
            .is_some_and(|(k, target, was_direct)| *was_direct == tab.is_direct() && k == &tab.link_key && target == &tab.target_id);

        let mut evicted_chosen = None;
        if !tab.is_direct() {
            let target_key = (tab.link_key.clone(), tab.target_id.clone());
            if let Some(&TargetEntry::Slot(other_id)) = self.by_target.get(&target_key)
                && let Some(evicted) = self.remove_slot_unindexed(other_id)
            {
                evicted_chosen = evicted.chosen().map(str::to_string);
                if let Some(handoff) = evicted.into_handoff() {
                    ended.push(handoff);
                }
            }
        }

        if let Some(chosen) = tab.chosen.clone() {
            let already_owned = chosen_token.is_none()
                && (prev_chosen.as_deref() == Some(chosen.as_str()) || evicted_chosen.as_deref() == Some(chosen.as_str()));
            if !self.resolve_published_chosen(&chosen, chosen_token, already_owned, now) {
                tab.chosen = None;
            }
        }

        let active = if same_target {
            let state = match prev_handoff {
                Some(handoff) => ActiveState::Handoff(Box::new(handoff)),
                None => ActiveState::Live,
            };
            ActiveTab { tab, presented: prev_presented.unwrap_or_default(), state, closing: prev_closing }
        } else {
            if let Some(handoff) = prev_handoff {
                ended.push(handoff);
            }
            ActiveTab { tab, presented: Presented::default(), state: ActiveState::Live, closing: Vec::new() }
        };

        self.insert_slot_indexed(id, TabPhase::Active(Box::new(active)));
        self.debug_assert_invariants();
        ended
    }

    /// Marks an active tab as closing, returning an ownership [`CloseToken`] so overlapping or stale closes cannot
    /// reopen another close or remove a replacement tab. Returns `None` for `Away` or missing tabs.
    pub fn begin_close(&mut self, tab: i64) -> Option<(CloseToken, &Tab)> {
        let active = self.slots.get_mut(&tab)?.active_mut()?;
        self.next_close_token = self.next_close_token.wrapping_add(1).max(1);
        let token = CloseToken(self.next_close_token);
        active.closing.push(token);
        self.debug_assert_invariants();
        Some((token, self.get(&tab)?))
    }

    /// Rolls back the [`Self::begin_close`] attempt owned by `token`, preserving the underlying [`ActiveState`] and
    /// returning `true` only when `token` was the last active close on `tab`.
    pub fn cancel_close(&mut self, tab: i64, token: CloseToken) -> bool {
        let Some(active) = self.slots.get_mut(&tab).and_then(TabPhase::active_mut) else { return false };
        let before = active.closing.len();
        active.closing.retain(|&t| t != token);
        let restored = active.closing.len() < before && active.closing.is_empty();
        self.debug_assert_invariants();
        restored
    }

    /// Marks an active tab as `Crashed`, returning any active `Handoff` so the caller wakes it with `"closed"`.
    pub fn mark_crashed(&mut self, tab: i64) -> Option<Handoff> {
        let active = self.slots.get_mut(&tab)?.active_mut()?;
        let ended = std::mem::replace(&mut active.state, ActiveState::Crashed).into_handoff();
        self.debug_assert_invariants();
        ended
    }

    /// Transitions a `Crashed` tab back to `Live` (preserving any in-flight close tokens), returning `true` when it
    /// recovered.
    pub fn mark_recovered(&mut self, tab: i64) -> bool {
        let Some(active) = self.slots.get_mut(&tab).and_then(TabPhase::active_mut) else { return false };
        if !matches!(active.state, ActiveState::Crashed) {
            return false;
        }
        active.state = ActiveState::Live;
        self.debug_assert_invariants();
        true
    }

    /// Removes an active tab, drops its `Presented` state, records it in `gone`, and returns it with any active
    /// `Handoff`. Does not remove `Away` slots.
    pub fn remove(&mut self, tab: i64, why: &str) -> Option<RemovedTab> {
        if !self.contains_key(&tab) {
            return None;
        }
        let active = self.remove_slot_unindexed(tab)?.into_active()?;
        let (removed, handoff) = (active.tab, active.state.into_handoff());
        self.push_gone(tab, removed.chosen.clone(), why.to_string(), removed.state.clone(), removed.scope());
        self.debug_assert_invariants();
        Some(RemovedTab { tab: removed, handoff })
    }

    /// Detaches an active extension (non-direct) tab when its link disconnects:
    /// - non-closing tabs transition to `Away(AwayTab::Reconnect)` (no `gone` entry, `Presented` dropped), keeping
    ///   any waiting `Handoff` so a reconnect restores and re-presents it;
    /// - closing tabs are removed and recorded in `gone` with `closing_why`, returning any `Handoff` to close.
    pub fn detach_to_away(&mut self, tab: i64, closing_why: &str) -> Option<RemovedTab> {
        if self.get(&tab).is_none_or(Tab::is_direct) {
            return None;
        }
        if self.is_closing(tab) {
            return self.remove(tab, closing_why);
        }
        let active = self.slots.remove(&tab)?.into_active()?;
        let (removed, handoff) = (active.tab, active.state.into_handoff());
        let known = KnownOwner {
            tab: removed.id,
            owner: removed.owner,
            browser: removed.link_key.clone(),
            options: removed.options.clone(),
            opener: removed.opener,
            state: removed.state.clone(),
            created_at: removed.created_at.clone(),
            chosen: removed.chosen.clone(),
        };
        let target_id = removed.target_id.clone();
        self.next_away_token += 1;
        let away_token = self.next_away_token;
        self.slots.insert(tab, TabPhase::Away(Box::new(AwayTab::Reconnect { target_id, known, handoff: handoff.map(Box::new), away_token })));
        self.debug_assert_invariants();
        Some(RemovedTab { tab: removed, handoff: None })
    }

    // --- Away tabs & tombstones ---

    pub fn insert_restorable(&mut self, entry: PersistedTab) -> bool {
        self.insert_away(AwayTab::Restorable(entry))
    }

    #[cfg(test)]
    pub fn insert_reconnect(&mut self, target_id: String, known: KnownOwner) -> bool {
        self.insert_away(AwayTab::Reconnect { target_id, known, handoff: None, away_token: 0 })
    }

    fn insert_away(&mut self, mut away: AwayTab) -> bool {
        let id = away.tab_id();
        let key = (away.browser_key().to_string(), away.target_id().to_string());
        if self.slots.get(&id).is_some_and(TabPhase::is_active) {
            return false;
        }
        if self.is_tombstoned(&key.0, &key.1) {
            return false;
        }
        if let Some(&TargetEntry::Slot(other_id)) = self.by_target.get(&key)
            && other_id != id
        {
            if self.slots.get(&other_id).is_some_and(TabPhase::is_active) {
                return false;
            }
            close_handoff(self.remove_slot_unindexed(other_id).and_then(TabPhase::into_handoff));
        }
        close_handoff(self.remove_slot_unindexed(id).and_then(TabPhase::into_handoff));
        if let Some(chosen) = away.chosen().map(str::to_string) {
            self.prune_expired_chosen(Instant::now());
            if self.by_chosen.contains_key(&chosen) || self.reserved_chosen.contains_key(&chosen) {
                away.clear_chosen();
            }
        }
        self.insert_slot_indexed(id, TabPhase::Away(Box::new(away)));
        self.debug_assert_invariants();
        true
    }

    pub fn reconnect_owner(&self, browser_key: &str, target_id: &str) -> Option<&KnownOwner> {
        let &TargetEntry::Slot(id) = self.by_target.get(&(browser_key.to_string(), target_id.to_string()))? else {
            return None;
        };
        self.reconnect_owner_by_tab(id)
    }

    pub fn reconnect_owner_by_tab(&self, tab: i64) -> Option<&KnownOwner> {
        match self.slots.get(&tab)?.away()? {
            AwayTab::Reconnect { known, .. } => Some(known),
            AwayTab::Restorable(_) => None,
        }
    }

    pub fn has_reconnect_owner(&self, tab: i64) -> bool {
        self.reconnect_owner_by_tab(tab).is_some()
    }

    #[cfg(test)]
    pub fn has_any_reconnect(&self) -> bool {
        self.slots.values().any(|phase| matches!(phase.away(), Some(AwayTab::Reconnect { .. })))
    }

    pub fn reconnect_owners(&self) -> impl Iterator<Item = (&str, &KnownOwner)> {
        self.slots.values().filter_map(|phase| match phase.away()? {
            AwayTab::Reconnect { target_id, known, .. } => Some((target_id.as_str(), known)),
            AwayTab::Restorable(_) => None,
        })
    }

    pub fn remove_reconnect(&mut self, browser_key: &str, target_id: &str) -> Option<KnownOwner> {
        let &TargetEntry::Slot(id) = self.by_target.get(&(browser_key.to_string(), target_id.to_string()))? else {
            return None;
        };
        if !self.has_reconnect_owner(id) {
            return None;
        }
        let removed = match self.remove_slot_unindexed(id).and_then(TabPhase::into_away) {
            Some(AwayTab::Reconnect { known, handoff, .. }) => {
                close_handoff(handoff.map(|h| *h));
                Some(known)
            }
            _ => None,
        };
        self.debug_assert_invariants();
        removed
    }

    /// Removes an `Away(Reconnect)` slot for `tab` owned by `browser_key`, closing any waiting handoff.
    pub fn remove_reconnect_tab(&mut self, browser_key: &str, tab: i64) -> Option<KnownOwner> {
        if !self.reconnect_owner_by_tab(tab).is_some_and(|known| known.browser == browser_key) {
            return None;
        }
        let removed = match self.remove_slot_unindexed(tab).and_then(TabPhase::into_away) {
            Some(AwayTab::Reconnect { known, handoff, .. }) => {
                close_handoff(handoff.map(|h| *h));
                Some(known)
            }
            _ => None,
        };
        self.debug_assert_invariants();
        removed
    }

    /// Returns the current `Away(Reconnect)` token when `tab` is away with a waiting handoff.
    pub fn away_handoff_token(&self, tab: i64) -> Option<u64> {
        match self.slots.get(&tab)?.away()? {
            AwayTab::Reconnect { handoff: Some(_), away_token, .. } => Some(*away_token),
            _ => None,
        }
    }

    /// Takes and returns the waiting handoff on `tab` only if it is still in the `Away(Reconnect)` incarnation
    /// identified by `token`, keeping retained ownership for a later reconnect.
    pub fn take_away_handoff(&mut self, tab: i64, token: u64) -> Option<Handoff> {
        let taken = match self.slots.get_mut(&tab)? {
            TabPhase::Away(away) => match away.as_mut() {
                AwayTab::Reconnect { handoff, away_token, .. } if *away_token == token => handoff.take().map(|h| *h),
                _ => None,
            },
            TabPhase::Active(_) => None,
        };
        if taken.is_some() {
            self.debug_assert_invariants();
        }
        taken
    }

    pub fn retain_reconnect(&mut self, mut keep: impl FnMut(&str, &KnownOwner) -> bool) {
        let drop_ids: Vec<i64> = self
            .slots
            .iter()
            .filter_map(|(&id, phase)| match phase.away()? {
                AwayTab::Reconnect { target_id, known, .. } if !keep(target_id, known) => Some(id),
                _ => None,
            })
            .collect();
        for id in drop_ids {
            close_handoff(self.remove_slot_unindexed(id).and_then(TabPhase::into_handoff));
        }
        self.debug_assert_invariants();
    }

    pub fn restorable(&self, browser_key: &str, target_id: &str) -> Option<&PersistedTab> {
        let &TargetEntry::Slot(id) = self.by_target.get(&(browser_key.to_string(), target_id.to_string()))? else {
            return None;
        };
        match self.slots.get(&id)?.away()? {
            AwayTab::Restorable(held) => Some(held),
            AwayTab::Reconnect { .. } => None,
        }
    }

    #[cfg(test)]
    pub fn has_any_restorable(&self) -> bool {
        self.slots.values().any(|phase| matches!(phase.away(), Some(AwayTab::Restorable(_))))
    }

    pub fn retain_restorable(&mut self, mut keep: impl FnMut(&PersistedTab) -> bool) {
        let drop_ids: Vec<i64> = self
            .slots
            .iter()
            .filter_map(|(&id, phase)| match phase.away()? {
                AwayTab::Restorable(held) if !keep(held) => Some(id),
                _ => None,
            })
            .collect();
        for id in drop_ids {
            self.remove_slot_unindexed(id);
        }
        self.debug_assert_invariants();
    }

    pub fn remove_restorable_tab(&mut self, tab: i64) -> bool {
        if !matches!(self.slots.get(&tab).and_then(TabPhase::away), Some(AwayTab::Restorable(_))) {
            return false;
        }
        self.remove_slot_unindexed(tab);
        self.debug_assert_invariants();
        true
    }

    /// Removes an `Away` tab (reconnect or restorable) and records it in `gone` with `why`.
    /// Does not touch active tabs; returns `true` when an `Away` slot was removed.
    pub fn remove_away(&mut self, tab: i64, why: &str) -> bool {
        if !self.is_away(tab) {
            return false;
        }
        let Some(away) = self.remove_slot_unindexed(tab).and_then(TabPhase::into_away) else {
            return false;
        };
        let (chosen, state) = match away {
            AwayTab::Reconnect { known, handoff, .. } => {
                close_handoff(handoff.map(|h| *h));
                (known.chosen, known.state)
            }
            AwayTab::Restorable(held) => (held.chosen, Arc::new(TabState::default())),
        };
        self.push_gone(tab, chosen, why.to_string(), state, super::TabScope::Shared);
        self.debug_assert_invariants();
        true
    }

    /// Records a `gone` reason for a tab that is neither active nor away (for example, a queued take-back arriving
    /// right after `link_ready` dropped an unannounced restorable entry), preserving any prior chosen id and state.
    pub fn record_gone(&mut self, tab: i64, why: &str) {
        if self.slots.contains_key(&tab) {
            return;
        }
        let (chosen, state, scope) = self.gone_tab(tab).map_or_else(
            || (None, Arc::new(TabState::default()), super::TabScope::Shared),
            |g| (g.chosen.clone(), g.state.clone(), g.scope.clone()),
        );
        self.push_gone(tab, chosen, why.to_string(), state, scope);
        self.debug_assert_invariants();
    }

    /// Whether `(browser_key, target_id)` is tombstoned (including legacy wildcard tombstones with an empty browser key).
    pub fn is_tombstoned(&self, browser_key: &str, target_id: &str) -> bool {
        matches!(self.by_target.get(&(browser_key.to_string(), target_id.to_string())), Some(TargetEntry::Tombstoned))
            || (!browser_key.is_empty()
                && matches!(self.by_target.get(&(String::new(), target_id.to_string())), Some(TargetEntry::Tombstoned)))
    }

    /// Marks `(browser_key, target_id)` as tombstoned (an empty `browser_key` acts as a wildcard across browsers),
    /// evicting any matching `Away` slot. Returns `false` and leaves the table unchanged if an active tab currently
    /// owns a matching target.
    pub fn tombstone(&mut self, browser_key: &str, target_id: &str) -> bool {
        if browser_key.is_empty() {
            if self.slots.values().any(|phase| phase.is_active() && phase.indexed_target().is_some_and(|(_, t)| t == target_id)) {
                return false;
            }
            let away_ids: Vec<i64> = self
                .slots
                .iter()
                .filter_map(|(&id, phase)| match phase {
                    TabPhase::Away(away) if away.target_id() == target_id => Some(id),
                    _ => None,
                })
                .collect();
            for id in away_ids {
                close_handoff(self.remove_slot_unindexed(id).and_then(TabPhase::into_handoff));
            }
            self.by_target.insert((String::new(), target_id.to_string()), TargetEntry::Tombstoned);
            self.debug_assert_invariants();
            return true;
        }
        let key = (browser_key.to_string(), target_id.to_string());
        if let Some(&TargetEntry::Slot(id)) = self.by_target.get(&key) {
            if self.slots.get(&id).is_some_and(TabPhase::is_active) {
                return false;
            }
            close_handoff(self.remove_slot_unindexed(id).and_then(TabPhase::into_handoff));
        }
        self.by_target.insert(key, TargetEntry::Tombstoned);
        self.debug_assert_invariants();
        true
    }

    /// Tombstones every relay-owned (non-lent) `Away` tab in `group`, returning their sorted relay tab ids.
    pub fn tombstone_away_group(&mut self, group: &str) -> Vec<i64> {
        let mut targets: Vec<(i64, String, String)> = self
            .slots
            .values()
            .filter_map(|phase| match phase {
                TabPhase::Away(away) if away.is_relay_owned() && away.options().group.as_deref() == Some(group) => {
                    Some((away.tab_id(), away.browser_key().to_string(), away.target_id().to_string()))
                }
                _ => None,
            })
            .collect();
        targets.sort_by_key(|(id, _, _)| *id);
        let mut forgotten = Vec::with_capacity(targets.len());
        for (id, browser_key, target_id) in targets {
            if self.tombstone(&browser_key, &target_id) {
                forgotten.push(id);
            }
        }
        forgotten
    }

    pub fn clear_tombstones_for(&mut self, browser_key: &str) {
        self.by_target
            .retain(|(key, _), entry| !(matches!(entry, TargetEntry::Tombstoned) && (key == browser_key || key.is_empty())));
        self.debug_assert_invariants();
    }

    /// Snapshot of all non-closing, non-direct tabs and away tabs for `tabs.json`. Unique per `(browser_key, target_id)`
    /// by construction and sorted deterministically by `(tab, target_id)`.
    pub fn persisted_entries(&self, ids: &TabIdMap) -> Vec<PersistedTab> {
        let local_of = |tab: i64| ids.local_tab_id(tab).filter(|&local| local != tab || tab >= SYNTHETIC_TAB_BASE);
        let mut entries: Vec<PersistedTab> = self
            .slots
            .values()
            .filter_map(|phase| match phase {
                // A direct tab's context id doesn't outlive its session, so a later relay can't give it back.
                TabPhase::Active(active) if !active.is_closing() && !active.tab.is_direct() => {
                    let tab = &active.tab;
                    Some(PersistedTab {
                        tab: tab.id,
                        local_tab: local_of(tab.id),
                        target_id: tab.target_id.clone(),
                        browser_key: tab.link_key.clone(),
                        opener: tab.opener,
                        options: tab.options.clone(),
                        created_at: tab.created_at.clone(),
                        chosen: tab.chosen.clone(),
                        lent: tab.owner == Owner::User,
                    })
                }
                TabPhase::Away(away) => Some(match away.as_ref() {
                    AwayTab::Reconnect { target_id, known, .. } => PersistedTab {
                        tab: known.tab,
                        local_tab: local_of(known.tab),
                        target_id: target_id.clone(),
                        browser_key: known.browser.clone(),
                        opener: known.opener,
                        options: known.options.clone(),
                        created_at: known.created_at.clone(),
                        chosen: known.chosen.clone(),
                        lent: known.owner == Owner::User,
                    },
                    AwayTab::Restorable(held) => held.clone(),
                }),
                TabPhase::Active(_) => None,
            })
            .collect();
        entries.sort_by(|a, b| (a.tab, &a.target_id).cmp(&(b.tab, &b.target_id)));
        entries
    }

    // --- Gone history ---

    fn push_gone(&mut self, tab: i64, chosen: Option<String>, why: String, state: Arc<TabState>, scope: super::TabScope) {
        self.gone.retain(|g| g.tab != tab);
        self.gone.push_back(GoneTab { tab, chosen, why, state, scope });
        while self.gone.len() > GONE_KEPT {
            self.gone.pop_front();
        }
    }

    pub fn gone_tab(&self, tab: i64) -> Option<&GoneTab> {
        self.gone.iter().rev().find(|g| g.tab == tab)
    }

    /// The newest gone tab that had this caller-chosen id.
    pub fn gone_tab_by_chosen(&self, chosen: &str) -> Option<&GoneTab> {
        self.gone.iter().rev().find(|g| g.chosen.as_deref() == Some(chosen))
    }

    // --- Caller-chosen ids & reservations ---

    /// The open (non-closing, non-away) tab with this caller-chosen id.
    pub fn tab_by_chosen(&self, chosen: &str) -> Option<i64> {
        let &id = self.by_chosen.get(chosen)?;
        self.is_open(id).then_some(id)
    }

    /// A tab with this caller-chosen id whose browser is away (disconnected, or between relays).
    pub fn away_tab_by_chosen(&self, chosen: &str) -> Option<i64> {
        let &id = self.by_chosen.get(chosen)?;
        self.is_away(id).then_some(id)
    }

    /// Atomically checks whether `chosen` is already held (live, away, closing, or reserved) and otherwise reserves it
    /// without resetting an existing reservation's TTL on contention.
    pub fn reserve_chosen(&mut self, chosen: &str) -> ReserveChosen {
        self.reserve_chosen_at(chosen, Instant::now())
    }

    fn prune_expired_chosen(&mut self, now: Instant) {
        self.reserved_chosen.retain(|_, r| now.saturating_duration_since(r.at) < CHOSEN_RESERVATION_TTL);
    }

    fn owns_chosen_at(&mut self, chosen: &str, token: ChosenToken, now: Instant) -> bool {
        self.prune_expired_chosen(now);
        !self.by_chosen.contains_key(chosen) && self.reserved_chosen.get(chosen).is_some_and(|r| r.token == token)
    }

    fn resolve_published_chosen(&mut self, chosen: &str, token: Option<ChosenToken>, already_owned: bool, now: Instant) -> bool {
        self.prune_expired_chosen(now);
        if self.by_chosen.contains_key(chosen) {
            return false;
        }
        if already_owned {
            return !self.reserved_chosen.contains_key(chosen);
        }
        match (token, self.reserved_chosen.get(chosen).map(|r| r.token)) {
            (Some(tok), Some(owner)) if owner == tok => {
                self.reserved_chosen.remove(chosen);
                true
            }
            (Some(_), _) | (None, Some(_)) => false,
            (None, None) => true,
        }
    }

    fn reserve_chosen_at(&mut self, chosen: &str, now: Instant) -> ReserveChosen {
        self.prune_expired_chosen(now);
        if let Some(&id) = self.by_chosen.get(chosen) {
            return match self.slots.get(&id) {
                Some(TabPhase::Active(active)) if active.is_closing() => ReserveChosen::Busy,
                Some(TabPhase::Active(_)) => ReserveChosen::Live(id),
                Some(TabPhase::Away(_)) => ReserveChosen::Away(id),
                None => unreachable!("by_chosen pointed to missing slot {id}"),
            };
        }
        match self.reserved_chosen.entry(chosen.to_string()) {
            Entry::Occupied(_) => ReserveChosen::Busy,
            Entry::Vacant(slot) => {
                self.next_chosen_token = self.next_chosen_token.wrapping_add(1).max(1);
                let token = ChosenToken(self.next_chosen_token);
                slot.insert(ChosenReservation { token, at: now });
                self.debug_assert_invariants();
                ReserveChosen::Reserved(token)
            }
        }
    }

    /// Releases a reservation only if `token` still owns it.
    pub fn release_chosen(&mut self, chosen: &str, token: ChosenToken) {
        if self.reserved_chosen.get(chosen).is_some_and(|r| r.token == token) {
            self.reserved_chosen.remove(chosen);
        }
        self.debug_assert_invariants();
    }

    /// Whether a `tabs new` currently holds an unexpired reservation for `chosen`.
    pub fn chosen_reserved(&self, chosen: &str) -> bool {
        self.reserved_chosen.get(chosen).is_some_and(|r| r.at.elapsed() < CHOSEN_RESERVATION_TTL)
    }

    // --- Internal index helpers & invariant check ---

    fn insert_slot_indexed(&mut self, id: i64, phase: TabPhase) {
        if let Some((browser_key, target_id)) = phase.indexed_target() {
            self.by_target.insert((browser_key.to_string(), target_id.to_string()), TargetEntry::Slot(id));
        }
        if let Some(chosen) = phase.chosen() {
            self.by_chosen.insert(chosen.to_string(), id);
        }
        self.slots.insert(id, phase);
    }

    fn remove_slot_unindexed(&mut self, id: i64) -> Option<TabPhase> {
        let phase = self.slots.remove(&id)?;
        if let Some((browser_key, target_id)) = phase.indexed_target() {
            let key = (browser_key.to_string(), target_id.to_string());
            if self.by_target.get(&key) == Some(&TargetEntry::Slot(id)) {
                self.by_target.remove(&key);
            }
        }
        if let Some(chosen) = phase.chosen()
            && self.by_chosen.get(chosen) == Some(&id)
        {
            self.by_chosen.remove(chosen);
        }
        Some(phase)
    }

    #[cfg(debug_assertions)]
    fn debug_assert_invariants(&self) {
        let mut expected_targets = 0usize;
        let mut expected_chosen = 0usize;
        for (&id, phase) in &self.slots {
            assert_eq!(phase.tab_id(), id, "slot key {id} != phase tab_id {}", phase.tab_id());
            if let Some((browser_key, target_id)) = phase.indexed_target() {
                expected_targets += 1;
                assert_eq!(
                    self.by_target.get(&(browser_key.to_string(), target_id.to_string())),
                    Some(&TargetEntry::Slot(id)),
                    "by_target missing or stale for ({browser_key}, {target_id}) -> {id}",
                );
                assert!(!self.is_tombstoned(browser_key, target_id), "slot {id} overlaps tombstone for ({browser_key}, {target_id})");
            }
            if let Some(chosen) = phase.chosen() {
                expected_chosen += 1;
                assert_eq!(self.by_chosen.get(chosen), Some(&id), "by_chosen missing or stale for {chosen:?} -> {id}");
            }
        }
        let actual_targets = self.by_target.values().filter(|entry| matches!(entry, TargetEntry::Slot(_))).count();
        assert_eq!(actual_targets, expected_targets, "dangling TargetEntry::Slot in by_target");
        assert_eq!(self.by_chosen.len(), expected_chosen, "dangling entry in by_chosen");
        assert!(self.gone.len() <= GONE_KEPT, "gone exceeded GONE_KEPT: {}", self.gone.len());
        for chosen in self.reserved_chosen.keys() {
            assert!(!self.by_chosen.contains_key(chosen), "reserved_chosen overlaps by_chosen for {chosen:?}");
        }
    }

    #[cfg(not(debug_assertions))]
    #[inline]
    fn debug_assert_invariants(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{DirectTab, DriverEntry};
    use std::sync::OnceLock;
    use tokio::sync::{broadcast, oneshot};

    fn ext_key(id: i64, browser: &str, target: &str, chosen: Option<ChosenId>) -> TabKey {
        TabKey { id, link_key: browser.into(), target_id: target.into(), chosen }
    }

    fn publish_ext(table: &mut TabTable, id: i64, browser: &str, target: &str, chosen: Option<&str>) -> Vec<Handoff> {
        let chosen = chosen.map(|s| ChosenId::Unreserved(s.to_string()));
        table.publish(ext_key(id, browser, target, chosen), TabInit::test_extension(target, 1))
    }

    fn reserved(id: &str, token: ChosenToken) -> Option<ChosenId> {
        Some(ChosenId::Reserved(ChosenClaim { id: id.into(), token }))
    }

    fn make_handoff(id: &str, tab: i64, target: &str) -> (Handoff, oneshot::Receiver<&'static str>) {
        let (tx, rx) = oneshot::channel();
        let handoff = Handoff {
            id: id.into(),
            tab,
            target_id: target.into(),
            message: "msg".into(),
            started_at: String::new(),
            pid: None,
            done: Some(tx),
            terminal: Arc::new(OnceLock::new()),
        };
        (handoff, rx)
    }

    fn persisted(tab: i64, browser: &str, target: &str, group: Option<&str>, lent: bool) -> PersistedTab {
        PersistedTab {
            tab,
            local_tab: Some(tab),
            target_id: target.into(),
            browser_key: browser.into(),
            opener: None,
            options: TabOptions { group: group.map(str::to_string), ..TabOptions::default() },
            created_at: String::new(),
            chosen: None,
            lent,
        }
    }

    fn known(tab: i64, browser: &str, owner: Owner, group: Option<&str>) -> KnownOwner {
        KnownOwner {
            tab,
            owner,
            browser: browser.into(),
            options: TabOptions { group: group.map(str::to_string), ..TabOptions::default() },
            opener: None,
            state: Arc::new(TabState::default()),
            created_at: String::new(),
            chosen: None,
        }
    }

    #[test]
    fn every_handoff_exit_returns_the_handoff() {
        // 1. remove
        let mut table = TabTable::new();
        publish_ext(&mut table, 1, "b1", "T1", None);
        let (h, _rx) = make_handoff("h1", 1, "T1");
        assert!(table.start_handoff(1, h).unwrap().is_none());
        let removed = table.remove(1, "closed").unwrap();
        assert_eq!(removed.handoff.unwrap().id, "h1");
        assert!(table.presented(1).is_none());
        assert_eq!(table.gone_tab(1).unwrap().why, "closed");

        // 2. detach_to_away keeps a non-closing handoff until reconnect restores or drops the Away slot
        publish_ext(&mut table, 2, "b1", "T2", Some("mail"));
        let (h, mut rx2) = make_handoff("h2", 2, "T2");
        table.start_handoff(2, h).unwrap();
        table.presented_mut(2).unwrap().epoch = 9;
        let detached = table.detach_to_away(2, "disconnected").unwrap();
        assert!(detached.handoff.is_none());
        assert!(table.is_away(2));
        assert_eq!(table.handoff(2).unwrap().id, "h2");
        assert_eq!(rx2.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(table.presented(2).is_none());
        assert!(table.gone_tab(2).is_none(), "non-closing detach must not record gone");
        assert_eq!(table.away_tab_by_chosen("mail"), Some(2));
        assert_eq!(table.tab_by_chosen("mail"), None);
        // Same-target reconnect restores the handoff with a fresh Presented state; dropping Away closes it.
        assert!(publish_ext(&mut table, 2, "b1", "T2", Some("mail")).is_empty());
        assert_eq!(table.handoff(2).unwrap().id, "h2");
        assert_eq!(table.presented(2).unwrap().epoch, 0);
        assert!(table.detach_to_away(2, "disconnected").unwrap().handoff.is_none());
        assert!(table.remove_reconnect("b1", "T2").is_some());
        assert_eq!(rx2.try_recv(), Ok("closed"));
        assert!(!table.has_handoff(2));
        // Tombstoning, retain_reconnect, and different-target publish also close or return an Away handoff.
        publish_ext(&mut table, 20, "b1", "T20", None);
        let (h20, mut rx20) = make_handoff("h20", 20, "T20");
        table.start_handoff(20, h20).unwrap();
        table.detach_to_away(20, "disconnected").unwrap();
        assert!(table.tombstone("b1", "T20"));
        assert_eq!(rx20.try_recv(), Ok("closed"));
        publish_ext(&mut table, 21, "b1", "T21", None);
        let (h21, mut rx21) = make_handoff("h21", 21, "T21");
        table.start_handoff(21, h21).unwrap();
        table.detach_to_away(21, "disconnected").unwrap();
        table.retain_reconnect(|_, known| known.tab != 21);
        assert_eq!(rx21.try_recv(), Ok("closed"));
        publish_ext(&mut table, 22, "b1", "T22", None);
        let (h22, _rx22) = make_handoff("h22", 22, "T22");
        table.start_handoff(22, h22).unwrap();
        table.detach_to_away(22, "disconnected").unwrap();
        let displaced = publish_ext(&mut table, 22, "b1", "T22-new", None);
        assert_eq!(displaced.len(), 1);
        assert_eq!(displaced[0].id, "h22");
        // remove_reconnect_tab checks browser ownership; take_away_handoff is fenced to the Away incarnation.
        publish_ext(&mut table, 23, "b1", "T23", None);
        let (h23, mut rx23) = make_handoff("h23", 23, "T23");
        table.start_handoff(23, h23).unwrap();
        table.detach_to_away(23, "disconnected").unwrap();
        assert!(table.remove_reconnect_tab("b2", 23).is_none());
        let first_token = table.away_handoff_token(23).unwrap();
        assert!(publish_ext(&mut table, 23, "b1", "T23", None).is_empty());
        assert!(table.take_away_handoff(23, first_token).is_none());
        table.detach_to_away(23, "disconnected").unwrap();
        let second_token = table.away_handoff_token(23).unwrap();
        assert_ne!(first_token, second_token);
        assert!(table.take_away_handoff(23, first_token).is_none());
        assert_eq!(table.take_away_handoff(23, second_token).unwrap().id, "h23");
        assert!(table.has_reconnect_owner(23));
        assert_eq!(rx23.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        publish_ext(&mut table, 24, "b1", "T24", None);
        let (h24, mut rx24) = make_handoff("h24", 24, "T24");
        table.start_handoff(24, h24).unwrap();
        table.detach_to_away(24, "disconnected").unwrap();
        assert!(table.remove_reconnect_tab("b1", 24).is_some());
        assert_eq!(rx24.try_recv(), Ok("closed"));

        // 3. replace with different target_id
        publish_ext(&mut table, 3, "b1", "T3", None);
        let (h, _rx) = make_handoff("h3", 3, "T3");
        table.start_handoff(3, h).unwrap();
        table.presented_mut(3).unwrap().epoch = 42;
        let ended = publish_ext(&mut table, 3, "b1", "T3-new", None);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, "h3");
        assert_eq!(table.presented(3).unwrap().epoch, 0, "different target resets Presented");

        // 4. crash
        publish_ext(&mut table, 4, "b1", "T4", None);
        let (h, _rx) = make_handoff("h4", 4, "T4");
        table.start_handoff(4, h).unwrap();
        assert_eq!(table.mark_crashed(4).unwrap().id, "h4");
        assert!(table.is_crashed(4));
        assert!(!table.has_handoff(4));
        let (h_late, _rx) = make_handoff("h4-late", 4, "T4");
        assert_eq!(table.start_handoff(4, h_late).err(), Some(StartHandoffError::Crashed));
    }

    #[test]
    fn same_target_reattach_preserves_handoff_and_presented() {
        let mut table = TabTable::new();
        publish_ext(&mut table, 1, "b1", "T1", Some("keep"));
        let (h, _rx) = make_handoff("h1", 1, "T1");
        table.start_handoff(1, h).unwrap();
        table.presented_mut(1).unwrap().epoch = 7;

        let ended = publish_ext(&mut table, 1, "b1", "T1", Some("keep"));
        assert!(ended.is_empty());
        assert_eq!(table.handoff(1).unwrap().id, "h1");
        assert_eq!(table.presented(1).unwrap().epoch, 7);
        assert_eq!(table.tab_by_chosen("keep"), Some(1));
    }

    #[test]
    fn closing_rollback_restores_exact_prior_and_detach_drops_closing_to_gone() {
        let mut table = TabTable::new();
        publish_ext(&mut table, 1, "b1", "T1", Some("one"));
        let tok1 = table.begin_close(1).unwrap().0;
        assert!(table.is_closing(1) && table.is_closing_with(1, tok1));
        assert!(!table.is_open(1));
        assert_eq!(table.tab_by_chosen("one"), None);
        assert_eq!(table.reserve_chosen("one"), ReserveChosen::Busy, "closing keeps chosen reserved against rollback");

        // Overlapping close: cancelling the first must not reopen the second; same-target publish keeps Closing.
        let tok2 = table.begin_close(1).unwrap().0;
        assert_ne!(tok1, tok2);
        assert!(!table.cancel_close(1, tok1));
        assert!(table.is_closing(1) && !table.is_closing_with(1, tok1) && table.is_closing_with(1, tok2));
        assert!(publish_ext(&mut table, 1, "b1", "T1", Some("one")).is_empty());
        assert!(table.is_closing_with(1, tok2), "same-target publish preserves Closing and its token");
        assert!(table.cancel_close(1, tok2));
        assert!(table.is_open(1) && !table.is_crashed(1) && !table.has_handoff(1));
        assert_eq!(table.tab_by_chosen("one"), Some(1));

        // Crashed -> Closing -> cancel_close -> Crashed
        table.mark_crashed(1);
        let tok_crashed = table.begin_close(1).unwrap().0;
        assert!(table.is_closing(1) && table.is_crashed(1));
        assert!(!table.cancel_close(1, tok1), "stale token cannot reopen a newer close");
        assert!(table.cancel_close(1, tok_crashed));
        assert!(!table.is_closing(1) && table.is_crashed(1));

        // Different-target replacement clears Closing and invalidates the stale CloseToken.
        let tok_old = table.begin_close(1).unwrap().0;
        publish_ext(&mut table, 1, "b1", "T1-new", None);
        assert!(!table.is_closing(1) && !table.is_closing_with(1, tok_old));
        let tok_new = table.begin_close(1).unwrap().0;
        assert!(!table.is_closing_with(1, tok_old));
        assert!(!table.cancel_close(1, tok_old));
        assert!(table.is_closing_with(1, tok_new));

        // Handoff -> Closing -> cancel_close -> Handoff; then Closing -> detach_to_away -> Gone + returns Handoff
        publish_ext(&mut table, 2, "b1", "T2", None);
        let (h, _rx) = make_handoff("h2", 2, "T2");
        table.start_handoff(2, h).unwrap();
        let tok_h = table.begin_close(2).unwrap().0;
        assert!(table.has_handoff(2));
        assert!(table.cancel_close(2, tok_h));
        assert_eq!(table.handoff(2).unwrap().id, "h2");
        assert!(table.begin_close(2).is_some());
        let detached = table.detach_to_away(2, "disconnected").unwrap();
        assert_eq!(detached.handoff.unwrap().id, "h2");
        assert!(!table.is_away(2) && !table.contains_key(&2));
        assert_eq!(table.gone_tab(2).unwrap().why, "disconnected");
    }

    #[test]
    fn gone_history_is_capped_at_gone_kept() {
        let mut table = TabTable::new();
        for id in 1..=(GONE_KEPT as i64 + 10) {
            publish_ext(&mut table, id, "b1", &format!("T{id}"), None);
            table.remove(id, "bye").unwrap();
        }
        assert!(table.gone_tab(1).is_none());
        assert!(table.gone_tab(10).is_none());
        assert!(table.gone_tab(11).is_some());
        assert!(table.gone_tab(GONE_KEPT as i64 + 10).is_some());
    }

    #[test]
    fn tombstone_survives_tab_id_reuse_and_blocks_simultaneous_away_or_live() {
        let mut table = TabTable::new();
        assert!(table.insert_reconnect("T1".into(), known(10, "b1", Owner::Relay, Some("g"))));
        assert!(table.tombstone("b1", "T1"));
        assert!(table.is_tombstoned("b1", "T1"));
        assert!(!table.is_away(10));
        assert!(!table.insert_reconnect("T1".into(), known(10, "b1", Owner::Relay, None)));
        assert!(!table.insert_restorable(persisted(10, "b1", "T1", None, false)));

        // Reusing tab_id 10 for a different target_id preserves the tombstone for T1.
        publish_ext(&mut table, 10, "b1", "T2", None);
        assert!(table.is_tombstoned("b1", "T1"));
        assert!(!table.tombstone("b1", "T2"), "cannot tombstone a live target");
        assert!(!table.is_tombstoned("b1", "T2"));

        // Non-inventory publish cannot overwrite an existing tombstone or disturb the slot it named.
        assert_eq!(table.publish_reserved(ext_key(10, "b1", "T1", None), TabInit::test_extension("T1", 1)).err(), Some(PublishError::Tombstoned));
        assert!(table.is_tombstoned("b1", "T1"));
        assert_eq!(table.get(&10).unwrap().target_id, "T2");
        assert_eq!(table.publish_with(ext_key(11, "b1", "T1", None), |_| TabInit::test_extension("T1", 1)).err(), Some(PublishError::Tombstoned));
        assert!(!table.contains_key(&11));

        // Different browser with the same target_id T1 is unaffected.
        assert!(!table.is_tombstoned("b2", "T1"));
        publish_ext(&mut table, 20, "b2", "T1", None);
        assert!(table.is_tombstoned("b1", "T1"));
        assert!(table.contains_key(&20));

        // Empty-browser wildcard tombstone matches any browser, blocks away/publish, and clears on link_ready.
        assert!(table.insert_restorable(persisted(30, "b1", "T-wild", None, false)));
        assert!(table.tombstone("", "T-wild"));
        assert!(!table.is_away(30));
        assert!(table.is_tombstoned("b1", "T-wild") && table.is_tombstoned("b2", "T-wild"));
        assert!(!table.insert_reconnect("T-wild".into(), known(31, "b2", Owner::Relay, None)));
        assert_eq!(table.publish_reserved(ext_key(32, "b1", "T-wild", None), TabInit::test_extension("T-wild", 1)).err(), Some(PublishError::Tombstoned));
        assert!(!table.contains_key(&32) && table.is_tombstoned("b1", "T-wild"));
        table.clear_tombstones_for("b1");
        assert!(!table.is_tombstoned("b1", "T1"));
        assert!(!table.is_tombstoned("b1", "T-wild") && !table.is_tombstoned("b2", "T-wild"));
    }

    #[tokio::test]
    async fn multi_browser_extension_and_direct_targets_never_collide() {
        use async_trait::async_trait;
        use browse_core::{BrowserDriver, BrowserEvent, DriverInfo, DriverResult, TabDriver, TargetId};

        struct DummyBrowser(DriverInfo);
        #[async_trait]
        impl BrowserDriver for DummyBrowser {
            fn info(&self) -> &DriverInfo {
                &self.0
            }
            fn events(&self) -> broadcast::Receiver<BrowserEvent> {
                broadcast::channel(1).1
            }
            async fn open(&self, _: Option<&str>, _: &TabOptions) -> DriverResult<TargetId> {
                unimplemented!()
            }
            async fn close(&self, _: &TargetId) -> DriverResult<()> {
                unimplemented!()
            }
            async fn attach(&self, _: &TargetId) -> DriverResult<Arc<dyn TabDriver>> {
                unimplemented!()
            }
        }

        let paths = crate::paths::Paths::rooted(std::env::temp_dir().join(format!("browse-tt-{}", browse_core::rand::random_hex(6))));
        let relay = crate::relay::Relay::new(crate::relay::RelayConfig {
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

        let publish_direct = |table: &mut TabTable, id: i64, key: &str, target: &str| {
            let info = DriverInfo {
                id: key.into(),
                name: key.into(),
                protocol: "bidi".into(),
                transport: "ws".into(),
                browser: "Firefox".into(),
            };
            let entry = Arc::new(DriverEntry::new(key.into(), key.into(), key.into(), None, None, true, Arc::new(DummyBrowser(info)), crate::relay::DriverKind::Bidi));
            let (events, _) = broadcast::channel(1);
            let raw: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(Arc::new(crate::cdp::TabCdp {
                relay: relay.clone(),
                tab: id,
                events: events.downgrade(),
                eviction: None,
            }));
            let mut init = TabInit::test_extension(target, 1);
            init.transport = TabTransport::Direct(DirectTab { entry, raw_driver: raw, observer: None, scope: crate::relay::TabScope::Shared });
            table.publish(ext_key(id, key, target, None), init);
        };

        let mut table = TabTable::new();
        publish_ext(&mut table, 1, "ext-a", "T10", None);
        publish_ext(&mut table, 2, "ext-b", "T10", None);
        let d1 = crate::relay::DIRECT_TAB_BASE + 1;
        let d2 = crate::relay::DIRECT_TAB_BASE + 2;
        publish_direct(&mut table, d1, "driver:ff-a", "1");
        publish_direct(&mut table, d2, "driver:ff-b", "1");
        // Even a direct tab sharing (key, target_id) with an extension tab stays out of by_target.
        let d3 = crate::relay::DIRECT_TAB_BASE + 3;
        publish_direct(&mut table, d3, "ext-a", "T10");
        assert_eq!(table.active_count(), 5);
        assert!(table.detach_to_away(d1, "disc").is_none(), "direct tabs never transition to Away");
        assert_eq!(table.persisted_entries(&TabIdMap::new()).len(), 2, "direct tabs are never persisted");
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn persisted_entries_are_unique_and_sorted_across_non_adjacent_ids() {
        let mut table = TabTable::new();
        let ids = TabIdMap::new();
        assert!(table.insert_restorable(persisted(1, "b1", "T-dup", None, false)));
        publish_ext(&mut table, 5, "b1", "T-mid", None);
        // Publishing the same (b1, T-dup) at non-adjacent tab 10 evicts the stale restorable slot at 1.
        publish_ext(&mut table, 10, "b1", "T-dup", None);
        // A closing tab is excluded.
        publish_ext(&mut table, 12, "b1", "T-closing", None);
        table.begin_close(12);
        // Same target_id in a different browser is preserved (not dropped by target-only dedup).
        publish_ext(&mut table, 11, "b2", "T-dup", None);

        let entries = table.persisted_entries(&ids);
        let summary: Vec<(i64, &str, &str)> =
            entries.iter().map(|e| (e.tab, e.browser_key.as_str(), e.target_id.as_str())).collect();
        assert_eq!(summary, vec![(5, "b1", "T-mid"), (10, "b1", "T-dup"), (11, "b2", "T-dup")]);
    }

    #[test]
    fn reserve_chosen_rejects_live_and_away_preserves_ttl_and_checks_token() {
        let mut table = TabTable::new();
        let t0 = Instant::now();

        let ReserveChosen::Reserved(tok1) = table.reserve_chosen_at("work", t0) else {
            panic!("expected initial reservation");
        };
        // Contention at t0 + 100s must NOT reset the 120s TTL.
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(100)), ReserveChosen::Busy);
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(119)), ReserveChosen::Busy);
        // At t0 + 120s the original reservation expires and a new caller gets a distinct token.
        let ReserveChosen::Reserved(tok2) = table.reserve_chosen_at("work", t0 + Duration::from_secs(120)) else {
            panic!("expected reservation after original TTL elapsed");
        };
        assert_ne!(tok1, tok2);
        // Stale token cannot release the newer reservation.
        table.release_chosen("work", tok1);
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(121)), ReserveChosen::Busy);
        // Current token releases it.
        table.release_chosen("work", tok2);
        let ReserveChosen::Reserved(tok3) = table.reserve_chosen_at("work", t0 + Duration::from_secs(121)) else {
            panic!("expected reservation after release");
        };

        // Unreserved publication drops the chosen id instead of stealing tok3; stale-token reserved publication is
        // rejected outright without inserting an unnamed tab, overwriting an existing slot, or consuming tok3.
        let unreserved = |id: &str| Some(ChosenId::Unreserved(id.into()));
        assert!(table.publish_with_checked_at(ext_key(5, "b1", "T5", unreserved("work")), false, t0 + Duration::from_secs(121), |_| TabInit::test_extension("T5", 1)).is_ok());
        assert_eq!(table.get(&5).unwrap().chosen, None);
        assert_eq!(
            table.publish_with_checked_at(ext_key(6, "b1", "T6", reserved("work", tok1)), false, t0 + Duration::from_secs(121), |_| TabInit::test_extension("T6", 1)).err(),
            Some(PublishError::ChosenLost),
        );
        assert!(!table.contains_key(&6));
        assert_eq!(
            table.publish_with_checked_at(ext_key(5, "b1", "T5-stale", reserved("work", tok1)), false, t0 + Duration::from_secs(121), |_| TabInit::test_extension("T5-stale", 1)).err(),
            Some(PublishError::ChosenLost),
        );
        assert_eq!(table.get(&5).unwrap().target_id, "T5");
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(121)), ReserveChosen::Busy);

        // Publishing with the owning token clears the reservation and rejects subsequent reserves with Live.
        assert!(table.publish_with_checked_at(ext_key(7, "b1", "T7", reserved("work", tok3)), false, t0 + Duration::from_secs(122), |_| TabInit::test_extension("T7", 1)).is_ok());
        assert_eq!(table.get(&7).unwrap().chosen.as_deref(), Some("work"));
        assert!(!table.chosen_reserved("work"));
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(122)), ReserveChosen::Live(7));

        // Detaching to Away rejects subsequent reserves with Away, and a late opener cannot insert or clear the Away owner's id.
        table.detach_to_away(7, "disc").unwrap();
        assert_eq!(table.reserve_chosen_at("work", t0 + Duration::from_secs(123)), ReserveChosen::Away(7));
        assert_eq!(
            table.publish_with_checked_at(ext_key(8, "b1", "T8", reserved("work", tok1)), false, t0 + Duration::from_secs(124), |_| TabInit::test_extension("T8", 1)).err(),
            Some(PublishError::ChosenLost),
        );
        assert!(!table.contains_key(&8));
        assert!(table.publish_with_checked_at(ext_key(9, "b1", "T9", unreserved("work")), false, t0 + Duration::from_secs(124), |_| TabInit::test_extension("T9", 1)).is_ok());
        assert_eq!(table.get(&9).unwrap().chosen, None);
        assert_eq!(table.away_tab_by_chosen("work"), Some(7));

        // An uncontended reservation that expires before publish is also rejected without registering an unnamed tab.
        let ReserveChosen::Reserved(tok_exp) = table.reserve_chosen_at("exp", t0) else {
            panic!("expected exp reservation");
        };
        assert_eq!(
            table.publish_with_checked_at(ext_key(10, "b1", "T10", reserved("exp", tok_exp)), false, t0 + Duration::from_secs(120), |_| TabInit::test_extension("T10", 1)).err(),
            Some(PublishError::ChosenLost),
        );
        assert!(!table.contains_key(&10));
    }

    #[test]
    fn tombstone_away_group_spares_lent_and_other_groups() {
        let mut table = TabTable::new();
        assert!(table.insert_restorable(persisted(1, "b1", "T1", Some("g"), false)));
        assert!(table.insert_restorable(persisted(2, "b1", "T2", Some("g"), true)));
        assert!(table.insert_reconnect("T3".into(), known(3, "b1", Owner::Relay, Some("g"))));
        assert!(table.insert_reconnect("T4".into(), known(4, "b1", Owner::User, Some("g"))));
        assert!(table.insert_restorable(persisted(5, "b1", "T5", Some("other"), false)));

        assert_eq!(table.tombstone_away_group("g"), vec![1, 3]);
        assert!(table.is_tombstoned("b1", "T1") && table.is_tombstoned("b1", "T3"));
        assert!(!table.is_tombstoned("b1", "T2") && table.is_away(2));
        assert!(!table.is_tombstoned("b1", "T4") && table.is_away(4));
        assert!(!table.is_tombstoned("b1", "T5") && table.is_away(5));
    }
}
