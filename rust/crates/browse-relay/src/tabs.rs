//! Attached tabs: attaching one (an agent's new tab, a tab the user lends with the toolbar button, a reconnecting
//! browser's inventory), handling detach/reattach recovery, and letting it go (event observation and allowlist
//! enforcement live in `observe.rs`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use browse_core::{TabOptions, TabState, TargetId};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::domain;
use crate::drivers::DirectPlacement;
use crate::observe::{rules, url_allowed};
use crate::link::{Link, RpcError};
use crate::protocol::{CAPABILITY_TAB_PAGES, CAPABILITY_TAB_RELEASE, CAPABILITY_TAB_WINDOWS};
use crate::relay::{KnownOwner, Owner, Relay, Tab};
use crate::rlog;
use crate::protocol::short_url;

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// The first command to a new background tab: some browsers (Edge especially) start its renderer only when it is
/// shown or after a delay of 9-20 s, and the command waits for it. Long enough for that, still inside navigate's
/// overall limit.
const FRESH_ENABLE_TIMEOUT: Duration = Duration::from_secs(25);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(5);
/// Events a slow subscriber may fall behind by before it skips ahead (RecvError::Lagged). Each holds its CDP params
/// (a screencast frame is a few hundred KB), so this bounds what one stalled reader keeps alive.
const EVENT_BUFFER: usize = 256;
/// How long a reconnecting browser's announced tabs may take before it counts as connected anyway.
const INVENTORY_GRACE: Duration = Duration::from_millis(1500);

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
        chosen: Option<String>,
        fresh_popup: bool,
    },
    /// A tab the user just lent via the toolbar button (never restores prior ownership).
    UserLend,
    /// An already-attached tab announced by a reconnecting extension's inventory.
    Inventory {
        /// Whether the extension reports an agent opened this tab (eligible to reclaim from `restorable`).
        reclaim_held: bool,
    },
    /// Reattaching a known tab (after reconnect or debugger detach) with its prior identity.
    Reattach {
        prior: PriorTab,
        fresh_popup: bool,
        expect_target: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct Attach {
    tab: i64,
    already_attached: bool,
    evict: bool,
    kind: AttachKind,
}

impl Attach {
    fn fresh(tab: i64, options: TabOptions, opener: Option<i64>, chosen: Option<String>) -> Self {
        Self { tab, already_attached: false, evict: false, kind: AttachKind::Fresh { options, opener, chosen, fresh_popup: false } }
    }

    fn popup(tab: i64, options: TabOptions, opener: i64) -> Self {
        Self { tab, already_attached: false, evict: false, kind: AttachKind::Fresh { options, opener: Some(opener), chosen: None, fresh_popup: true } }
    }

    fn user_lend(tab: i64) -> Self {
        Self { tab, already_attached: false, evict: false, kind: AttachKind::UserLend }
    }

    fn inventory(tab: i64, reclaim_held: bool) -> Self {
        Self { tab, already_attached: true, evict: false, kind: AttachKind::Inventory { reclaim_held } }
    }

    fn reattach(tab: i64, prior: PriorTab, already_attached: bool, fresh_popup: bool, expect_target: Option<String>) -> Self {
        Self { tab, already_attached, evict: false, kind: AttachKind::Reattach { prior, fresh_popup, expect_target } }
    }

    pub(crate) fn with_evict(mut self) -> Self {
        self.evict = true;
        self
    }

    /// The same tab again, as it is now (a renewed or lost debugger).
    pub(crate) fn again(tab: &Tab, already_attached: bool, expect_target: Option<String>) -> Self {
        Self::reattach(
            tab.id,
            PriorTab {
                owner: tab.owner,
                options: tab.options.clone(),
                opener: tab.opener,
                state: Some(tab.state.clone()),
                created_at: tab.created_at.clone(),
                chosen: tab.chosen.clone(),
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
    done: bool,
}

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        if !self.done
            && let Some(entry) = self.relay.st().tabs.get_mut(&self.tab)
        {
            entry.closing = false;
        }
    }
}

/// Clears `ext.reattaching` when a background `reattach` loop exits (including on cancel or panic).
struct ReattachingGuard {
    relay: Arc<Relay>,
    tab: i64,
}

impl Drop for ReattachingGuard {
    fn drop(&mut self) {
        let mut st = self.relay.st();
        if let Some(ext) = st.tabs.get_mut(&self.tab).and_then(Tab::extension_mut) {
            ext.reattaching = false;
        }
    }
}

impl Relay {
    /// Attaches the debugger (unless it already is), sets the tab up and publishes it.
    pub(crate) async fn setup_tab(self: &Arc<Self>, attach: Attach) -> anyhow::Result<i64> {
        let tab = attach.tab;
        let already_attached = attach.already_attached;
        let is_reattach = matches!(attach.kind, AttachKind::Reattach { .. });
        let is_reattached = matches!(attach.kind, AttachKind::Inventory { .. } | AttachKind::Reattach { .. });
        let fresh_popup = matches!(attach.kind, AttachKind::Fresh { fresh_popup: true, .. } | AttachKind::Reattach { fresh_popup: true, .. });
        let limit = Some(if matches!(attach.kind, AttachKind::Inventory { .. }) { INVENTORY_TIMEOUT } else { ATTACH_TIMEOUT });
        let link = self.st().browser_tab(tab).map(|(link, _)| link).ok_or_else(|| anyhow!(crate::protocol::NOT_CONNECTED))?;
        if matches!(attach.kind, AttachKind::Reattach { .. }) {
            self.announce_reattach(tab);
        }
        if !already_attached {
            let mut params = if fresh_popup { json!({ "agent": true }) } else { json!({}) };
            if attach.evict {
                params["evict"] = true.into();
            }
            let attached = self.ext_tab(tab, "debugger.attach", params).await?;
            // Only frames the extension says it removed count as a dismissal; an older extension that doesn't say
            // (no `evicted`) counts as none, so an Escape still reaches the page.
            if attach.evict && attached.get("evicted").and_then(Value::as_u64).is_some_and(|n| n > 0) {
                browse_core::note_protected_ui_evicted(tab);
            }
        }
        let enable_limit = if matches!(attach.kind, AttachKind::Fresh { .. }) { Some(FRESH_ENABLE_TIMEOUT) } else { limit };
        self.debugger(tab, None, "Page.enable", json!({}), enable_limit).await?;
        if let Err(RpcError::Timeout(message)) = self.debugger(tab, None, "Emulation.setFocusEmulationEnabled", json!({ "enabled": false }), limit).await {
            bail!(message);
        }
        let info = self.debugger(tab, None, "Target.getTargetInfo", json!({}), limit).await?;
        let (target_id, _, url, title) = target_info(&info).context("Target.getTargetInfo did not return targetInfo")?;
        if let AttachKind::Reattach { expect_target: Some(expected), .. } = &attach.kind
            && expected != &target_id
        {
            if !already_attached {
                self.ext_best_effort(tab, "debugger.detach", json!({}));
            }
            bail!("Tab {tab} shows another page now");
        }
        let (reclaimed, prior) = match attach.kind {
            AttachKind::Inventory { reclaim_held } => self
                .restored_owner(&link, &target_id, reclaim_held)
                .map_or_else(|| (false, PriorTab::new(Owner::User)), |prior| (true, prior)),
            AttachKind::Fresh { options, opener, chosen, .. } => (false, PriorTab { options, opener, chosen, ..PriorTab::new(Owner::Relay) }),
            AttachKind::UserLend => (false, PriorTab::new(Owner::User)),
            AttachKind::Reattach { prior, .. } => (false, prior),
        };
        let PriorTab { mut owner, mut options, opener, state, created_at, chosen } = prior;
        if reclaimed && owner == Owner::Relay && !url_allowed(&options, &url) {
            rlog!("allowlist.reclaim-refused", tabId = tab);
            self.debugger_best_effort(tab, None, "Page.navigate", json!({ "url": "about:blank" }));
            owner = Owner::User;
            options = TabOptions::default();
        }
        if is_reattached || already_attached {
            // The extension may have kept its attachment (an "already attached" answer after a popup, or a worker
            // restart), and Chrome doesn't announce the frames it already auto-attached there, so cross-origin
            // iframes went missing. Turning auto-attach off detaches them; turning it on announces them again.
            if let Err(RpcError::Timeout(message)) =
                self.debugger(tab, None, "Target.setAutoAttach", json!({ "autoAttach": false, "waitForDebuggerOnStart": false }), limit).await
            {
                bail!(message);
            }
        }
        self.debugger(tab, None, "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }), limit).await?;
        let keep_open = options.keep_open;
        let narrowed = rules(&options).is_some();
        let committed_url = url.clone();
        {
            let mut st = self.st();
            let previous = st.tabs.remove(&tab);
            if let Some(previous) = &previous
                && previous.target_id != target_id
                && let Some(mut handoff) = st.handoffs.remove(&tab)
            {
                handoff.done.take().map(|done| done.send("closed"));
            }
            let kept_chosen = previous.as_ref().and_then(|t| t.chosen.clone());
            // The same page attached again (a renewed debugger) keeps its event stream, driver/CDP handle and state,
            // plus its reattach coordination state so in-flight recovery stays serialized across a mid-action reattach.
            let (events, cdp, reattaching, reattach_lock, reattach_epoch, driver, state, busy_keys, warnings) =
                match previous.filter(|p| p.target_id == target_id) {
                    Some(Tab { transport: crate::relay::TabTransport::Extension(ext), driver, state, busy_keys, warnings, .. }) => (
                        ext.events,
                        ext.cdp,
                        ext.reattaching,
                        ext.reattach_lock,
                        ext.reattach_epoch.wrapping_add(1),
                        driver,
                        state,
                        busy_keys,
                        warnings,
                    ),
                    _ => (
                        broadcast::channel(EVENT_BUFFER).0,
                        None,
                        false,
                        Arc::new(tokio::sync::Mutex::new(())),
                        0,
                        None,
                        state.unwrap_or_default(),
                        HashSet::new(),
                        Vec::new(),
                    ),
                };
            let mut ext = crate::relay::ExtensionTab::new(events, cdp);
            ext.reattaching = reattaching;
            ext.reattach_lock = reattach_lock;
            ext.reattach_epoch = reattach_epoch;
            let attachment_epoch = st.next_epoch();
            st.tabs.insert(
                tab,
                Tab {
                    id: tab,
                    link_key: link.key.clone(),
                    target_id: target_id.clone(),
                    url,
                    title,
                    owner,
                    chosen: kept_chosen.or(chosen),
                    options,
                    opener,
                    state,
                    busy_keys,
                    warnings,
                    created_at,
                    crashed: false,
                    attachment_epoch,
                    nav_seq: 0,
                    main_frame: Some(target_id.clone()),
                    last_used: Instant::now(),
                    last_used_at: browse_core::time::now_iso(),
                    fresh_popup,
                    closing: false,
                    driver,
                    transport: crate::relay::TabTransport::Extension(Box::new(ext)),
                },
            );
            st.reconnect_owners.remove(&target_id);
            st.restorable.remove(&target_id);
        }
        self.schedule_persist();
        self.ext_best_effort(tab, "action.setAttached", json!({ "attached": true }));
        // The extension runs its own idle cleanup, so it needs the same exemption the relay has. Always send the
        // current value to an extension that knows keep-open: it keeps the flag per tracked tab, and a tab it released
        // stays tracked, so a stale true would otherwise never be cleared (sending false is harmless when untracked).
        // An extension that can't hold a tab gets a warning instead: the tab still opens, and keepOpen only exempts it from explicit `tabs close --idleMinutes`.
        // The warning is for a tab the agent just opened: an attach that reattaches an existing tab (a reconnect, a
        // renewed debugger, a relay restart reclaiming it) must not tell it again.
        if link.keeps_open() {
            self.ext_best_effort(tab, "tabs.keepOpen", json!({ "keepOpen": keep_open }));
        } else if keep_open && !is_reattached {
            self.warn_keep_open_unavailable(tab, &link);
        }
        self.refresh_presentation(tab, true);
        if is_reattach && real_url(&committed_url) {
            self.check_committed_url(tab, &committed_url);
        }
        // The main frame is taken to be the target's, which a prerendered page swapped in before the takeover
        // (issue #960) makes wrong: a tab with an allowlist asks for it once. A tab taken over at startup was never
        // judged here, whoever owns it, so its page is judged now.
        if is_reattached && narrowed {
            self.look_up_main_frame(tab, (!is_reattach).then(|| committed_url.clone()));
        }
        rlog!("target.attached", tabId = tab, owner = owner.name());
        Ok(tab)
    }

    /// Tells what listens to a tab's events that its debugger is being attached again: the new attachment starts with
    /// no domains enabled, so a network or console capture would otherwise stay active and silently see nothing.
    fn announce_reattach(&self, tab: i64) {
        let st = self.st();
        let Some(ext) = st.tabs.get(&tab).and_then(Tab::extension) else { return };
        let event = browse_cdp::CdpEvent { method: browse_cdp::DEBUGGER_REATTACHED.into(), params: json!({}), session_id: None };
        let _ = ext.events.send(event);
    }

    /// Who owned a tab before it was announced again: the same browser's reconnect, or (only for a tab the extension
    /// says an agent opened) the previous relay's tab registry.
    fn restored_owner(&self, link: &Link, target_id: &str, reclaim_held: bool) -> Option<PriorTab> {
        let st = self.st();
        if let Some(known) = st.reconnect_owners.get(target_id).filter(|k| k.browser == link.key) {
            return Some(PriorTab::from_known(known.clone()));
        }
        let held = st.restorable.get(target_id).filter(|r| r.browser_key == link.key && (r.lent || reclaim_held))?;
        if held.lent {
            // Still the user's tab: it only keeps the allowlist an agent narrowed it to (`tabs restrict`), so a relay
            // restart doesn't let it load any site again while it stays lent.
            let options = TabOptions { allowed_origins: held.options.allowed_origins.clone(), ..TabOptions::default() };
            return Some(PriorTab { options, created_at: held.created_at.clone(), ..PriorTab::new(Owner::User) });
        }
        Some(PriorTab {
            owner: Owner::Relay,
            options: held.options.clone(),
            opener: held.opener,
            state: None,
            created_at: held.created_at.clone(),
            chosen: held.chosen.clone(),
        })
    }

    /// Forgets a tab: its events end, handoffs on it are cancelled, and the extension (when told) clears what it shows.
    pub fn remove_tab(self: &Arc<Self>, tab: i64, options: Release, reason: &str) {
        let removed = {
            let mut st = self.st();
            let removed = st.tabs.remove(&tab);
            st.presented.remove(&tab);
            if let Some(direct) = removed.as_ref().and_then(Tab::direct) {
                if let Some(observer) = &direct.observer {
                    observer.abort();
                }
                st.release_direct_tab_id(tab);
            }
            if let Some(mut handoff) = st.handoffs.remove(&tab) {
                handoff.done.take().map(|done| done.send("closed"));
            }
            if let Some(removed) = &removed
                && !st.reconnect_owners.contains_key(&removed.target_id)
            {
                st.remember_gone(tab, removed.chosen.clone(), lost_reason(reason).to_string(), removed.state.clone());
            }
            removed
        };
        if options.update_extension {
            self.ext_best_effort(tab, "pageStatus.clear", json!({}));
            let relay_owned = removed.as_ref().is_some_and(|t| t.owner == Owner::Relay);
            if !(options.released_by_user && relay_owned) {
                self.ext_best_effort(tab, "tabs.ungroup", json!({}));
            }
            self.ext_best_effort(tab, "action.setAttached", json!({ "attached": false }));
        }
        if let Some(removed) = removed {
            rlog!("target.detached", tabId = tab, reason = reason, owner = removed.owner.name());
            self.schedule_persist();
        }
    }

    /// Chrome says a tab it never reported closed is gone: drop it, failing what still waits on it.
    pub fn forget_missing_tab(self: &Arc<Self>, tab: i64, method: &str) {
        let link = {
            let st = self.st();
            if !st.tabs.contains_key(&tab) {
                return;
            }
            st.browser_tab(tab)
        };
        rlog!("target.gone", tabId = tab, method = method);
        self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, "target-missing");
        if let Some((link, local)) = link {
            link.reject_tab(local, &format!("Target closed: tab {tab} no longer exists"));
        }
    }

    /// The user takes a tab back with the toolbar button: the debugger lets go and the tab stays open as theirs, even
    /// one an agent opened (`takenBack`; an older extension ignores it and closes an agent's tab).
    pub async fn take_back_tab(self: &Arc<Self>, tab: i64) -> anyhow::Result<()> {
        self.ext_tab(tab, "debugger.detach", json!({ "takenBack": true })).await?;
        self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, "taken-back-by-user");
        Ok(())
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
                    .push((tab, TargetId::from(entry.target_id.as_str())));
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
            .values()
            .filter(|tab| !tab.closing && tab.options.group.as_deref() == Some(group))
            .filter_map(|tab| st.browser_tab(tab.id))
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
                .create_tab_direct_placed(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override())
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
                        .create_tab_direct_placed(entry, Some(url), &options, opener, chosen, DirectPlacement::Beside(TargetId::from(target)), crate::settings::agent_window_override())
                        .await;
                }
                None if *tab >= crate::relay::DIRECT_TAB_BASE => bail!("The tab named for the window is gone or in a window tabs can't open in"),
                None => {}
            }
        }
        let beside = match &named_tab {
            Some((named, tab)) => {
                let known = self.st().tabs.get(tab).is_some_and(|t| !t.closing);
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
                        .create_tab_direct_placed(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override())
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
        let attach = Attach::fresh(tab, options.clone(), opener, chosen.map(str::to_string));
        if let Err(error) = self.setup_tab(attach).await {
            rlog!("create.attach-failed", tabId = tab, error = error.to_string());
            self.ext_best_effort(tab, "tabs.remove", json!({}));
            self.remove_tab(tab, Release { gone: true, ..Release::default() }, "attach-failed");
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
                                            && self.st().tabs.get(&tab).and_then(Tab::extension).is_some_and(|e| e.protected_ui || e.debugger_detached)))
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
        let (owner, direct_entry, target_id) = {
            let mut st = self.st();
            let entry = st.tabs.get_mut(&tab).context("That tab isn't attached")?;
            entry.closing = true;
            (entry.owner, entry.direct().map(|d| d.entry.clone()), entry.target_id.clone())
        };
        let mut closing = Closing { relay: self, tab, done: false };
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
                self.remove_tab(tab, Release { gone: true, ..Release::default() }, "released");
                return Ok("released");
            }
            let closed = tokio::time::timeout(Duration::from_secs(10), entry.driver.close(&target)).await;
            match closed {
                Ok(Ok(())) | Ok(Err(browse_core::DriverError::Closed(_) | browse_core::DriverError::Stale)) => {}
                Ok(Err(error)) => bail!("Couldn't close tab {tab}: {error}"),
                Err(_) => bail!("The browser didn't close tab {tab} within 10 s"),
            }
            closing.done = true;
            self.remove_tab(tab, Release { gone: true, ..Release::default() }, reason);
            return Ok("closed");
        }
        if owner == Owner::User {
            self.detach_tab(tab, "released").await?;
            closing.done = true;
            return Ok("released");
        }
        match self.ext_tab(tab, "tabs.remove", json!({})).await {
            Ok(_) => {}
            Err(RpcError::Remote(message)) if crate::relay::missing_tab(&message) => {}
            Err(error) => return Err(error.into()),
        }
        closing.done = true;
        self.remove_tab(tab, Release { gone: true, ..Release::default() }, reason);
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

    /// The toolbar button: complete a handoff, stop an agent and take the tab back, or lend the tab. `take_back` is a
    /// click the extension queued as a take-back: it never lends, and a tab its reconnect is still announcing goes
    /// once it is set up.
    pub async fn toolbar_clicked(self: &Arc<Self>, tab: i64, take_back: bool) {
        let link = self.st().browser_tab(tab).map(|(link, _)| link);
        if take_back && let Some(link) = link {
            let pending = link.inventory_pending.lock().unwrap();
            if pending.contains(&tab) {
                link.taken_back.lock().unwrap().insert(tab);
                return;
            }
        }
        let (registered, handoff, busy) = {
            let st = self.st();
            (st.tabs.contains_key(&tab), st.handoff_for_tab(tab).is_some(), st.tab_busy(tab))
        };
        if registered {
            if handoff {
                rlog!("handoff.completed", tabId = tab, from = "toolbar");
                self.finish_handoff(tab, "continued");
                return;
            }
            if busy {
                rlog!("call.stopped", tabId = tab, from = "toolbar");
                self.stop_calls(tab, &format!("The user took tab {tab} back (browse toolbar button) while this ran, so it was stopped. Don't use that tab again unless the user lends it back; ask the user how to continue."));
            }
            if let Err(error) = self.take_back_tab(tab).await {
                rlog!("toolbar.toggle_failed", tabId = tab, error = error.to_string());
            }
            return;
        }
        if take_back {
            // The relay doesn't hold it (its announce failed): let the debugger go rather than lend it again.
            self.ext_best_effort(tab, "debugger.detach", json!({}));
            self.remove_tab(tab, Release { update_extension: true, ..Release::default() }, "taken-back-by-user");
            return;
        }
        if let Err(error) = self.setup_tab(Attach::user_lend(tab)).await {
            rlog!("toolbar.attach_failed", tabId = tab, error = error.to_string());
        }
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
                        let message = error.to_string();
                        let retry = message.contains("already attached") || message.contains("another debugger");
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
                        let Some(entry) = st.tabs.get_mut(&tab) else { return };
                        if !entry.fresh_popup || entry.closing {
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

    /// The extension re-announced an attached tab (after pairing): set it up, restoring who owned it.
    pub fn queue_inventory(self: &Arc<Self>, link: &Arc<Link>, tab: i64, agent: bool) {
        link.announced.lock().unwrap().insert(tab);
        if agent {
            link.announced_agent.lock().unwrap().insert(tab);
        }
        link.inventory_pending.lock().unwrap().insert(tab);
        let relay = self.clone();
        let owner = link.clone();
        let handle = tokio::spawn(async move {
            let link = owner;
            let attach = Attach::inventory(tab, agent);
            for attempt in 0..3 {
                match relay.setup_tab(attach.clone()).await {
                    Ok(_) => break,
                    Err(error) if attempt == 2 || error.to_string().contains("did not answer") => {
                        rlog!("extension.inventory.failed", tabId = tab, error = error.to_string());
                        // Too late for the reconciliation (the browser is already ready): let the tab go here.
                        if link.is_ready() && !relay.st().tabs.contains_key(&tab) {
                            relay.ext_best_effort(tab, "debugger.detach", json!({}));
                            relay.st().release_seeded_tab(tab);
                        }
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await,
                }
            }
            let taken_back = {
                let mut pending = link.inventory_pending.lock().unwrap();
                pending.remove(&tab);
                link.taken_back.lock().unwrap().remove(&tab)
            };
            if taken_back {
                relay.toolbar_clicked(tab, true).await;
            }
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
        let still_pending: HashSet<i64> = link.inventory_pending.lock().unwrap().clone();
        if !still_pending.is_empty() {
            rlog!("extension.inventory.slow", tabs = still_pending.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        }
        if !self.st().links.iter().any(|l| Arc::ptr_eq(l, &link)) {
            return;
        }
        let announced: HashSet<i64> = link.announced.lock().unwrap().clone();
        let agent: HashSet<i64> = std::mem::take(&mut *link.announced_agent.lock().unwrap());
        let (failed, missing, tombstoned, orphaned, own) = {
            let st = self.st();
            let mine: Vec<&Tab> = st.tabs.values().filter(|t| t.link_key == link.key).collect();
            let failed: Vec<i64> = announced.iter().copied().filter(|id| !st.tabs.contains_key(id) && !still_pending.contains(id)).collect();
            let missing: Vec<i64> = mine.iter().filter(|t| !announced.contains(&t.id)).map(|t| t.id).collect();
            let tombstoned: Vec<i64> = mine.iter().filter(|t| st.tombstones.get(&t.target_id).is_some_and(|k| k == &link.key || k.is_empty())).map(|t| t.id).collect();
            let orphaned: Vec<i64> = mine
                .iter()
                .filter(|t| agent.contains(&t.id) && t.owner == Owner::User && !tombstoned.contains(&t.id))
                .map(|t| t.id)
                .collect();
            let own: Vec<i64> = mine.iter().map(|t| t.id).collect();
            (failed, missing, tombstoned, orphaned, own)
        };
        for tab in failed {
            rlog!("extension.inventory.dropped", tabId = tab);
            self.ext_best_effort(tab, "debugger.detach", json!({}));
        }
        for tab in missing {
            self.remove_tab(tab, Release::default(), "inventory-missing");
        }
        for tab in tombstoned {
            rlog!("extension.inventory.orphan", tabId = tab, reason = "closed while its browser was away");
            self.ext_best_effort(tab, "tabs.remove", json!({}));
            self.remove_tab(tab, Release { gone: true, ..Release::default() }, "closed-while-away");
        }
        for tab in orphaned {
            if link.supports(CAPABILITY_TAB_RELEASE) {
                rlog!("extension.inventory.released", tabId = tab, reason = "agent tab browse has no record of");
                self.ext_best_effort(tab, "debugger.detach", json!({ "release": true }));
                self.ext_best_effort(tab, "pageStatus.clear", json!({}));
                self.ext_best_effort(tab, "action.setAttached", json!({ "attached": false }));
                self.remove_tab(tab, Release::default(), "released");
            } else {
                self.ext_best_effort(tab, "tabs.remove", json!({}));
                self.remove_tab(tab, Release { gone: true, ..Release::default() }, "orphaned");
            }
        }
        let lost: Vec<(String, KnownOwner)> = {
            let st = self.st();
            st.reconnect_owners
                .iter()
                .filter(|(target, known)| {
                    known.browser == link.key
                        && !announced.contains(&known.tab)
                        && !st.tabs.values().any(|t| &t.target_id == *target)
                        && st.owner_key(known.tab) == Some(link.key.as_str())
                })
                .map(|(target, known)| (target.clone(), known.clone()))
                .collect()
        };
        {
            let mut keep_tabs = still_pending;
            keep_tabs.extend(lost.iter().map(|(_, known)| known.tab));
            let mut st = self.st();
            st.tombstones.retain(|_, key| key != &link.key && !key.is_empty());
            st.reconnect_owners.retain(|_, known| known.browser != link.key);
            // Registry tabs this browser didn't announce again are gone (the browser restarted since).
            st.drop_unrestored(&link.key, &keep_tabs);
            st.last_connected = Some(Instant::now());
        }
        link.mark_ready();
        // Tabs the browser didn't announce again (its debugger went with the connection): attach them again, as
        // they were.
        for (target, known) in lost {
            let relay = self.clone();
            tokio::spawn(async move {
                let tab = known.tab;
                // This is the tab as it was, not a new one: a keepOpen warning already reached the agent.
                let attach = Attach::reattach(tab, PriorTab::from_known(known), false, false, Some(target.clone()));
                match relay.setup_tab(attach).await {
                    Ok(_) => rlog!("extension.reconnect.reattached", tabId = tab),
                    Err(error) => rlog!("extension.reconnect.lost", tabId = tab, target = target, error = error.to_string()),
                }
            });
        }
        self.send_relay_settings(Some(&link));
        if self.st().update_notice.is_some() {
            self.send_update_notice(&link);
        }
        for tab in own {
            self.refresh_presentation(tab, true);
        }
        self.schedule_persist();
        rlog!("browsers", connected = self.st().links.iter().map(|l| l.id.clone()).collect::<Vec<_>>().join(", "));
        self.browsers_changed();
    }

    /// A browser's socket closed: its tabs go, remembering who owned them so a reconnect gives them back.
    pub fn link_closed(self: &Arc<Self>, link: &Arc<Link>, reason: &str) {
        link.disconnected(reason);
        let tabs: Vec<i64> = {
            let mut st = self.st();
            let before = st.links.len();
            st.links.retain(|l| !Arc::ptr_eq(l, link));
            if st.links.len() == before {
                return;
            }
            st.last_disconnected.insert(link.key.clone(), Instant::now());
            let mine: Vec<(String, KnownOwner)> = st
                .tabs
                .values()
                .filter(|t| t.link_key == link.key && !t.closing)
                .map(|t| {
                    let known = KnownOwner {
                        tab: t.id,
                        owner: t.owner,
                        browser: link.key.clone(),
                        options: t.options.clone(),
                        opener: t.opener,
                        state: t.state.clone(),
                        created_at: t.created_at.clone(),
                        chosen: t.chosen.clone(),
                    };
                    (t.target_id.clone(), known)
                })
                .collect();
            let ids: Vec<i64> = st.tabs.values().filter(|t| t.link_key == link.key).map(|t| t.id).collect();
            for (target, known) in mine {
                st.reconnect_owners.insert(target, known);
            }
            ids
        };
        for tab in tabs {
            self.remove_tab(tab, Release::default(), "extension-disconnected");
        }
        rlog!("extension.close", browser = link.id.clone(), reason = reason);
        self.browsers_changed();
    }

    /// A `debugger.detached` from the extension.
    pub async fn debugger_detached(self: &Arc<Self>, tab: i64, params: &Value) {
        if let Some(child) = params.get("sessionId").and_then(Value::as_str) {
            let mut st = self.st();
            if let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) {
                ext.children.remove(child);
                ext.suppressed.remove(child);
            }
            return;
        }
        let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
        if self.st().tabs.get(&tab).is_none_or(|t| t.closing) {
            return;
        }
        match reason {
            "target_closed" => {
                let renewed = params.get("reattached") == Some(&Value::Bool(true));
                let blocked = params.get("blocked") == Some(&Value::Bool(true));
                let protected_ui = params.get("protectedUi") == Some(&Value::Bool(true));
                let mark_detached = |relay: &Relay| -> bool {
                    let mut st = relay.st();
                    let in_handoff = st.handoffs.contains_key(&tab);
                    if let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) {
                        ext.debugger_detached = true;
                        ext.focused = false;
                        ext.children.clear();
                        ext.suppressed.clear();
                        ext.protected_frames.clear();
                        ext.child_frames.clear();
                        if protected_ui && !std::mem::replace(&mut ext.protected_ui, true) {
                            rlog!("tab.protected_ui", tabId = tab, blocked = true, reason = "debugger.detached");
                        }
                    }
                    in_handoff
                };
                if renewed {
                    if mark_detached(self) {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                    rlog!("debugger.renewed", tabId = tab);
                    self.reattach(tab, true, false).await;
                    return;
                }
                if blocked || self.st().handoffs.contains_key(&tab) {
                    if mark_detached(self) {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                    rlog!("debugger.detached.kept", tabId = tab, reason = if protected_ui { "protected-ui" } else { "blocked" });
                } else {
                    // Older extension or bare target_closed: probe briefly in case the debugger is still alive or blocked.
                    for delay in [50u64, 100, 150] {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        if self.st().handoffs.contains_key(&tab) {
                            mark_detached(self);
                            rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                            return;
                        }
                        match self.debugger(tab, None, "Target.getTargetInfo", json!({}), Some(INVENTORY_TIMEOUT)).await {
                            Ok(_) => return,
                            // Keep the tab, and keep attaching again in the background until the popup goes.
                            Err(RpcError::ProtectedUi { .. }) => {
                                rlog!("debugger.detached.kept", tabId = tab, reason = "protected-ui");
                                break;
                            }
                            Err(RpcError::Unattachable(_)) => break,
                            Err(_) if !self.st().tabs.contains_key(&tab) => return,
                            Err(_) => {}
                        }
                    }
                    if mark_detached(self) {
                        rlog!("debugger.detached.kept", tabId = tab, reason = "handoff");
                        return;
                    }
                }
                self.reattach(tab, false, true).await;
            }
            "canceled_by_user" => {
                self.stop_calls(tab, "The user dismissed the browser's debugging bar, which detached browse from their tabs, so this was stopped. Ask the user how to continue.");
                self.remove_tab(tab, Release { update_extension: true, released_by_user: true, ..Release::default() }, "released-by-user");
            }
            _ => self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, "debugger-detached"),
        }
    }

    async fn refresh_tab_page_info(&self, tab: i64) {
        if let Some((url, title)) = self.tab_pages(&[tab]).await.remove(&tab)
            && let Some(entry) = self.st().tabs.get_mut(&tab)
        {
            entry.set_url(url);
            entry.title = title;
        }
    }

    /// Refuses a pending command on a recovered tab whose committed URL violated its allowlist (while
    /// `allowlist_violation` is navigating it back to `about:blank`).
    fn ensure_recovered_allowed(&self, tab: i64) -> Result<(), RpcError> {
        let st = self.st();
        let Some(entry) = st.tabs.get(&tab) else {
            return Err(RpcError::Closed("Target closed".into()));
        };
        if real_url(&entry.url) && !url_allowed(&entry.options, &entry.url) {
            return Err(RpcError::Remote(allowlist_blocked_message(tab, &entry.url)));
        }
        Ok(())
    }

    async fn setup_reattach(self: &Arc<Self>, attach: &mut Attach) -> anyhow::Result<()> {
        match self.setup_tab(attach.clone()).await {
            Ok(_) => Ok(()),
            Err(error) if !attach.already_attached && matches!(classify_reattach_failure(&error), DebuggerFailure::AlreadyAttached) => {
                attach.already_attached = true;
                self.setup_tab(attach.clone()).await.map(|_| ())
            }
            Err(error) if attach.already_attached && stale_already_attached(&error) => {
                attach.already_attached = false;
                match self.setup_tab(attach.clone()).await {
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

    fn mark_attach_blocked(&self, tab: i64, unattachable: bool, mark_detached: bool) -> Option<String> {
        let mut st = self.st();
        let entry = st.tabs.get_mut(&tab)?;
        let url = entry.url.clone();
        if let Some(ext) = entry.extension_mut() {
            if mark_detached {
                ext.debugger_detached = true;
            }
            if unattachable {
                if !std::mem::replace(&mut ext.unattachable, true) {
                    rlog!("tab.unattachable", tabId = tab, method = "debugger.attach", url = short_url(&url));
                }
            } else if !std::mem::replace(&mut ext.protected_ui, true) {
                rlog!("tab.protected_ui", tabId = tab, blocked = true, method = "debugger.attach");
            }
        }
        Some(url)
    }

    /// Single `reattach_lock`-guarded reattach attempt shared by on-demand recovery, explicit eviction,
    /// post-handoff recovery, and each iteration of the background retry loop. Keeps `reattach_lock`
    /// across both `setup_reattach` and `mark_attach_blocked` so concurrent attempts never clobber
    /// a freshly published healthy attachment.
    async fn try_reattach_locked(self: &Arc<Self>, tab: i64, mode: ReattachMode) -> ReattachOutcome {
        let lock = {
            let st = self.st();
            let Some(entry) = st.tabs.get(&tab) else { return ReattachOutcome::Gone };
            let Some(ext) = entry.extension() else { return ReattachOutcome::Ready(false) };
            ext.reattach_lock.clone()
        };
        let _guard = lock.lock().await;
        let mut attach = {
            let st = self.st();
            if st.handoffs.contains_key(&tab) {
                return ReattachOutcome::InHandoff;
            }
            let Some(entry) = st.tabs.get(&tab).filter(|e| !e.closing) else { return ReattachOutcome::Gone };
            let Some(ext) = entry.extension() else { return ReattachOutcome::Ready(false) };
            match mode {
                ReattachMode::Evict { seen_epoch } => {
                    if entry.options.read_only {
                        return ReattachOutcome::Failed(RpcError::Remote(format!("Tab {tab} cannot evict extension UI")));
                    }
                    if !browse_core::protected_ui_eviction_allowed(tab) {
                        return ReattachOutcome::Failed(RpcError::protected_ui(crate::relay::protected_ui_message(tab, &entry.url)));
                    }
                    if ext.reattach_epoch != seen_epoch && !ext.debugger_detached && !ext.protected_ui {
                        return ReattachOutcome::Ready(false);
                    }
                    Attach::again(entry, false, Some(entry.target_id.clone())).with_evict()
                }
                ReattachMode::OnDemand | ReattachMode::AfterHandoff => {
                    if !ext.debugger_detached {
                        return ReattachOutcome::Ready(false);
                    }
                    Attach::again(entry, false, Some(entry.target_id.clone()))
                }
                ReattachMode::Background { already_attached, check_target } => {
                    if !(ext.debugger_detached || ext.protected_ui || ext.unattachable) {
                        return ReattachOutcome::Ready(false);
                    }
                    Attach::again(entry, already_attached, check_target.then(|| entry.target_id.clone()))
                }
            }
        };
        if matches!(mode, ReattachMode::Evict { .. }) {
            rlog!("debugger.evict_reattach", tabId = tab);
        }
        let error = match self.setup_reattach(&mut attach).await {
            Ok(()) => return ReattachOutcome::Ready(true),
            Err(error) => error,
        };
        if self.st().handoffs.contains_key(&tab) {
            return ReattachOutcome::InHandoff;
        }
        match classify_reattach_failure(&error) {
            DebuggerFailure::ProtectedUi { already_attached } | DebuggerFailure::Unattachable { already_attached } => {
                let unattachable = matches!(classify_reattach_failure(&error), DebuggerFailure::Unattachable { .. });
                let still_attached = attach.already_attached || already_attached;
                if matches!(mode, ReattachMode::OnDemand) {
                    self.refresh_tab_page_info(tab).await;
                    let url = self.st().tabs.get(&tab).map(|e| e.url.clone()).unwrap_or_default();
                    if real_url(&url) && !self.check_committed_url(tab, &url) {
                        return ReattachOutcome::Failed(RpcError::Remote(allowlist_blocked_message(tab, &url)));
                    }
                }
                let Some(url) = self.mark_attach_blocked(tab, unattachable, !still_attached) else {
                    return ReattachOutcome::Gone;
                };
                ReattachOutcome::Blocked { unattachable, url }
            }
            _ => ReattachOutcome::Failed(error.downcast::<RpcError>().unwrap_or_else(|e| RpcError::Remote(e.to_string()))),
        }
    }

    fn blocked_rpc_error(tab: i64, unattachable: bool, url: &str) -> RpcError {
        if unattachable {
            RpcError::Unattachable(crate::relay::unattachable_message(tab, url))
        } else {
            RpcError::protected_ui(crate::relay::protected_ui_message(tab, url))
        }
    }

    /// Single non-evicting reattach attempt for an on-demand command on a detached tab.
    pub(crate) async fn try_reattach_now(self: &Arc<Self>, tab: i64) -> Result<(), RpcError> {
        match self.try_reattach_locked(tab, ReattachMode::OnDemand).await {
            ReattachOutcome::Ready(reattached) => {
                if reattached {
                    rlog!("debugger.reattached", tabId = tab, on = "demand");
                }
                self.ensure_recovered_allowed(tab)
            }
            ReattachOutcome::InHandoff => Err(RpcError::protected_ui(self.protected_ui_message_for(tab))),
            ReattachOutcome::Gone => Err(RpcError::Closed("Target closed".into())),
            ReattachOutcome::Blocked { unattachable, url, .. } => Err(Self::blocked_rpc_error(tab, unattachable, &url)),
            ReattachOutcome::Failed(err) => Err(err),
        }
    }

    /// Explicitly evicts foreign extension UI in `tab` and reattaches CDP while `with_protected_ui_eviction` is active.
    pub(crate) async fn evict_and_reattach(self: &Arc<Self>, tab: i64, seen_epoch: u64) -> anyhow::Result<()> {
        match self.try_reattach_locked(tab, ReattachMode::Evict { seen_epoch }).await {
            ReattachOutcome::Ready(_) => Ok(self.ensure_recovered_allowed(tab)?),
            ReattachOutcome::InHandoff => bail!("Tab {tab} is waiting on a handoff"),
            ReattachOutcome::Gone => bail!("Tab {tab} went away"),
            ReattachOutcome::Blocked { unattachable, url, .. } => Err(Self::blocked_rpc_error(tab, unattachable, &url).into()),
            ReattachOutcome::Failed(err) => Err(err.into()),
        }
    }

    /// Retries non-evicting reattach in the background until the popup clears, a handoff starts, or the tab closes.
    async fn reattach(self: &Arc<Self>, tab: i64, mut already_attached: bool, check_target: bool) {
        {
            let mut st = self.st();
            if st.handoffs.contains_key(&tab) {
                return;
            }
            let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut) else { return };
            if std::mem::replace(&mut ext.reattaching, true) {
                return;
            }
        }
        let _guard = ReattachingGuard { relay: self.clone(), tab };
        let deadline = Instant::now() + Duration::from_secs(10 * 60);
        loop {
            match self.try_reattach_locked(tab, ReattachMode::Background { already_attached, check_target }).await {
                ReattachOutcome::Ready(reattached) => {
                    if reattached {
                        rlog!("debugger.reattached", tabId = tab);
                    }
                    return;
                }
                ReattachOutcome::InHandoff | ReattachOutcome::Gone => return,
                ReattachOutcome::Blocked { .. } if Instant::now() < deadline => {
                    already_attached = false;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                ReattachOutcome::Blocked { .. } | ReattachOutcome::Failed(_) => {
                    rlog!("debugger.reattach_failed", tabId = tab);
                    self.remove_tab(tab, Release { update_extension: true, gone: true, ..Release::default() }, "debugger-detached");
                    return;
                }
            }
        }
    }

    /// Reattaches a tab detached before or during a handoff; defers to background retries if still blocked.
    pub(crate) async fn reattach_after_handoff(self: &Arc<Self>, tab: i64) {
        match self.try_reattach_locked(tab, ReattachMode::AfterHandoff).await {
            ReattachOutcome::Ready(reattached) if reattached => rlog!("debugger.reattached", tabId = tab, after = "handoff"),
            ReattachOutcome::Ready(_) | ReattachOutcome::InHandoff | ReattachOutcome::Gone => {}
            ReattachOutcome::Blocked { .. } => {
                let relay = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if relay.st().tabs.contains_key(&tab) && !relay.st().handoffs.contains_key(&tab) {
                        relay.reattach(tab, false, true).await;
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
enum ReattachMode {
    OnDemand,
    Evict { seen_epoch: u64 },
    AfterHandoff,
    Background { already_attached: bool, check_target: bool },
}

enum ReattachOutcome {
    Ready(bool),
    InHandoff,
    Gone,
    Blocked { unattachable: bool, url: String },
    Failed(RpcError),
}

enum DebuggerFailure {
    ProtectedUi { already_attached: bool },
    Unattachable { already_attached: bool },
    AlreadyAttached,
    Fatal,
}

fn stale_already_attached(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<RpcError>() {
        Some(RpcError::ProtectedUi { .. }) => true,
        Some(RpcError::Remote(message)) => message.to_ascii_lowercase().contains("not attached"),
        _ => false,
    }
}

fn classify_reattach_failure(error: &anyhow::Error) -> DebuggerFailure {
    if let Some(rpc) = error.downcast_ref::<RpcError>() {
        return match rpc {
            RpcError::ProtectedUi { .. } => DebuggerFailure::ProtectedUi { already_attached: true },
            RpcError::Unattachable(_) => DebuggerFailure::Unattachable { already_attached: true },
            RpcError::Remote(message) if message.contains("already attached") => DebuggerFailure::AlreadyAttached,
            RpcError::Remote(message) if crate::relay::unattachable_error(message) => DebuggerFailure::Unattachable { already_attached: false },
            RpcError::Remote(message) if crate::relay::protected_ui_error(message) => DebuggerFailure::ProtectedUi { already_attached: false },
            _ => DebuggerFailure::Fatal,
        };
    }
    DebuggerFailure::Fatal
}

fn lost_reason(reason: &str) -> &'static str {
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
