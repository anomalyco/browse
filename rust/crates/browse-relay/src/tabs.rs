//! Attached tabs: attaching one (an agent's new tab, a tab the user lends with the toolbar button, a reconnecting
//! browser's inventory), handling detach/reattach recovery, and letting it go (event observation and allowlist
//! enforcement live in `observe.rs`).

mod reconnect;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use browse_core::wire_error::NextStep;
use browse_core::{EvictionBudget, TabOptions, TabState, TargetId, WireError};
use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot};

use crate::domain;
use crate::drivers::DirectPlacement;
use crate::observe::{rules, url_allowed};
use crate::link::{CloseCause, ErrorOrigin, Link, RpcError};
use crate::protocol::{CAPABILITY_TAB_PAGES, CAPABILITY_TAB_WINDOWS};
use crate::relay::{AttachEvent, BlockCause, ChosenId, CloseToken, DIRECT_TAB_BASE, DetachCause, KnownOwner, Owner, PublishError, Relay, Tab, TabInit, TabKey, log_attach_effect, resolve_ext_id};
use crate::rlog;
use crate::protocol::short_url;

pub(crate) use reconnect::detach_link_locked;

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn remove_tab_locked(st: &mut crate::relay::State, tab: i64, reason: &str) -> (Option<Tab>, Option<oneshot::Sender<&'static str>>) {
    let Some(removed) = st.tabs.remove(tab, reconnect::lost_reason(reason)) else {
        return (None, None);
    };
    if let Some(direct) = removed.tab.direct() {
        if let Some(observer) = &direct.observer { observer.abort(); }
        st.release_direct_tab_id(tab);
    }
    let handoff_done = removed.handoff.and_then(|mut handoff| handoff.done.take());
    (Some(removed.tab), handoff_done)
}

/// The first command to a new background tab: some browsers (Edge especially) start its renderer only when it is
/// shown or after a delay of 9-20 s, and the command waits for it. Long enough for that, still inside navigate's
/// overall limit.
const FRESH_ENABLE_TIMEOUT: Duration = Duration::from_secs(25);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
/// Events a slow subscriber may fall behind by before it skips ahead (RecvError::Lagged). Each holds its CDP params
/// (a screencast frame is a few hundred KB), so this bounds what one stalled reader keeps alive.
const EVENT_BUFFER: usize = 256;

/// Who owned a tab before it was reattached or announced again.
#[derive(Clone)]
struct PriorTab {
    owner: Owner,
    options: TabOptions,
    opener: Option<i64>,
    state: Option<Arc<TabState>>,
    created_at: String,
    chosen: Option<String>,
}

impl PriorTab {
    fn new(owner: Owner) -> Self {
        Self { owner, options: TabOptions::default(), opener: None, state: None, created_at: browse_core::time::now_iso(), chosen: None }
    }

    fn from_known(known: KnownOwner) -> Self {
        Self { owner: known.owner, options: known.options, opener: known.opener, state: Some(known.state), created_at: known.created_at, chosen: known.chosen }
    }
}

/// Why a tab is being attached; invalid flag combinations (like restoring prior ownership on a user lend) are
/// unrepresentable.
#[derive(Clone)]
enum AttachKind {
    /// A new agent tab or popup opened by browse or a page.
    Fresh {
        options: TabOptions,
        opener: Option<i64>,
        chosen: Option<ChosenId>,
        fresh_popup: bool,
    },
    /// A tab the user just lent via the toolbar button (never restores prior ownership).
    UserLend,
    /// An already-attached tab announced by a reconnecting extension's inventory.
    Inventory {
        /// Whether the extension reports an agent opened this tab (eligible to reclaim from `restorable`).
        reclaim_held: bool,
    },
    /// Reattaching a known tab after debugger detach with its prior identity.
    Reattach {
        prior: PriorTab,
        fresh_popup: bool,
        expect_target: Option<String>,
    },
    /// Reattaching a lost tab after its extension link reconnected.
    Reconnect {
        prior: PriorTab,
        target: String,
    },
}

#[derive(Clone)]
pub(crate) struct Attach {
    tab: i64,
    already_attached: bool,
    evict: Option<EvictionBudget>,
    take_back_gen: Option<u64>,
    kind: AttachKind,
}

impl Attach {
    fn fresh(tab: i64, options: TabOptions, opener: Option<i64>, chosen: Option<ChosenId>) -> Self {
        Self { tab, already_attached: false, evict: None, take_back_gen: None, kind: AttachKind::Fresh { options, opener, chosen, fresh_popup: false } }
    }

    fn popup(tab: i64, options: TabOptions, opener: i64) -> Self {
        Self { tab, already_attached: false, evict: None, take_back_gen: None, kind: AttachKind::Fresh { options, opener: Some(opener), chosen: None, fresh_popup: true } }
    }

    fn user_lend(tab: i64) -> Self {
        Self { tab, already_attached: false, evict: None, take_back_gen: None, kind: AttachKind::UserLend }
    }

    fn inventory(tab: i64, reclaim_held: bool) -> Self {
        Self { tab, already_attached: true, evict: None, take_back_gen: None, kind: AttachKind::Inventory { reclaim_held } }
    }

    fn reattach(tab: i64, prior: PriorTab, already_attached: bool, fresh_popup: bool, expect_target: Option<String>) -> Self {
        Self { tab, already_attached, evict: None, take_back_gen: None, kind: AttachKind::Reattach { prior, fresh_popup, expect_target } }
    }

    fn reconnect(tab: i64, prior: PriorTab, target: String) -> Self {
        Self { tab, already_attached: false, evict: None, take_back_gen: None, kind: AttachKind::Reconnect { prior, target } }
    }

    fn with_take_back_gen(mut self, generation: u64) -> Self {
        self.take_back_gen = Some(generation);
        self
    }

    pub(crate) fn with_evict(mut self, budget: EvictionBudget) -> Self {
        self.evict = Some(budget);
        self
    }

    /// The same tab again, as it is now (a renewed or lost debugger).
    pub(crate) fn again(tab: &Tab, already_attached: bool, expect_target: Option<String>) -> Self {
        Self::reattach(
            tab.id(),
            PriorTab {
                owner: tab.owner,
                options: tab.options.clone(),
                opener: tab.opener,
                state: Some(tab.state.clone()),
                created_at: tab.created_at.clone(),
                chosen: tab.chosen().map(str::to_string),
            },
            already_attached,
            tab.fresh_popup,
            expect_target,
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Release {
    pub update_extension: bool,
    pub released_by_user: bool,
    /// The tab is gone for good (closed, or its page replaced): the registry forgets it.
    pub gone: bool,
}

fn target_info(result: &Value) -> Option<(String, String, String, String)> {
    let info = result.get("targetInfo")?;
    Some((
        info.get("targetId")?.as_str()?.to_string(),
        info.get("type")?.as_str()?.to_string(),
        info.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
        info.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
    ))
}

/// A URL that is a real document: not empty (nothing navigated yet) and not an about: page.
pub(crate) fn real_url(url: &str) -> bool {
    !url.is_empty() && !url.starts_with("about:")
}

/// A direct browser's tabs to ask about: relay id and the browser's own target id.
type DirectEntryTabs = (Arc<crate::relay::DriverEntry>, Vec<(i64, TargetId)>);

/// A browser's tabs to ask about: (relay id, the browser's own id).
type LinkTabs = (Arc<Link>, Vec<(i64, i64)>);

/// Where `tabs.create` puts a new tab, by precedence: a new window of its own (`newWindow`), the window of a tab the
/// agent named (`beside`), else beside its label's tabs (`follow`), wherever the user moved them. The relay's window
/// override (OPENCODE_BROWSER_AGENT_WINDOW) fixes placement, so it turns `follow` off. Without any of these the
/// extension's window setting (or the override) decides.
fn place(params: &mut Value, new_window: bool, beside: Option<i64>, follow: Vec<i64>, override_window: Option<&str>) {
    if new_window {
        params["newWindow"] = true.into();
    } else if let Some(local) = beside {
        params["beside"] = local.into();
    } else if override_window.is_none() && !follow.is_empty() {
        params["follow"] = follow.into();
    }
    if let Some(window) = override_window {
        params["window"] = window.into();
    }
}

/// Clears a tab's `closing` mark unless its close went through: on an error, and when a caller's own timeout
/// drops the close before it finishes.
struct Closing<'a> {
    relay: &'a Relay,
    tab: i64,
    token: CloseToken,
    done: bool,
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.relay.st().tabs.cancel_close(self.tab, self.token);
        }
    }
}

/// Clears this background `reattach` loop's token when it exits (including on cancel or panic), leaving any newer
/// loop's token untouched.
struct ReattachingGuard {
    relay: Arc<Relay>,
    link: Option<Arc<Link>>,
    tab: i64,
    token: u64,
}

impl Drop for ReattachingGuard {
    fn drop(&mut self) {
        let mut st = self.relay.st();
        if self.link.as_ref().is_some_and(|link| !st.is_current_link(link)) {
            return;
        }
        if let Some(ext) = st.tabs.get_mut(&self.tab).and_then(Tab::extension_mut) {
            ext.apply_attach(AttachEvent::ReattachEnded(self.token));
        }
    }
}

impl Relay {
    /// Attaches the debugger (unless it already is), sets the tab up and publishes it.
    pub(crate) async fn setup_tab(self: &Arc<Self>, attach: Attach) -> anyhow::Result<i64> {
        self.setup_tab_inner(None, attach).await
    }

    /// Like [`Self::setup_tab`], pinned to `link` so replacement cannot steer setup RPCs onto a newer socket.
    pub(crate) async fn setup_tab_on(self: &Arc<Self>, link: &Arc<Link>, attach: Attach) -> anyhow::Result<i64> {
        self.setup_tab_inner(Some(link), attach).await
    }

    async fn setup_tab_inner(self: &Arc<Self>, expected: Option<&Arc<Link>>, attach: Attach) -> anyhow::Result<i64> {
        let tab = attach.tab;
        let already_attached = attach.already_attached;
        let is_inventory = matches!(attach.kind, AttachKind::Inventory { .. });
        let is_reattach = matches!(attach.kind, AttachKind::Reattach { .. } | AttachKind::Reconnect { .. });
        let is_reattached = is_inventory || is_reattach;
        let fresh_popup = matches!(attach.kind, AttachKind::Fresh { fresh_popup: true, .. } | AttachKind::Reattach { fresh_popup: true, .. });
        let limit = Some(if is_inventory { INVENTORY_TIMEOUT } else { ATTACH_TIMEOUT });
        let (link, local, take_back_gen) = {
            let st = self.st();
            let (link, local) = match expected {
                Some(link) => {
                    if !st.is_current_link(link) {
                        return Err(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into()).into());
                    }
                    let local = st.local_tab_for(link, tab).ok_or_else(|| anyhow!(crate::protocol::NOT_CONNECTED))?;
                    (link.clone(), local)
                }
                None => st.browser_tab(tab).ok_or_else(|| RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into()))?,
            };
            if let AttachKind::Reconnect { target, .. } = &attach.kind
                && reconnect::reconnect_gone(&st, &link.key, tab, target)
            {
                return Err(reconnect::ReconnectCancelled(tab).into());
            }
            let (taken_back, take_back_gen) = link.take_back_state(tab);
            if taken_back || attach.take_back_gen.is_some_and(|g| g != take_back_gen) {
                return Err(reconnect::ReconnectCancelled(tab).into());
            }
            (link, local, take_back_gen)
        };
        if is_reattach {
            self.announce_reattach(&link, tab);
        }
        if !already_attached {
            let mut params = if fresh_popup { json!({ "agent": true }) } else { json!({}) };
            if attach.evict.is_some() {
                params["evict"] = true.into();
            }
            let attached = self.ext_tab_on(&link, tab, local, "debugger.attach", params).await?;
            // Only frames the extension says it removed count as a dismissal; an older extension that doesn't say
            // (no `evicted`) counts as none, so an Escape still reaches the page.
            if let Some(budget) = &attach.evict
                && attached.get("evicted").and_then(Value::as_u64).is_some_and(|n| n > 0)
            {
                budget.note_evicted(tab);
            }
        }
        let enable_limit = if matches!(attach.kind, AttachKind::Fresh { .. }) { Some(FRESH_ENABLE_TIMEOUT) } else { limit };
        self.debugger_on(&link, tab, local, None, "Page.enable", json!({}), enable_limit).await?;
        if let Err(err @ RpcError::Timeout { .. }) =
            self.debugger_on(&link, tab, local, None, "Emulation.setFocusEmulationEnabled", json!({ "enabled": false }), limit).await
        {
            return Err(err.into());
        }
        let info = self.debugger_on(&link, tab, local, None, "Target.getTargetInfo", json!({}), limit).await?;
        let (target_id, _, url, title) = target_info(&info).context("Target.getTargetInfo did not return targetInfo")?;
        if let AttachKind::Reattach { expect_target: Some(expected), .. } | AttachKind::Reconnect { target: expected, .. } = &attach.kind
            && expected != &target_id
        {
            if !already_attached {
                self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({}));
            }
            bail!("Tab {tab} shows another page now");
        }
        let (revoked, current_gen) = link.take_back_state(tab);
        if revoked || current_gen != take_back_gen {
            return Err(reconnect::PublishBlock::TakenBack { detach: revoked }.apply(self, &link, tab, local).into());
        }
        let (reconnect_check, chosen, prior) = match attach.kind {
            AttachKind::Inventory { reclaim_held } => match self.restored_owner(&link, &target_id, reclaim_held)? {
                Some(prior) => (Some(reconnect::ReconnectCheck::Inventory { reclaimed: true }), prior.chosen.clone().map(ChosenId::Unreserved), prior),
                None => (Some(reconnect::ReconnectCheck::Inventory { reclaimed: false }), None, PriorTab::new(Owner::User)),
            },
            AttachKind::Fresh { options, opener, chosen, .. } => (None, chosen, PriorTab { options, opener, ..PriorTab::new(Owner::Relay) }),
            AttachKind::UserLend => (None, None, PriorTab::new(Owner::User)),
            AttachKind::Reattach { prior, .. } => (None, prior.chosen.clone().map(ChosenId::Unreserved), prior),
            AttachKind::Reconnect { prior, .. } => (Some(reconnect::ReconnectCheck::Reconnect), prior.chosen.clone().map(ChosenId::Unreserved), prior),
        };
        let reclaimed = matches!(reconnect_check, Some(reconnect::ReconnectCheck::Inventory { reclaimed: true }));
        let PriorTab { mut owner, mut options, opener, state, created_at, .. } = prior;
        if reclaimed && owner == Owner::Relay && !url_allowed(&options, &url) {
            rlog!("allowlist.reclaim-refused", tabId = tab);
            self.debugger_best_effort_on(&link, tab, local, None, "Page.navigate", json!({ "url": "about:blank" }));
            owner = Owner::User;
            options = TabOptions::default();
        }
        if is_reattached || already_attached {
            // The extension may have kept its attachment (an "already attached" answer after a popup, or a worker
            // restart), and Chrome doesn't announce the frames it already auto-attached there, so cross-origin
            // iframes went missing. Turning auto-attach off detaches them; turning it on announces them again.
            if let Err(err @ RpcError::Timeout { .. }) = self
                .debugger_on(&link, tab, local, None, "Target.setAutoAttach", json!({ "autoAttach": false, "waitForDebuggerOnStart": false }), limit)
                .await
            {
                return Err(err.into());
            }
        }
        self.debugger_on(&link, tab, local, None, "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }), limit).await?;
        let keep_open = options.keep_open;
        let narrowed = rules(&options).is_some();
        let committed_url = url.clone();
        let published_epoch = {
            let mut st = self.st();
            if !st.is_current_link(&link) {
                return Err(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into()).into());
            }
            if let Some(block) = reconnect::check_reconnect_publish(&st, &link, tab, &target_id, reconnect_check, already_attached, take_back_gen) {
                drop(st);
                return Err(block.apply(self, &link, tab, local).into());
            }
            let attachment_epoch = st.next_epoch();
            let chosen = match chosen {
                Some(ChosenId::Reserved(claim)) => Some(ChosenId::Reserved(claim)),
                other => st.tabs.get(&tab).and_then(Tab::chosen).map(|s| ChosenId::Unreserved(s.to_string())).or(other),
            };
            let claimed_id = chosen.as_ref().and_then(ChosenId::reserved_id).map(str::to_string);
            let key = TabKey { id: tab, link_key: link.key.clone(), target_id: target_id.clone(), chosen };
            let ended_handoffs = match st.tabs.publish_with(key, |previous| {
                // The same page attached again (a renewed debugger) keeps its event stream, driver/CDP handle and state,
                // plus its reattach coordination state so in-flight recovery stays serialized across a mid-action reattach.
                let (events, cdp, reattach_lock, driver, state, busy_keys, warnings) =
                    match previous.filter(|p| p.target_id() == target_id).and_then(Tab::into_extension_parts) {
                        Some(p) => (p.ext.events, p.ext.cdp, p.ext.reattach_lock, p.driver, p.state, p.busy_keys, p.warnings),
                        None => (broadcast::channel(EVENT_BUFFER).0, None, Arc::new(tokio::sync::Mutex::new(())), None, state.unwrap_or_default(), HashSet::new(), Vec::new()),
                    };
                let mut ext = crate::relay::ExtensionTab::new(events, cdp);
                ext.reattach_lock = reattach_lock;
                TabInit {
                    url,
                    title,
                    owner,
                    options,
                    opener,
                    state,
                    busy_keys,
                    warnings,
                    created_at,
                    attachment_epoch,
                    nav_seq: 0,
                    main_frame: Some(target_id.clone()),
                    last_used: Instant::now(),
                    last_used_at: browse_core::time::now_iso(),
                    fresh_popup,
                    driver,
                    transport: crate::relay::TabTransport::Extension(Box::new(ext)),
                }
            }) {
                Ok(ended) => ended,
                Err(err) => {
                    drop(st);
                    return Err(match err {
                        PublishError::Tombstoned => reconnect::ReconnectCancelled(tab).into(),
                        PublishError::ChosenLost => crate::relay::chosen_lost_error(claimed_id.as_deref().unwrap_or_default()),
                    });
                }
            };
            for mut handoff in ended_handoffs {
                if let Some(done) = handoff.done.take() {
                    let _ = done.send("closed");
                }
            }
            attachment_epoch
        };
        self.schedule_persist();
        self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": true }));
        // The extension runs its own idle cleanup, so it needs the same exemption the relay has. Always send the
        // current value to an extension that knows keep-open: it keeps the flag per tracked tab, and a tab it released
        // stays tracked, so a stale true would otherwise never be cleared (sending false is harmless when untracked).
        // An extension that can't hold a tab gets a warning instead: the tab still opens, and keepOpen only exempts it from explicit `tabs close --idleMinutes`.
        // The warning is for a tab the agent just opened: an attach that reattaches an existing tab (a reconnect, a
        // renewed debugger, a relay restart reclaiming it) must not tell it again.
        if link.keeps_open() {
            self.ext_best_effort_on(&link, tab, local, "tabs.keepOpen", json!({ "keepOpen": keep_open }));
        } else if keep_open && !is_reattached {
            self.warn_keep_open_unavailable(tab, &link);
        }
        if self.st().is_current_link(&link) {
            self.refresh_presentation(tab, true);
            if is_reattach && real_url(&committed_url) {
                self.check_committed_url(tab, &committed_url);
            }
            // The main frame is taken to be the target's, which a prerendered page swapped in before the takeover
            // (issue #960) makes wrong: a tab with an allowlist asks for it once. A tab taken over at startup was never
            // judged here, whoever owns it, so its page is judged now.
            if is_reattached && narrowed {
                self.look_up_main_frame(&link, tab, local, published_epoch, (!is_reattach).then(|| committed_url.clone()));
            }
        }
        rlog!("target.attached", tabId = tab, owner = owner.name());
        Ok(tab)
    }

    /// Tells what listens to a tab's events that its debugger is being attached again: the new attachment starts with
    /// no domains enabled, so a network or console capture would otherwise stay active and silently see nothing.
    fn announce_reattach(&self, link: &Arc<Link>, tab: i64) {
        let st = self.st();
        if !st.is_current_link(link) {
            return;
        }
        let Some(ext) = st.tabs.get(&tab).and_then(Tab::extension) else { return };
        let event = browse_cdp::CdpEvent { method: browse_cdp::DEBUGGER_REATTACHED.into(), params: json!({}), session_id: None };
        let _ = ext.events.send(event);
    }

    /// Who owned a tab before it was announced again: the same browser's reconnect, or (only for a tab the extension
    /// says an agent opened) the previous relay's tab registry.
    fn restored_owner(&self, link: &Arc<Link>, target_id: &str, reclaim_held: bool) -> anyhow::Result<Option<PriorTab>> {
        let st = self.st();
        if !st.is_current_link(link) {
            return Err(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into()).into());
        }
        if let Some(known) = st.tabs.reconnect_owner(&link.key, target_id) {
            return Ok(Some(PriorTab::from_known(known.clone())));
        }
        let Some(held) = st.tabs.restorable(&link.key, target_id).filter(|r| r.lent || reclaim_held) else {
            return Ok(None);
        };
        if held.lent {
            // Still the user's tab: it only keeps the allowlist an agent narrowed it to (`tabs restrict`), so a relay
            // restart doesn't let it load any site again while it stays lent.
            let options = TabOptions { allowed_origins: held.options.allowed_origins.clone(), ..TabOptions::default() };
            return Ok(Some(PriorTab { options, created_at: held.created_at.clone(), ..PriorTab::new(Owner::User) }));
        }
        Ok(Some(PriorTab {
            owner: Owner::Relay,
            options: held.options.clone(),
            opener: held.opener,
            state: None,
            created_at: held.created_at.clone(),
            chosen: held.chosen.clone(),
        }))
    }

    /// Forgets a tab: its events end, handoffs on it are cancelled, and the extension (when told) clears what it shows.
    pub fn remove_tab(self: &Arc<Self>, tab: i64, options: Release, reason: &str) {
        self.remove_tab_inner(None, None, None, tab, options, reason);
    }

    /// Like [`Self::remove_tab`], removing only while `link` is still the active connection under the same lock.
    pub(crate) fn remove_tab_on(self: &Arc<Self>, link: &Arc<Link>, tab: i64, options: Release, reason: &str) {
        self.remove_tab_inner(Some(link), None, None, tab, options, reason);
    }

    fn remove_tab_inner(self: &Arc<Self>, expected: Option<&Arc<Link>>, expected_token: Option<u64>, expected_close: Option<CloseToken>, tab: i64, options: Release, reason: &str) -> bool {
        let (removed, handoff_done, target, dropped_away) = {
            let mut st = self.st();
            if expected.is_some_and(|link| !st.is_current_link(link)) {
                return false;
            }
            if expected_close.is_some_and(|token| !st.tabs.is_closing_with(tab, token)) {
                return false;
            }
            if let Some(token) = expected_token
                && (st.tabs.has_handoff(tab)
                    || st.tabs.get(&tab).and_then(Tab::extension).is_none_or(|ext| ext.attach.reattaching_token() != Some(token)))
            {
                return false;
            }
            let direct = tab >= DIRECT_TAB_BASE || st.tabs.get(&tab).is_some_and(Tab::is_direct);
            let target = if options.update_extension && !direct {
                match expected {
                    Some(link) => st.local_tab_for(link, tab).map(|local| (link.clone(), local)),
                    None => st.browser_tab(tab),
                }
            } else {
                None
            };
            let (removed, handoff_done) = remove_tab_locked(&mut st, tab, reason);
            let dropped_away = expected
                .filter(|_| removed.is_none() && expected_token.is_none() && expected_close.is_none())
                .and_then(|link| st.tabs.remove_reconnect_tab(&link.key, tab));
            (removed, handoff_done, target, dropped_away)
        };
        if let Some(known) = dropped_away {
            self.finish_remove_away(tab, known, target, options, reason);
        } else {
            self.finish_remove_tab(tab, removed, handoff_done, target, options, reason);
        }
        true
    }

    pub(crate) fn finish_remove_tab(
        self: &Arc<Self>,
        tab: i64,
        removed: Option<Tab>,
        handoff_done: Option<oneshot::Sender<&'static str>>,
        target: Option<(Arc<Link>, i64)>,
        options: Release,
        reason: &str,
    ) {
        if let Some(done) = handoff_done { let _ = done.send("closed"); }
        if options.update_extension && let Some((link, local)) = target {
            self.ext_best_effort_on(&link, tab, local, "pageStatus.clear", json!({}));
            let relay_owned = removed.as_ref().is_some_and(|t| t.owner == Owner::Relay);
            if !(options.released_by_user && relay_owned) {
                self.ext_best_effort_on(&link, tab, local, "tabs.ungroup", json!({}));
            }
            self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": false }));
        }
        if let Some(removed) = removed {
            rlog!("target.detached", tabId = tab, reason = reason, owner = removed.owner.name());
            self.schedule_persist();
        }
    }

    /// Chrome says a tab it never reported closed is gone: drop it, failing what still waits on it.
    pub(crate) fn forget_missing_tab_on(self: &Arc<Self>, link: &Arc<Link>, expected_close: Option<CloseToken>, expected_target: Option<&str>, tab: i64, method: &str) {
        self.forget_missing_tab_inner(link, expected_close, expected_target, None, tab, method);
    }

    pub(crate) fn forget_missing_tab_fenced(self: &Arc<Self>, link: &Arc<Link>, tab: i64, local: i64, attachment_epoch: u64, method: &str) -> bool {
        self.forget_missing_tab_inner(link, None, None, Some((local, attachment_epoch)), tab, method)
    }

    fn forget_missing_tab_inner(self: &Arc<Self>, expected: &Arc<Link>, expected_close: Option<CloseToken>, expected_target: Option<&str>, expected_epoch: Option<(i64, u64)>, tab: i64, method: &str) -> bool {
        let (removed, handoff_done, target) = {
            let mut st = self.st();
            if !st.is_current_link(expected) || expected_close.is_some_and(|token| !st.tabs.is_closing_with(tab, token)) {
                return false;
            }
            let Some(entry) = st.tabs.get(&tab) else { return false };
            if expected_target.is_some_and(|id| entry.target_id() != id) { return false; }
            if let Some((local, attachment_epoch)) = expected_epoch {
                let same_tab = st.browser_tab(tab).is_some_and(|(l, loc)| Arc::ptr_eq(&l, expected) && loc == local);
                if !same_tab || entry.attachment_epoch != attachment_epoch { return false; }
            }
            let target = st.local_tab_for(expected, tab).map(|local| (expected.clone(), local));
            let (removed, handoff_done) = remove_tab_locked(&mut st, tab, "target-missing");
            (removed, handoff_done, target)
        };
        rlog!("target.gone", tabId = tab, method = method);
        self.finish_remove_tab(tab, removed, handoff_done, target.clone(), Release { update_extension: true, gone: true, ..Release::default() }, "target-missing");
        if let Some((link, local)) = target {
            link.reject_tab(local, CloseCause::TargetClosed, &format!("Target closed: tab {tab} no longer exists"));
        }
        true
    }

    /// The user takes a tab back with the toolbar button: the debugger lets go and the tab stays open as theirs, even
    /// one an agent opened (`takenBack`; an older extension ignores it and closes an agent's tab).
    pub async fn take_back_tab(self: &Arc<Self>, tab: i64) -> anyhow::Result<()> {
        self.take_back_tab_inner(None, tab, None).await
    }

    /// The relay is done with a tab: the debugger lets go, a lent tab is the user's again and an agent's tab closes.
    pub async fn detach_tab(self: &Arc<Self>, tab: i64, reason: &str) -> anyhow::Result<()> {
        self.ext_tab(tab, "debugger.detach", json!({})).await?;
        self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, reason);
        Ok(())
    }

    /// The browser window each of `tabs` is in now, by relay tab id: from extensions that can say
    /// (CAPABILITY_TAB_WINDOWS), and from directly driven browsers (their `target_windows`). A browser that doesn't
    /// answer in time leaves its tabs out.
    pub async fn tab_windows(&self, tabs: &[i64]) -> HashMap<i64, i64> {
        let mut windows: HashMap<i64, i64> = self
            .ask_tabs(tabs, CAPABILITY_TAB_WINDOWS, "tabs.windows", "windows")
            .await
            .into_iter()
            .filter_map(|(tab, window)| window.as_i64().map(|window| (tab, window)))
            .collect();
        let mut by_entry: HashMap<String, DirectEntryTabs> = HashMap::new();
        {
            let st = self.st();
            for &tab in tabs {
                let Some(entry) = st.tabs.get(&tab) else { continue };
                let Some(direct) = entry.direct() else { continue };
                by_entry
                    .entry(direct.entry.key.clone())
                    .or_insert_with(|| (direct.entry.clone(), Vec::new()))
                    .1
                    .push((tab, TargetId::from(entry.target_id())));
            }
        }
        let asks = by_entry.into_values().map(|(entry, tabs)| async move {
            let targets: Vec<TargetId> = tabs.iter().map(|(_, target)| target.clone()).collect();
            let found = crate::drivers::direct_target_windows(&entry, &targets).await.unwrap_or_default();
            tabs.into_iter()
                .filter_map(|(tab, target)| found.get(&target).map(|window| (tab, entry.window_id(window))))
                .collect::<Vec<_>>()
        });
        windows.extend(futures_util::future::join_all(asks).await.into_iter().flatten());
        windows
    }

    /// The url and title Chrome's tab list shows for each of `tabs`, from extensions that can say
    /// (CAPABILITY_TAB_PAGES), by relay tab id: for a tab whose debugger is detached (a password manager's prompt
    /// during a handoff), where CDP can't answer. A tab on a page the extension doesn't report is left out.
    pub async fn tab_pages(&self, tabs: &[i64]) -> HashMap<i64, (String, String)> {
        self.ask_tabs(tabs, CAPABILITY_TAB_PAGES, "tabs.pages", "pages")
            .await
            .into_iter()
            .filter_map(|(tab, page)| {
                let url = page.get("url").and_then(Value::as_str).filter(|url| !url.is_empty())?;
                Some((tab, (url.to_string(), page.get("title").and_then(Value::as_str).unwrap_or_default().to_string())))
            })
            .collect()
    }

    /// Asks each browser that supports `capability` about its tabs among `tabs` with `method`, and returns each tab's
    /// entry in the answer's `field` (keyed by the browser's own tab id). A browser that doesn't answer in time leaves
    /// its tabs out.
    async fn ask_tabs(&self, tabs: &[i64], capability: &str, method: &'static str, field: &'static str) -> Vec<(i64, Value)> {
        let mut by_link: HashMap<String, LinkTabs> = HashMap::new();
        {
            let st = self.st();
            for &tab in tabs {
                if let Some((link, local)) = st.browser_tab(tab)
                    && link.supports(capability)
                {
                    by_link.entry(link.key.clone()).or_insert_with(|| (link.clone(), Vec::new())).1.push((tab, local));
                }
            }
        }
        let asks = by_link.into_values().map(|(link, tabs)| async move {
            let locals: Vec<i64> = tabs.iter().map(|(_, local)| *local).collect();
            let answer = tokio::time::timeout(Duration::from_secs(2), link.call(method, json!({ "tabIds": locals }), None)).await;
            let found = match answer {
                Ok(Ok(answer)) => answer.get(field).cloned().unwrap_or_default(),
                _ => Value::Null,
            };
            tabs.into_iter()
                .filter_map(|(tab, local)| found.get(local.to_string()).cloned().map(|value| (tab, value)))
                .collect::<Vec<_>>()
        });
        futures_util::future::join_all(asks).await.into_iter().flatten().collect()
    }

    /// The browser's own ids of `link`'s open tabs labelled `group` (agent tabs and lent ones), for a new tab with that
    /// label to open beside them.
    fn label_tabs(&self, link: &Arc<Link>, group: Option<&str>) -> Vec<i64> {
        let Some(group) = group else { return Vec::new() };
        let st = self.st();
        let mut ids: Vec<i64> = st
            .tabs
            .open_values()
            .filter(|tab| tab.options.group.as_deref() == Some(group))
            .filter_map(|tab| st.browser_tab(tab.id()))
            .filter(|(owner, _)| owner.key == link.key)
            .map(|(_, local)| local)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Opens a background agent tab, attaches it blank, then navigates (so the allowlist sees the real load). A tab
    /// an agent's page opens (`opener`) goes in the opener's browser. A `chosen` id is kept for the tab, so agents can
    /// use it as `tab` while the tab lives.
    pub async fn create_tab(self: &Arc<Self>, url: Option<&str>, options: &TabOptions, opener: Option<i64>, chosen: Option<&str>) -> anyhow::Result<i64> {
        self.create_tab_reserved(url, options, opener, chosen.map(|id| ChosenId::Unreserved(id.to_string()))).await
    }

    pub(crate) async fn create_tab_reserved(self: &Arc<Self>, url: Option<&str>, options: &TabOptions, opener: Option<i64>, chosen: Option<ChosenId>) -> anyhow::Result<i64> {
        let url = url.filter(|u| !u.is_empty()).unwrap_or("about:blank");
        let mut options = Self::normalize_options(options)?;
        if let Some(refusal) = crate::guardrails::guard("Target.createTarget", &json!({ "url": url }), false, &Vec::new) {
            bail!(refusal);
        }
        if let Some(refusal) = self.navigation_refusal(&options, None, "Target.createTarget", url).await {
            bail!(refusal);
        }
        // One tab's request: the tab doesn't keep it, so its popups and later tabs don't open windows of their own.
        let new_window = std::mem::take(&mut options.new_window);
        let window_of = options.window_of.take();
        if new_window && window_of.is_some() {
            bail!("Give newWindow or windowOf, not both.");
        }
        let placed = new_window || window_of.is_some();
        // windowOf names a tab: the new one goes in its browser, beside it.
        let named_tab = match &window_of {
            Some(named) => {
                let tab = match browse_core::tab_argument(&json!(named))? {
                    browse_core::TabArg::Id(tab) => tab,
                    browse_core::TabArg::Chosen(chosen) => self.resolve_chosen_tab(&chosen)?,
                };
                Some((named.to_string(), tab))
            }
            None => None,
        };
        let direct_opener = opener.and_then(|o| self.st().tabs.get(&o).and_then(Tab::direct).map(|d| d.entry.clone()));
        if let Some(entry) = direct_opener {
            let placement = if new_window {
                DirectPlacement::NewWindow
            } else if let Some((named, tab)) = &named_tab {
                match self.direct_tab_of(*tab) {
                    Some((beside, target)) if beside.key == entry.key => DirectPlacement::Beside(TargetId::from(target)),
                    Some(_) => bail!("windowOf: tab {named} is in another browser than {}.", entry.name),
                    None if *tab >= crate::relay::DIRECT_TAB_BASE => bail!("The tab named for the window is gone or in a window tabs can't open in"),
                    None => bail!("windowOf: tab {named} isn't in {}; a tab opened from one of its tabs stays in that browser.", entry.name),
                }
            } else {
                DirectPlacement::Auto
            };
            return self
                .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override())
                .await;
        }
        // windowOf naming a direct tab goes in that tab's browser, beside it.
        if let Some((named, tab)) = &named_tab {
            match self.direct_tab_of(*tab) {
                Some((entry, target)) => {
                    if let Some(wanted) = options.browser.as_deref()
                        && self.st().driver_by_name(wanted).is_none_or(|named| named.key != entry.key)
                    {
                        bail!("windowOf: tab {named} is in another browser than {wanted}.");
                    }
                    return self
                        .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, DirectPlacement::Beside(TargetId::from(target)), crate::settings::agent_window_override())
                        .await;
                }
                None if *tab >= crate::relay::DIRECT_TAB_BASE => bail!("The tab named for the window is gone or in a window tabs can't open in"),
                None => {}
            }
        }
        let beside = match &named_tab {
            Some((named, tab)) => {
                let known = self.st().tabs.is_open(*tab);
                let Some((link, local)) = self.st().browser_tab(*tab).filter(|_| known) else {
                    bail!("windowOf: tab {named} isn't one of your tabs or a lent one; `tabs` lists them.");
                };
                Some((link, local))
            }
            None => None,
        };
        let link = match (opener.and_then(|o| self.st().browser_tab(o)), &beside) {
            (Some((link, _)), _) => link,
            (None, Some((link, _))) => {
                if let Some(wanted) = options.browser.as_deref()
                    && self.st().link_by_name(wanted).is_none_or(|named| named.key != link.key)
                {
                    bail!("windowOf: tab {} is in another browser than {wanted}.", window_of.as_deref().unwrap_or_default());
                }
                link.clone()
            }
            (None, None) => match self.target_for(options.browser.as_deref()).await? {
                crate::browser::BrowserRef::Extension(link) => link,
                crate::browser::BrowserRef::Direct(entry) => {
                    let placement = if new_window { DirectPlacement::NewWindow } else { DirectPlacement::Auto };
                    return self
                        .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override())
                        .await;
                }
            },
        };
        options.browser = None;
        let windows = link.supports(CAPABILITY_TAB_WINDOWS);
        if placed && !windows {
            bail!("The browse extension in {} is too old to choose a tab's window (newWindow, windowOf). Update it (chrome://extensions, Update), then try again; or open the tab without them.", link.name);
        }
        let mut params = json!({ "url": "about:blank", "active": false });
        if options.keep_open && link.keeps_open() {
            params["keepOpen"] = true.into();
        }
        let override_window = crate::settings::agent_window_override();
        // The label's tabs, for the new one to follow; not looked up when nothing would use them.
        let follow = if new_window || beside.is_some() || !windows || override_window.is_some() { Vec::new() } else { self.label_tabs(&link, options.group.as_deref()) };
        place(&mut params, new_window, beside.map(|(_, local)| local), follow, override_window);
        let created = self.ext_link(&link, "tabs.create", params).await?;
        let tab = created.get("tabId").and_then(Value::as_i64).context("tabs.create did not return a tabId")?;
        link.announced.lock().unwrap().insert(tab);
        let attach = Attach::fresh(tab, options.clone(), opener, chosen);
        if let Err(error) = self.setup_tab_on(&link, attach).await {
            rlog!("create.attach-failed", tabId = tab, error = error.to_string());
            let local = {
                let st = self.st();
                (st.is_current_link(&link) && !st.tabs.contains_key(&tab)).then(|| st.local_tab_for(&link, tab)).flatten()
            };
            if let Some(local) = local {
                self.remove_untracked_tab_on(&link, tab, local);
            }
            return Err(error);
        }
        rlog!("tab.created", tabId = tab, group = options.group.clone(), window = created.get("windowId").and_then(Value::as_i64), rule = created.get("rule").and_then(Value::as_str).map(str::to_string));
        if let (Some(group), Some(Value::Array(split))) = (options.group.as_deref(), created.get("windows"))
            && split.len() > 1
        {
            let list = split.iter().filter_map(Value::as_i64).map(|w| w.to_string()).collect::<Vec<_>>().join(", ");
            let into = created.get("windowId").and_then(Value::as_i64).map(|w| format!(" window {w}")).unwrap_or_default();
            if let Some(entry) = self.st().tabs.get_mut(&tab) {
                entry.add_warning(format!("Tabs labelled `{group}` are in several windows ({list}); this one opened in{into}, where the user used one last. If that may be wrong, ask the user which window to use, then open with windowOf set to a tab in it."));
            }
        }
        if url != "about:blank" {
            let events = self.st().tabs.get(&tab).and_then(Tab::extension).map(|e| e.events.subscribe());
            let navigated = self.debugger(tab, None, "Page.navigate", json!({ "url": url }), Some(Duration::from_secs(30))).await;
            match navigated {
                Ok(result) if result.get("errorText").and_then(Value::as_str).is_some_and(|e| !e.is_empty()) => {
                    bail!("Opened tab {tab}, but loading {} failed: {}", short_url(url), result["errorText"].as_str().unwrap_or(""));
                }
                Ok(_) => {
                    if let Some(mut events) = events {
                        let _ = tokio::time::timeout(Duration::from_secs(10), async {
                            while let Ok(event) = events.recv().await {
                                if event.session_id.is_none()
                                    && (event.method == "Page.loadEventFired"
                                        || (event.method == browse_cdp::DEBUGGER_REATTACHED
                                            && self.st().tabs.get(&tab).and_then(Tab::extension).is_some_and(|e| e.attach.is_protected_ui() || e.attach.is_detached())))
                                {
                                    break;
                                }
                            }
                        })
                        .await;
                    }
                    let info = self.debugger(tab, None, "Target.getTargetInfo", json!({}), Some(Duration::from_secs(5))).await.ok();
                    let page_info = match info.as_ref().and_then(target_info) {
                        Some((_, _, url, title)) => Some((url, title)),
                        None => self.tab_pages(&[tab]).await.remove(&tab),
                    };
                    if let Some((url, title)) = page_info {
                        if !url_allowed(&options, &url) {
                            self.debugger_best_effort(tab, None, "Page.navigate", json!({ "url": "about:blank" }));
                        } else if let Some(entry) = self.st().tabs.get_mut(&tab) {
                            entry.set_url(url);
                            entry.title = title;
                        }
                    }
                }
                Err(error) => {
                    rlog!("create.navigate-failed", tabId = tab, error = error.to_string());
                    bail!("Opened tab {tab}, but navigating it failed: {error}");
                }
            }
        }
        Ok(tab)
    }

    /// Closes an agent's tab; a tab the user lent is released to them instead.
    pub async fn close_or_release(self: &Arc<Self>, tab: i64) -> anyhow::Result<&'static str> {
        self.close_or_release_why(tab, "target-closed").await
    }

    /// `close_or_release`, remembering `reason` as why the tab went (`idle` for idle cleanup).
    pub async fn close_or_release_why(self: &Arc<Self>, tab: i64, reason: &str) -> anyhow::Result<&'static str> {
        let (close_token, owner, direct_entry, target_id) = {
            let mut st = self.st();
            let (token, entry) = st.tabs.begin_close(tab).context("That tab isn't attached")?;
            (token, entry.owner, entry.direct().map(|d| d.entry.clone()), entry.target_id().to_string())
        };
        let mut closing = Closing { relay: self, tab, token: close_token, done: false };
        if let Some(entry) = direct_entry {
            let target = browse_core::TargetId::from(target_id);
            if owner == Owner::User {
                let released = tokio::time::timeout(Duration::from_secs(10), entry.driver.release(&target)).await;
                match released {
                    Ok(Ok(())) | Ok(Err(browse_core::DriverError::Closed(_) | browse_core::DriverError::Stale)) => {}
                    Ok(Err(error)) => bail!("Couldn't release tab {tab}: {error}"),
                    Err(_) => bail!("The browser didn't release tab {tab} within 10 s"),
                }
                closing.done = true;
                self.remove_tab_inner(None, None, Some(close_token), tab, Release { gone: true, ..Release::default() }, "released");
                return Ok("released");
            }
            let closed = tokio::time::timeout(Duration::from_secs(10), entry.driver.close(&target)).await;
            match closed {
                Ok(Ok(())) | Ok(Err(browse_core::DriverError::Closed(_) | browse_core::DriverError::Stale)) => {}
                Ok(Err(error)) => bail!("Couldn't close tab {tab}: {error}"),
                Err(_) => bail!("The browser didn't close tab {tab} within 10 s"),
            }
            closing.done = true;
            self.remove_tab_inner(None, None, Some(close_token), tab, Release { gone: true, ..Release::default() }, reason);
            return Ok("closed");
        }
        if owner == Owner::User {
            self.ext_tab_closing(tab, close_token, "debugger.detach", json!({})).await?;
            closing.done = true;
            self.remove_tab_inner(None, None, Some(close_token), tab, Release { update_extension: true, gone: true, ..Release::default() }, "released");
            return Ok("released");
        }
        match self.ext_tab_closing(tab, close_token, "tabs.remove", json!({})).await {
            Ok(_) => {}
            Err(RpcError::Wire { kind: WireError::MissingTab, .. }) => {}
            Err(error) => return Err(error.into()),
        }
        closing.done = true;
        self.remove_tab_inner(None, None, Some(close_token), tab, Release { gone: true, ..Release::default() }, reason);
        Ok("closed")
    }

    /// Why an agent navigation must not go ahead under the tab's allowlist, if it mustn't.
    pub async fn navigation_refusal(&self, options: &TabOptions, tab: Option<i64>, method: &str, url: &str) -> Option<String> {
        let rules = rules(options)?;
        match domain::check_navigation_url(url, &rules).await {
            domain::UrlDecision::Allowed { .. } => None,
            domain::UrlDecision::Refused(reason) => {
                rlog!("allowlist.refused", tabId = tab, method = method, reason = reason.clone());
                let which = tab.map(|t| format!("tab {t}")).unwrap_or_else(|| "the new tab".into());
                Some(format!(
                    "browse blocked {method}: {which} has a domain allowlist and {reason}. Ask the user before going elsewhere: a wider allowlist means opening a new tab with it (navigate with allowedOrigins)."
                ))
            }
        }
    }

    /// The toolbar button: complete a handoff, stop an agent and take the tab back, or lend the tab.
    pub async fn toolbar_clicked(self: &Arc<Self>, tab: i64) {
        self.toolbar_clicked_with(None, tab, reconnect::ToolbarIntent::Toggle).await;
    }

    /// A tab an agent's page opened (target=_blank, window.open) is an agent tab too, with the opener's options
    /// (group, allowlist, read-only). A lent tab's popups count only while an agent works in it.
    pub fn adopt_opened_tab(self: &Arc<Self>, tab: i64, opener: i64) {
        let options = {
            let st = self.st();
            let Some(opener_tab) = st.tabs.get(&opener) else { return };
            if st.tabs.contains_key(&tab) || (opener_tab.owner == Owner::User && !st.tab_busy(opener)) {
                return;
            }
            opener_tab.options.clone()
        };
        rlog!("tab.opened", tabId = tab, openerTabId = opener, group = options.group.clone());
        let relay = self.clone();
        tokio::spawn(async move {
            let link = relay.st().browser_tab(tab);
            if let Some((link, _)) = link {
                link.announced.lock().unwrap().insert(tab);
            }
            for delay in [100u64, 250, 500, 1000, 0] {
                let attach = Attach::popup(tab, options.clone(), opener);
                match relay.setup_tab(attach).await {
                    Ok(_) => break,
                    Err(error) => {
                        let retry = matches!(
                            error.downcast_ref::<RpcError>(),
                            Some(RpcError::Wire { kind: WireError::AlreadyAttached { .. } | WireError::ForeignDebugger, .. })
                        );
                        let message = error.to_string();
                        if !retry || delay == 0 || relay.st().tabs.contains_key(&tab) {
                            rlog!("tab.opened.error", tabId = tab, error = message);
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }
            let url = {
                let st = relay.st();
                // An event may already have decided (the popup's first document was checked), or closed it.
                let Some(popup) = st.tabs.get(&tab).filter(|popup| popup.fresh_popup) else { return };
                popup.url.clone()
            };
            if !url.is_empty() && !url.starts_with("about:") {
                relay.check_committed_url(tab, &url);
                return;
            }
            // A popup attaches before its first navigation commits. A disallowed commit in the gap between setup_tab's
            // snapshot and the tab being in st.tabs never reached observe_navigation, so ask again now that it would.
            let info = relay.debugger(tab, None, "Target.getTargetInfo", json!({}), Some(ATTACH_TIMEOUT)).await;
            match info {
                Ok(info) => {
                    let current = target_info(&info).map(|(_, _, url, _)| url).unwrap_or_default();
                    let mut documents: Vec<String> = Vec::new();
                    {
                        let mut st = relay.st();
                        let Some(entry) = st.tabs.get_open_mut(tab) else { return };
                        if !entry.fresh_popup {
                            return;
                        }
                        // An event during the query can set the stored URL (a title change, a history.replaceState)
                        // without it ever being checked, so it is a document too: check both when they differ.
                        if real_url(&current) && (entry.url == url || !real_url(&entry.url)) {
                            entry.set_url(current.clone());
                        }
                        if real_url(&entry.url) {
                            documents.push(entry.url.clone());
                        }
                        if real_url(&current) && current != entry.url {
                            documents.push(current);
                        }
                    }
                    for document in documents {
                        relay.check_committed_url(tab, &document);
                    }
                }
                Err(error) => {
                    if relay.enforced(tab).is_some() {
                        relay.close_unverified_popup(tab, &error.to_string());
                    }
                }
            }
        });
    }

    /// A `debugger.detached` from the extension.
    pub async fn debugger_detached(self: &Arc<Self>, link: &Arc<Link>, tab: i64, params: &Value) {
        if let Some(child) = params.get("sessionId").and_then(Value::as_str) {
            let mut st = self.st();
            if !st.is_current_link(link) {
                return;
            }
            if let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) {
                ext.children.remove(child);
                ext.suppressed.remove(child);
            }
            return;
        }
        let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
        {
            let st = self.st();
            let away_release = reason == "canceled_by_user" && st.tabs.reconnect_owner_by_tab(tab).is_some_and(|k| k.browser == link.key);
            if !st.is_current_link(link) || (!st.tabs.is_open(tab) && !away_release) {
                return;
            }
        }
        match reason {
            "target_closed" => {
                let renewed = params.get("reattached") == Some(&Value::Bool(true));
                let blocked = params.get("blocked") == Some(&Value::Bool(true));
                let protected_ui = params.get("protectedUi") == Some(&Value::Bool(true));
                let mark_detached = |relay: &Relay| -> Option<bool> {
                    let mut st = relay.st();
                    if !st.is_current_link(link) {
                        return None;
                    }
                    let in_handoff = st.tabs.has_handoff(tab);
                    if let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) {
                        let cause = if protected_ui {
                            let ext_id = resolve_ext_id(params.get("extId").and_then(Value::as_str), &ext.passive_frames);
                            DetachCause::Blocked(BlockCause::ProtectedUi { ext_id })
                        } else {
                            DetachCause::Transient
                        };
                        let effect = ext.apply_attach(AttachEvent::Detached(cause));
                        log_attach_effect(tab, effect, None, Some("debugger.detached"), "");
                        ext.children.clear();
                        ext.suppressed.clear();
                        ext.passive_frames.clear();
                        ext.child_frames.clear();
                    }
                    Some(in_handoff)
                };
                if renewed {
                    let Some(in_handoff) = mark_detached(self) else { return };
                    if in_handoff {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                    rlog!("debugger.renewed", tabId = tab);
                    self.reattach(Some(link), tab, true, false).await;
                    return;
                }
                if blocked || self.st().tabs.has_handoff(tab) {
                    let Some(in_handoff) = mark_detached(self) else { return };
                    if in_handoff {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                    rlog!("debugger.detached.kept", tabId = tab, reason = if protected_ui { "protected-ui" } else { "blocked" });
                } else {
                    // Older extension or bare target_closed: probe briefly in case the debugger is still alive or blocked.
                    for delay in [50u64, 100, 150] {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        let local = {
                            let st = self.st();
                            if !st.is_current_link(link) {
                                return;
                            }
                            if st.tabs.has_handoff(tab) {
                                drop(st);
                                if mark_detached(self).is_some() {
                                    rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                                }
                                return;
                            }
                            let Some(local) = st.local_tab_for(link, tab) else { return };
                            local
                        };
                        match self.debugger_on(link, tab, local, None, "Target.getTargetInfo", json!({}), Some(INVENTORY_TIMEOUT)).await {
                            Ok(_) => return,
                            // Keep the tab, and keep attaching again in the background until the popup goes.
                            Err(RpcError::Wire { kind: WireError::ProtectedUi { .. }, .. }) => {
                                rlog!("debugger.detached.kept", tabId = tab, reason = "protected-ui");
                                break;
                            }
                            Err(RpcError::Wire { kind: WireError::Unattachable { .. }, .. }) => break,
                            Err(_) => {
                                let st = self.st();
                                if !st.is_current_link(link) || !st.tabs.contains_key(&tab) {
                                    return;
                                }
                            }
                        }
                    }
                    let Some(in_handoff) = mark_detached(self) else { return };
                    if in_handoff {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                }
                self.reattach(Some(link), tab, false, true).await;
            }
            "canceled_by_user" => {
                let message = "The user dismissed the browser's debugging bar, which detached browse from their tabs, so this was stopped. Ask the user how to continue.";
                let own = crate::serve::CALL.try_with(|id| *id).ok();
                {
                    let mut st = self.st();
                    if !st.is_current_link(link) {
                        return;
                    }
                    let picked: Vec<u64> = st.calls.running.iter().filter(|(id, call)| Some(**id) != own && call.tabs.contains(&tab)).map(|(id, _)| *id).collect();
                    st.calls.stop_ids(&picked, message);
                }
                self.remove_tab_on(link, tab, Release { update_extension: true, released_by_user: true, ..Release::default() }, "released-by-user");
            }
            _ => self.remove_tab_on(link, tab, Release { update_extension: true, gone: true, ..Release::default() }, "debugger-detached"),
        }
    }

    async fn refresh_tab_page_info(&self, fence: reconnect::ReattachFence<'_>, tab: i64) {
        if let Some((url, title)) = self.tab_pages(&[tab]).await.remove(&tab) {
            let mut st = self.st();
            if !fence.is_stale(&st, tab) && let Some(entry) = st.tabs.get_mut(&tab) {
                entry.set_url(url);
                entry.title = title;
            }
        }
    }

    /// Refuses a pending command on a recovered tab whose committed URL violated its allowlist (while
    /// `allowlist_violation` is navigating it back to `about:blank`).
    fn ensure_recovered_allowed(&self, tab: i64) -> Result<(), RpcError> {
        let st = self.st();
        let Some(entry) = st.tabs.get(&tab) else {
            return Err(RpcError::Closed { message: "Target closed".into(), cause: CloseCause::TargetClosed, interrupted: false });
        };
        if real_url(&entry.url) && !url_allowed(&entry.options, &entry.url) {
            return Err(RpcError::remote(allowlist_blocked_message(tab, &entry.url)));
        }
        Ok(())
    }

    async fn setup_reattach(self: &Arc<Self>, expected: Option<&Arc<Link>>, attach: &mut Attach) -> anyhow::Result<()> {
        let pinned = if expected.is_none() { self.st().browser_tab(attach.tab).map(|(l, _)| l) } else { None };
        let expected = expected.or(pinned.as_ref());
        if attach.take_back_gen.is_none() && let Some(link) = expected {
            let (revoked, generation) = link.take_back_state(attach.tab);
            if revoked { return Err(reconnect::ReconnectCancelled(attach.tab).into()); }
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

    fn mark_attach_blocked(&self, fence: reconnect::ReattachFence<'_>, expected_token: Option<u64>, tab: i64, unattachable: bool, raw_ext: Option<&str>, mark_detached: bool) -> Option<(String, Option<String>)> {
        let mut st = self.st();
        if fence.is_stale(&st, tab) || st.tabs.has_handoff(tab) { return None; }
        let entry = st.tabs.get_mut(&tab)?;
        if let Some(token) = expected_token
            && entry.extension().is_none_or(|ext| ext.attach.reattaching_token() != Some(token))
        {
            return None;
        }
        let url = entry.url.clone();
        let ext_id = entry.extension_mut().and_then(|ext| {
            let cause = if unattachable {
                BlockCause::Unattachable
            } else {
                BlockCause::ProtectedUi { ext_id: resolve_ext_id(raw_ext, &ext.passive_frames) }
            };
            let event = if mark_detached { AttachEvent::Detached(DetachCause::Blocked(cause)) } else { AttachEvent::Blocked(cause) };
            let effect = ext.apply_attach(event);
            log_attach_effect(tab, effect, Some("debugger.attach"), None, &url);
            ext.attach.blocking_ext_id().map(str::to_string)
        });
        Some((url, ext_id))
    }

    /// Single `reattach_lock`-guarded reattach attempt shared by on-demand recovery, explicit eviction,
    /// post-handoff recovery, and each iteration of the background retry loop.
    async fn try_reattach_locked(self: &Arc<Self>, expected: Option<&Arc<Link>>, tab: i64, mode: ReattachMode<'_>) -> ReattachOutcome {
        let expected_token = match mode {
            ReattachMode::Background { token, .. } => Some(token),
            _ => None,
        };
        let lock = {
            let st = self.st();
            if expected.is_some_and(|link| !st.is_current_link(link)) { return ReattachOutcome::Gone; }
            let Some(entry) = st.tabs.get(&tab) else { return ReattachOutcome::Gone };
            let Some(ext) = entry.extension() else { return ReattachOutcome::Ready(false) };
            if expected_token.is_some_and(|t| ext.attach.reattaching_token() != Some(t)) { return ReattachOutcome::Gone; }
            ext.reattach_lock.clone()
        };
        let _guard = lock.lock().await;
        let (pinned_link, expected_epoch, mut attach) = {
            let st = self.st();
            if expected.is_some_and(|link| !st.is_current_link(link)) { return ReattachOutcome::Gone; }
            if st.tabs.has_handoff(tab) { return ReattachOutcome::InHandoff; }
            let Some(entry) = st.tabs.get_open(tab) else { return ReattachOutcome::Gone };
            let Some(ext) = entry.extension() else { return ReattachOutcome::Ready(false) };
            let pinned_link = expected.cloned().or_else(|| st.browser_tab(tab).map(|(l, _)| l));
            let take_back = pinned_link.as_ref().map(|l| l.take_back_state(tab));
            if matches!(take_back, Some((true, _))) { return ReattachOutcome::Gone; }
            let mut attach = match mode {
                ReattachMode::Evict { seen_epoch, budget } => {
                    if entry.options.read_only {
                        return ReattachOutcome::Failed(RpcError::remote(format!("Tab {tab} cannot evict extension UI")));
                    }
                    if !budget.allows(tab) {
                        return ReattachOutcome::Failed(RpcError::protected_ui(crate::relay::protected_ui_message(tab, &entry.url, ext.attach.blocking_ext_id(), NextStep::Retry), false));
                    }
                    if entry.attachment_epoch != seen_epoch {
                        return match ext.attach.block_cause() {
                            Some(BlockCause::ProtectedUi { .. }) => ReattachOutcome::Blocked { unattachable: false, url: entry.url.clone(), ext_id: ext.attach.blocking_ext_id().map(str::to_string) },
                            Some(BlockCause::Unattachable) => ReattachOutcome::Blocked { unattachable: true, url: entry.url.clone(), ext_id: None },
                            None if ext.attach.is_detached() => ReattachOutcome::Failed(RpcError::Wire { message: format!("Tab {tab} debugger is detached"), kind: WireError::NotAttached, origin: ErrorOrigin::Relay }),
                            None => ReattachOutcome::Ready(false),
                        };
                    }
                    if !budget.take(tab) {
                        return ReattachOutcome::BudgetExhausted { url: entry.url.clone() };
                    }
                    Attach::again(entry, false, Some(entry.target_id().to_string())).with_evict(budget.clone())
                }
                ReattachMode::OnDemand | ReattachMode::AfterHandoff => {
                    if !ext.attach.is_detached() { return ReattachOutcome::Ready(false); }
                    Attach::again(entry, false, Some(entry.target_id().to_string()))
                }
                ReattachMode::Background { token, already_attached, check_target } => {
                    if ext.attach.reattaching_token() != Some(token) { return ReattachOutcome::Gone; }
                    Attach::again(entry, already_attached, check_target.then(|| entry.target_id().to_string()))
                }
            };
            attach.take_back_gen = take_back.map(|(_, g)| g);
            (pinned_link, entry.attachment_epoch, attach)
        };
        if matches!(mode, ReattachMode::Evict { .. }) {
            rlog!("debugger.evict_reattach", tabId = tab);
        }
        let error = match self.setup_reattach(pinned_link.as_ref(), &mut attach).await {
            Ok(()) => return ReattachOutcome::Ready(true),
            Err(error) if error.is::<reconnect::ReconnectCancelled>() => return ReattachOutcome::Gone,
            Err(error) => error,
        };
        let fence = reconnect::ReattachFence { link: pinned_link.as_ref(), take_back_gen: attach.take_back_gen, epoch: expected_epoch };
        {
            let st = self.st();
            if fence.is_stale(&st, tab) { return ReattachOutcome::Gone; }
            if st.tabs.has_handoff(tab) { return ReattachOutcome::InHandoff; }
            if let Some(token) = expected_token
                && st.tabs.get(&tab).and_then(Tab::extension).is_none_or(|ext| ext.attach.reattaching_token() != Some(token))
            {
                return ReattachOutcome::Gone;
            }
        }
        let blocked = match classify_reattach_failure(&error) {
            DebuggerFailure::ProtectedUi { already_attached, ext_id } => Some((false, already_attached, ext_id)),
            DebuggerFailure::Unattachable { already_attached } => Some((true, already_attached, None)),
            _ => None,
        };
        let Some((unattachable, already_attached, raw_ext)) = blocked else {
            return ReattachOutcome::Failed(error.downcast::<RpcError>().unwrap_or_else(|e| RpcError::remote(e.to_string())));
        };
        let still_attached = attach.already_attached || already_attached;
        if matches!(mode, ReattachMode::OnDemand) {
            self.refresh_tab_page_info(fence, tab).await;
            let url = {
                let st = self.st();
                if fence.is_stale(&st, tab) { return ReattachOutcome::Gone; }
                if st.tabs.has_handoff(tab) { return ReattachOutcome::InHandoff; }
                st.tabs.get(&tab).map(|e| e.url.clone()).unwrap_or_default()
            };
            if real_url(&url) && !self.check_committed_url(tab, &url) {
                return ReattachOutcome::Failed(RpcError::remote(allowlist_blocked_message(tab, &url)));
            }
        }
        let Some((url, ext_id)) = self.mark_attach_blocked(fence, expected_token, tab, unattachable, raw_ext.as_deref(), !still_attached) else {
            return ReattachOutcome::Gone;
        };
        ReattachOutcome::Blocked { unattachable, url, ext_id }
    }

    fn blocked_rpc_error(tab: i64, unattachable: bool, url: &str, ext_id: Option<&str>) -> RpcError {
        if unattachable {
            RpcError::unattachable(crate::relay::unattachable_message(tab, url), false)
        } else {
            RpcError::protected_ui(crate::relay::protected_ui_message(tab, url, ext_id, NextStep::Retry), false)
        }
    }

    /// Single non-evicting reattach attempt for an on-demand command on a detached tab.
    pub(crate) async fn try_reattach_now(self: &Arc<Self>, tab: i64) -> Result<(), RpcError> {
        match self.try_reattach_locked(None, tab, ReattachMode::OnDemand).await {
            ReattachOutcome::Ready(reattached) => {
                if reattached { rlog!("debugger.reattached", tabId = tab, on = "demand"); }
                self.ensure_recovered_allowed(tab)
            }
            ReattachOutcome::InHandoff => Err(RpcError::protected_ui(self.protected_ui_message_for(tab, NextStep::Retry), false)),
            ReattachOutcome::Gone => Err(RpcError::Closed { message: "Target closed".into(), cause: CloseCause::TargetClosed, interrupted: false }),
            ReattachOutcome::Blocked { unattachable, url, ext_id } => Err(Self::blocked_rpc_error(tab, unattachable, &url, ext_id.as_deref())),
            ReattachOutcome::BudgetExhausted { url } => Err(RpcError::protected_ui(crate::cdp::reopening_message(tab, &url, NextStep::Retry), false)),
            ReattachOutcome::Failed(err) => Err(err),
        }
    }

    /// Explicitly evicts foreign extension UI in `tab` and reattaches CDP under `budget`.
    pub(crate) async fn evict_and_reattach(self: &Arc<Self>, tab: i64, seen_epoch: u64, budget: &EvictionBudget, next: NextStep) -> anyhow::Result<()> {
        match self.try_reattach_locked(None, tab, ReattachMode::Evict { seen_epoch, budget }).await {
            ReattachOutcome::Ready(_) => Ok(self.ensure_recovered_allowed(tab)?),
            ReattachOutcome::InHandoff => bail!("Tab {tab} is waiting on a handoff"),
            ReattachOutcome::Gone => bail!("Tab {tab} went away"),
            ReattachOutcome::Blocked { unattachable, url, ext_id } => Err(Self::blocked_rpc_error(tab, unattachable, &url, ext_id.as_deref()).into()),
            ReattachOutcome::BudgetExhausted { url } => {
                rlog!("tab.protected_ui_reopens", tabId = tab);
                Err(RpcError::protected_ui(crate::cdp::reopening_message(tab, &url, next), false).into())
            }
            ReattachOutcome::Failed(err) => Err(err.into()),
        }
    }

    /// Retries non-evicting reattach in the background until the popup clears, a handoff starts, or the tab closes.
    async fn reattach(self: &Arc<Self>, expected: Option<&Arc<Link>>, tab: i64, mut already_attached: bool, check_target: bool) {
        let token = {
            let mut st = self.st();
            if expected.is_some_and(|link| !st.is_current_link(link)) || st.tabs.has_handoff(tab) {
                return;
            }
            let token = st.next_epoch();
            let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) else { return };
            ext.apply_attach(AttachEvent::ReattachStarted(token));
            if ext.attach.reattaching_token() != Some(token) { return; }
            token
        };
        let _guard = ReattachingGuard { relay: self.clone(), link: expected.cloned(), tab, token };
        let deadline = Instant::now() + Duration::from_secs(10 * 60);
        loop {
            match self.try_reattach_locked(expected, tab, ReattachMode::Background { token, already_attached, check_target }).await {
                ReattachOutcome::Ready(reattached) => {
                    if reattached { rlog!("debugger.reattached", tabId = tab); }
                    return;
                }
                ReattachOutcome::InHandoff | ReattachOutcome::Gone | ReattachOutcome::BudgetExhausted { .. } => return,
                ReattachOutcome::Blocked { .. } if Instant::now() < deadline => {
                    already_attached = false;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                ReattachOutcome::Blocked { .. } | ReattachOutcome::Failed(_) => {
                    if self.remove_tab_inner(expected, Some(token), None, tab, Release { update_extension: true, gone: true, ..Release::default() }, "debugger-detached") {
                        rlog!("debugger.reattach_failed", tabId = tab);
                    }
                    return;
                }
            }
        }
    }

    /// Reattaches a tab detached before or during a handoff; defers to background retries if still blocked.
    pub(crate) async fn reattach_after_handoff(self: &Arc<Self>, tab: i64) {
        match self.try_reattach_locked(None, tab, ReattachMode::AfterHandoff).await {
            ReattachOutcome::Ready(reattached) if reattached => rlog!("debugger.reattached", tabId = tab, after = "handoff"),
            ReattachOutcome::Ready(_) | ReattachOutcome::InHandoff | ReattachOutcome::Gone | ReattachOutcome::BudgetExhausted { .. } => {}
            ReattachOutcome::Blocked { .. } => {
                let relay = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if relay.st().tabs.contains_key(&tab) && !relay.st().tabs.has_handoff(tab) {
                        relay.reattach(None, tab, false, true).await;
                    }
                });
            }
            ReattachOutcome::Failed(error) => {
                rlog!("debugger.reattach_failed", tabId = tab, after = "handoff", error = error.to_string());
                self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, "debugger-detached");
            }
        }
    }
}

pub(crate) fn allowlist_blocked_message(tab: i64, url: &str) -> String {
    format!(
        "Domain allowlist: tab {tab} went to {}, outside its allowlist; browse is sending it back to about:blank. Ask the user before going elsewhere.",
        short_url(url)
    )
}

#[derive(Clone, Copy)]
enum ReattachMode<'a> {
    OnDemand,
    Evict { seen_epoch: u64, budget: &'a EvictionBudget },
    AfterHandoff,
    Background { token: u64, already_attached: bool, check_target: bool },
}

enum ReattachOutcome {
    Ready(bool),
    InHandoff,
    Gone,
    Blocked { unattachable: bool, url: String, ext_id: Option<String> },
    BudgetExhausted { url: String },
    Failed(RpcError),
}

enum DebuggerFailure {
    ProtectedUi { already_attached: bool, ext_id: Option<String> },
    Unattachable { already_attached: bool },
    AlreadyAttached,
    Fatal,
}

fn stale_already_attached(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<RpcError>(),
        Some(
            RpcError::Wire { kind: WireError::ProtectedUi { .. }, origin: ErrorOrigin::Relay, .. }
                | RpcError::Wire { kind: WireError::NotAttached, .. }
        )
    )
}

fn classify_reattach_failure(error: &anyhow::Error) -> DebuggerFailure {
    match error.downcast_ref::<RpcError>() {
        Some(RpcError::Wire { kind: WireError::ProtectedUi { ext_id, .. }, origin, .. }) => {
            DebuggerFailure::ProtectedUi { already_attached: *origin == ErrorOrigin::Relay, ext_id: ext_id.clone() }
        }
        Some(RpcError::Wire { kind: WireError::Unattachable { .. }, origin, .. }) => {
            DebuggerFailure::Unattachable { already_attached: *origin == ErrorOrigin::Relay }
        }
        Some(RpcError::Wire { kind: WireError::AlreadyAttached { .. }, .. }) => DebuggerFailure::AlreadyAttached,
        _ => DebuggerFailure::Fatal,
    }
}


#[cfg(test)]
mod place_tests {
    use super::place;
    use serde_json::{Value, json};

    fn placed(new_window: bool, beside: Option<i64>, follow: Vec<i64>, override_window: Option<&str>) -> Value {
        let mut params = json!({});
        place(&mut params, new_window, beside, follow, override_window);
        params
    }

    #[test]
    fn a_label_follows_its_tabs_whatever_the_setting_says() {
        assert_eq!(placed(false, None, vec![3, 4], None), json!({ "follow": [3, 4] }));
        assert_eq!(placed(false, None, Vec::new(), None), json!({}));
    }

    #[test]
    fn the_relay_override_fixes_placement_so_labels_dont_follow() {
        assert_eq!(placed(false, None, vec![3], Some("separate")), json!({ "window": "separate" }));
        assert_eq!(placed(false, None, vec![3], Some("current")), json!({ "window": "current" }));
    }

    #[test]
    fn an_explicit_window_wins_over_the_label() {
        assert_eq!(placed(true, None, vec![3], None), json!({ "newWindow": true }));
        assert_eq!(placed(false, Some(9), vec![3], None), json!({ "beside": 9 }));
        assert_eq!(placed(false, Some(9), Vec::new(), Some("separate")), json!({ "beside": 9, "window": "separate" }));
    }
}
