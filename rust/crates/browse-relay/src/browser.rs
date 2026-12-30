//! Agent tabs as tools see them: `browse_core::Browser` for the relay, and what a call may do with a tab id.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use browse_cdp::Cdp;
use browse_core::{Browser, GuardedTabDriver, HandoffResult, TabDriver, TabId, TabInfo, TabOptions, TabPolicy, TabState};
use serde_json::{Value, json};

use crate::link::Link;
use crate::protocol;
use crate::relay::{BrowserTier, DIRECT_TAB_BASE, DriverEntry, Owner, Relay, State};
use crate::serve::Caller;

/// The browser a new tab opens in: an extension link, or a directly driven browser.
#[derive(Clone)]
pub enum BrowserRef {
    Extension(Arc<Link>),
    Direct(Arc<DriverEntry>),
}

impl BrowserRef {
    pub fn connected(&self) -> bool {
        match self {
            Self::Extension(link) => link.connected(),
            Self::Direct(driver) => driver.connected(),
        }
    }
}

/// A tab the relay's idle sweep may close or release (`Relay::idle_candidates`).
#[derive(Debug, Clone)]
pub struct IdleCandidate {
    pub tab: i64,
    pub owner: Owner,
    pub direct: bool,
    pub link_key: String,
    pub idle: Duration,
}

/// How long a call waits for a browser that is reconnecting (a worker or relay restart) before failing.
const RECONNECT_WAIT: Duration = Duration::from_secs(12);
/// How long a just-started relay waits for the paired browser to dial back after a restart. A suspended service worker
/// wakes on the extension's reconnect alarm, every 30 s (`extensionReconnectAlarmPeriodMs`, src/agent-relay/protocol.ts),
/// so this covers one alarm plus margin.
const COLD_START_WAIT: Duration = Duration::from_secs(35);
/// A browser that connected this recently is expected back after a relay or worker restart.
const RECENT_CONNECTION: Duration = Duration::from_secs(120);
/// How long a call waits when no browser was ever paired: opening one is the user's move, not a reconnect.
const FIRST_CONNECTION_WAIT: Duration = Duration::from_millis(1500);
/// How long a call naming a tab waits for it to come back with a reconnecting browser.
const TAB_WAIT: Duration = Duration::from_secs(10);

impl Relay {
    /// How long ago this relay started. Tests add an offset here instead of sleeping through the cold-start window.
    fn age(&self) -> Duration {
        #[cfg(test)]
        let extra = Duration::from_millis(self.started_ago.load(std::sync::atomic::Ordering::SeqCst));
        #[cfg(not(test))]
        let extra = Duration::ZERO;
        self.started.elapsed() + extra
    }

    /// Test-only: make this relay look `age` old, for the windows around a restart.
    #[cfg(test)]
    pub fn set_age_for_test(&self, age: Duration) {
        self.started_ago.store(age.as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
    }

    /// The rest of the cold-start window, never shorter than the first-connection wait.
    fn cold_start_wait(&self) -> Duration {
        COLD_START_WAIT.saturating_sub(self.age()).max(FIRST_CONNECTION_WAIT)
    }

    pub fn tab_info(&self, st: &State, tab: i64) -> Option<TabInfo> {
        let entry = st.tabs.get(&tab)?;
        let mut options = entry.options.clone();
        options.browser = st.browser_id_of(entry);
        Some(TabInfo {
            tab,
            url: entry.url.clone(),
            title: entry.title.clone(),
            lent: entry.owner == Owner::User,
            chosen: entry.chosen().map(str::to_string),
            opener: entry.opener,
            last_used: Some(entry.last_used_at.clone()),
            busy: st.tab_busy(tab),
            handoff: st.tabs.handoff(tab).map(crate::relay::Handoff::info),
            options,
        })
    }

    /// Every tab agents can use (the agent-opened ones and the lent ones), by id.
    pub fn tab_infos(&self) -> Vec<TabInfo> {
        let st = self.st();
        let caller = crate::serve::caller();
        let mut ids: Vec<i64> = st.tabs.open_values().filter(|t| t.visible_to(&caller)).map(|t| t.id()).collect();
        ids.sort();
        ids.into_iter().filter_map(|tab| self.tab_info(&st, tab)).collect()
    }

    /// Whether an extension link has finished announcing and restoring its tabs.
    fn link_settled(link: &Link) -> bool {
        link.is_ready() && !link.inventory_pending()
    }

    /// Whether an extension profile is currently mid-reconnect or expected back within the restart/disconnect window.
    fn extension_key_reconnecting(&self, st: &State, key: &str, paired: bool) -> bool {
        if let Some(link) = st.links.iter().find(|l| l.key == key) {
            return !Self::link_settled(link);
        }
        paired && (self.age() < COLD_START_WAIT || st.last_disconnected.get(key).is_some_and(|at| at.elapsed() < RECENT_CONNECTION))
    }

    /// A tab a call names that isn't attached yet comes back with a reconnecting browser's inventory (after a relay
    /// or worker restart): wait for that, briefly, instead of failing at once.
    pub async fn await_tab(&self, tab: i64) {
        // A direct tab never comes back with an extension's inventory.
        if tab >= DIRECT_TAB_BASE {
            return;
        }
        let reconnecting = {
            let st = self.st();
            if st.tabs.contains_key(&tab) {
                return;
            }
            let known = st.tabs.is_away(tab);
            let recent = self.started.elapsed() < Duration::from_secs(60) || st.last_connected.is_some_and(|at| at.elapsed() < Duration::from_secs(120));
            st.links.iter().any(|l| !Self::link_settled(l)) || (st.links.is_empty() && (recent || known))
        };
        if reconnecting {
            self.wait_until(TAB_WAIT, |st| {
                st.tabs.contains_key(&tab) || (!st.links.is_empty() && st.links.iter().all(|l| Self::link_settled(l)))
            })
            .await;
        }
    }

    /// A caller-chosen id whose tab is away comes back with its browser's inventory (after a relay or worker restart):
    /// wait for that, briefly, instead of failing at once.
    pub async fn await_chosen_tab(&self, chosen: &str) {
        if !browse_core::valid_chosen_id(chosen) {
            return;
        }
        let owner = {
            let st = self.st();
            if st.tabs.tab_by_chosen(chosen).is_some() {
                return;
            }
            let Some(tab) = st.tabs.away_tab_by_chosen(chosen) else {
                return;
            };
            st.tabs.away_browser_key(tab).map(str::to_string)
        };
        let Some(owner) = owner else { return };
        let pairings = crate::pairing::read_browser_pairings(&self.paths);
        let should_wait = {
            let st = self.st();
            if st.tabs.away_tab_by_chosen(chosen).is_none() {
                return;
            }
            let paired = pairings.get(&owner).is_some_and(|p| !Self::is_ffext_pairing(&st, &owner, p));
            self.extension_key_reconnecting(&st, &owner, paired)
        };
        if should_wait {
            self.wait_until(TAB_WAIT, |st| {
                st.tabs.tab_by_chosen(chosen).is_some()
                    || st.tabs.away_tab_by_chosen(chosen).is_none()
                    || st.links.iter().any(|l| l.key == owner && Self::link_settled(l))
            })
            .await;
        }
    }

    /// Waits briefly before `tabs list` for one named browser when it is reconnecting or still restoring its tabs,
    /// without waiting on unrelated browsers.
    async fn await_named_tabs_list(&self, caller: &Caller, name: &str) {
        {
            let st = self.st();
            match st.browser_by_name(caller, name) {
                Some(BrowserRef::Direct(_)) => return,
                Some(BrowserRef::Extension(link)) if Self::link_settled(&link) => return,
                Some(BrowserRef::Extension(_)) | None => {}
            }
        }
        let pairings = crate::pairing::read_browser_pairings(&self.paths);
        let (keys, away_only) = {
            let st = self.st();
            match st.browser_by_name(caller, name) {
                Some(BrowserRef::Direct(_)) => return,
                Some(BrowserRef::Extension(link)) if Self::link_settled(&link) => return,
                Some(BrowserRef::Extension(link)) => (vec![link.key.clone()], false),
                None => {
                    let wanted = name.to_lowercase();
                    let mut keys: Vec<String> = st
                        .known_browser_keys(name)
                        .filter(|key| !key.starts_with("driver:"))
                        .map(str::to_string)
                        .collect();
                    if st.exact_browser_key(name).is_none() {
                        for (key, pairing) in &pairings {
                            if !Self::is_ffext_pairing(&st, key, pairing)
                                && (key.as_str() == name
                                    || pairing.id.as_deref() == Some(wanted.as_str())
                                    || pairing.name.as_deref().is_some_and(|n| n.to_lowercase() == wanted))
                            {
                                keys.push(key.clone());
                            }
                        }
                    }
                    keys.sort();
                    keys.dedup();
                    keys.retain(|key| {
                        let paired = pairings.get(key).is_some_and(|p| !Self::is_ffext_pairing(&st, key, p));
                        self.extension_key_reconnecting(&st, key, paired)
                    });
                    let away: Vec<String> = keys
                        .iter()
                        .filter(|key| st.tabs.away_browser_keys().any(|k| k == key.as_str()))
                        .cloned()
                        .collect();
                    if !away.is_empty() { (away, true) } else { (keys, false) }
                }
            }
        };
        if keys.is_empty() {
            return;
        }
        self.wait_until(TAB_WAIT, |st| {
            if matches!(st.browser_by_name(caller, name), Some(BrowserRef::Direct(_))) {
                return true;
            }
            if st.links.iter().any(|l| keys.iter().any(|k| k == &l.key) && Self::link_settled(l)) {
                return true;
            }
            away_only
                && !st.links.iter().any(|l| keys.iter().any(|k| k == &l.key) && !Self::link_settled(l))
                && keys.iter().all(|key| !st.tabs.away_browser_keys().any(|k| k == key.as_str()))
        })
        .await;
    }

    /// Waits briefly before `tabs list` while a paired extension is reconnecting or still restoring its tabs after a
    /// relay or worker restart, so callers don't mistake a reconnect gap for an empty list. When `browser` is set,
    /// waits only on that browser.
    pub async fn await_tabs_list(&self, browser: Option<&str>) {
        let caller = crate::serve::caller();
        if let Some(name) = browser.map(str::trim).filter(|n| !n.is_empty()) {
            self.await_named_tabs_list(&caller, name).await;
            return;
        }
        let (away_keys, need_pairings) = {
            let st = self.st();
            let any_unsettled = st.links.iter().any(|l| !Self::link_settled(l));
            let mut away_keys: Vec<String> = st.tabs.away_browser_keys().map(str::to_string).collect();
            away_keys.sort();
            away_keys.dedup();
            if !any_unsettled && away_keys.is_empty() && st.any_connected(&caller) {
                return;
            }
            let need_pairings = !away_keys.is_empty() || (!any_unsettled && st.links.is_empty() && !st.any_connected(&caller));
            (away_keys, need_pairings)
        };
        let pairings = if need_pairings { crate::pairing::read_browser_pairings(&self.paths) } else { Default::default() };
        let (pending_keys, wait_for_any, any_unsettled) = {
            let st = self.st();
            let any_unsettled = st.links.iter().any(|l| !Self::link_settled(l));
            let pending_keys: Vec<String> = away_keys
                .into_iter()
                .filter(|key| {
                    let paired = pairings.get(key).is_some_and(|p| !Self::is_ffext_pairing(&st, key, p));
                    st.tabs.away_browser_keys().any(|k| k == key.as_str()) && self.extension_key_reconnecting(&st, key, paired)
                })
                .collect();
            let wait_for_any = pending_keys.is_empty()
                && !any_unsettled
                && st.links.is_empty()
                && !st.any_connected(&caller)
                && pairings.iter().any(|(key, p)| !Self::is_ffext_pairing(&st, key, p) && self.extension_key_reconnecting(&st, key, true));
            (pending_keys, wait_for_any, any_unsettled)
        };
        if !any_unsettled && pending_keys.is_empty() && !wait_for_any {
            return;
        }
        self.wait_until(TAB_WAIT, |st| {
            if !st.links.iter().all(|l| Self::link_settled(l)) {
                return false;
            }
            if wait_for_any {
                return !st.links.is_empty();
            }
            pending_keys.iter().all(|key| {
                !st.tabs.away_browser_keys().any(|k| k == key.as_str())
                    || st.links.iter().any(|l| l.key == *key && Self::link_settled(l))
            })
        })
        .await;
    }

    /// Whether calls can use the tab, or why not. A tab the user didn't lend is not attached at all, so it is not a
    /// browse tab here.
    pub fn usable_tab(&self, tab: i64) -> anyhow::Result<()> {
        let caller = crate::serve::caller();
        let st = self.st();
        if st.tabs.get(&tab).is_some_and(|t| !t.visible_to(&caller)) {
            bail!("Tab {tab} isn't a browse tab: browse didn't open it and the user didn't lend it. Open one with navigate (without tab), or list the tabs you can use with tabs.");
        }
        if st.tabs.is_open(tab) {
            return Ok(());
        }
        if st.tabs.contains_key(&tab) {
            bail!("Tab {tab} is closing.");
        }
        if let Some(gone) = st.tabs.gone_tab(tab).filter(|g| g.visible_to(&st, &caller)) {
            bail!("Tab {tab} is gone ({}). Open another with navigate (without tab), or list the tabs you can use with tabs.", gone.why);
        }
        if st.tabs.is_away(tab) {
            bail!("Tab {tab} belongs to a browser that isn't connected right now. {}", self.not_connected_advice_for(&st));
        }
        bail!("Tab {tab} isn't a browse tab: browse didn't open it and the user didn't lend it. Open one with navigate (without tab), or list the tabs you can use with tabs.")
    }

    /// The running call uses the tab: the tab counts as busy until the call ends, and the call's warnings include the
    /// tab's.
    pub fn note_call_tab(self: &Arc<Self>, tab: i64) {
        let Ok(id) = crate::serve::CALL.try_with(|id| *id) else { return };
        let interactive = Self::active_tool_is_interactive();
        let fresh = {
            let mut st = self.st();
            let was = st.tab_busy(tab);
            if let Some(entry) = st.tabs.get_mut(&tab) {
                entry.touch();
            }
            match st.calls.running.get_mut(&id) {
                Some(call) => {
                    if interactive {
                        call.interactive_tabs.insert(tab);
                    }
                    call.tabs.insert(tab) && !was
                }
                None => false,
            }
        };
        if fresh {
            self.refresh_presentation(tab, false);
        }
    }

    /// Marks `tab` as interactively driven by the running call (for example when `execute` invokes an interactive
    /// sub-tool through `ToolContext::check_input`, before its first CDP command).
    pub(crate) fn note_interactive_tab(&self, tab: i64) {
        let Ok(id) = crate::serve::CALL.try_with(|id| *id) else { return };
        if let Some(call) = self.st().calls.running.get_mut(&id) {
            call.interactive_tabs.insert(tab);
        }
    }

    /// Whether the tool currently running on this task (preferring an `execute` sub-tool over `execute`) is interactive.
    fn active_tool_is_interactive() -> bool {
        browse_page::with_script_tool(crate::cdp::is_interactive_tool)
            .unwrap_or_else(|| crate::serve::TOOL.try_with(|name| crate::cdp::is_interactive_tool(name)).unwrap_or(false))
    }

    /// Whether the active call is performing an interactive action on `tab`.
    pub(crate) fn call_is_interactive(&self, tab: i64) -> bool {
        if Self::active_tool_is_interactive() {
            return true;
        }
        let st = self.st();
        if let Ok(id) = crate::serve::CALL.try_with(|id| *id) {
            return st.calls.running.get(&id).is_some_and(|call| call.interactive_tabs.contains(&tab));
        }
        st.calls.running.values().any(|call| call.interactive_tabs.contains(&tab))
    }

    /// Normalizes the options an agent opens a tab with: the allowlist parsed, the group label cleaned.
    pub fn normalize_options(options: &TabOptions) -> anyhow::Result<TabOptions> {
        let allowed_origins = match &options.allowed_origins {
            Some(origins) => Some(crate::domain::normalize_origin_patterns(origins).map_err(|e| anyhow!(e))?).filter(|o| !o.is_empty()),
            None => None,
        };
        let group = options.group.as_deref().and_then(crate::registry::clean_group);
        Ok(TabOptions { group, allowed_origins, read_only: options.read_only, keep_visible: options.keep_visible, keep_open: options.keep_open, browser: options.browser.clone(), new_window: options.new_window, window_of: options.window_of.clone() })
    }

    /// Turns the idle-close exemption on or off for a tab, and tells the extension, which runs its own idle cleanup.
    /// An extension that can't hold a tab yet gets a warning on the tab instead. Returns whether the option changed.
    pub fn set_keep_open(self: &Arc<Self>, tab: i64, keep_open: bool) -> bool {
        let changed = {
            let mut st = self.st();
            match st.tabs.get_mut(&tab) {
                Some(entry) if entry.options.keep_open != keep_open => {
                    entry.options.keep_open = keep_open;
                    true
                }
                _ => false,
            }
        };
        if changed {
            let link = self.st().browser_tab(tab).map(|(link, _)| link);
            match link {
                Some(link) if link.keeps_open() => {
                    self.ext_best_effort(tab, "tabs.keepOpen", json!({ "keepOpen": keep_open }));
                }
                Some(link) if keep_open => self.warn_keep_open_unavailable(tab, &link),
                _ => {}
            }
            self.schedule_persist();
        }
        changed
    }

    /// Whether a `browser-tokens.json` entry belongs to a Firefox WebExtension pairing rather than a Chromium Link.
    fn is_ffext_pairing(st: &State, profile_key: &str, pairing: &crate::pairing::BrowserPairing) -> bool {
        pairing.driver.as_deref() == Some("firefox-webext")
            || st.drivers.iter().any(|d| d.protocol == "firefox-webext" && crate::ffext::profile_key(&d.key) == Some(profile_key))
            || st.known.contains_key(&crate::ffext::driver_key(profile_key))
    }

    /// A preference supplies the omitted `browser` argument. Only an unpinned call may use connection order.
    pub async fn target_for(self: &Arc<Self>, browser: Option<&str>) -> anyhow::Result<BrowserRef> {
        let caller = crate::serve::caller();
        let explicit = browser.map(str::trim).filter(|n| !n.is_empty());
        loop {
            let preferred = {
                let st = self.st();
                let effective = st.effective_preferred_browser(&caller).map(str::to_string);
                if let Some(name) = explicit.or(effective.as_deref())
                    && let Some(target) = st.browser_by_name(&caller, name).filter(BrowserRef::connected)
                {
                    return Ok(target);
                }
                effective
            };
            let changed = |st: &State| explicit.is_none() && st.effective_preferred_browser(&caller) != preferred.as_deref();
            let Some(name) = explicit.or(preferred.as_deref()) else {
                self.wait_for_default_browser(&caller).await;
                let st = self.st();
                if changed(&st) {
                    continue;
                }
                if let Some(browser) = st.default_browser(&caller).filter(BrowserRef::connected) {
                    return Ok(browser);
                }
                drop(st);
                bail!("{}", self.not_connected_advice());
            };

            self.auto_attach_firefox_for(Some(name)).await;
            let (wait, pending) = self.named_wait(&caller, name);
            if !wait.is_zero() {
                self.wait_until(wait, |st| {
                    changed(st) || st.browser_by_name(&caller, name).is_some_and(|b| b.connected()) || (pending && !st.driver_pending(name))
                }).await;
            }
            let st = self.st();
            if changed(&st) {
                continue;
            }
            let reason = match st.browser_by_name(&caller, name) {
                Some(target) if target.connected() => return Ok(target),
                Some(BrowserRef::Extension(link)) if link.unresponsive() => protocol::BROWSER_UNRESPONSIVE,
                Some(_) => "The browser isn't ready yet.",
                None if st.known_browser_keys(name).any(|key| crate::ffext::profile_key(key).is_some()) => "Open Firefox with the browse extension enabled.",
                None if st.known_browser_keys(name).any(|key| key.starts_with("driver:")) => "Ask the user to run `browse firefox` to connect it again.",
                None => "Check the browser id or open that browser.",
            };
            let connected = st.connected_browsers(&caller);
            if explicit.is_none() {
                bail!("Preferred browser \"{name}\" is offline. {reason} {connected} Wait for it to reconnect or pass browser: \"<id>\" to choose another browser.");
            }
            bail!("No connected browser is called \"{name}\". {reason} {connected}");
        }
    }

    /// With no preference, wait briefly for a higher [`BrowserTier`] (e.g. a paired extension) to wake.
    async fn wait_for_default_browser(self: &Arc<Self>, caller: &Caller) {
        let initial = self.st().browser_tier(caller);
        if initial >= BrowserTier::Extension {
            return;
        }
        if initial < BrowserTier::ExternalDirect {
            self.auto_attach_firefox().await;
        }
        let pairings = crate::pairing::read_browser_pairings(&self.paths);
        let (tier, wait) = {
            let st = self.st();
            let tier = st.browser_tier(caller);
            let wait = match tier {
                BrowserTier::Preferred | BrowserTier::Extension => return,
                BrowserTier::ExternalDirect => {
                    let chrome_paired = pairings.iter().any(|(k, p)| !Self::is_ffext_pairing(&st, k, p));
                    self.extension_wait_window(&st, chrome_paired, Duration::ZERO)
                }
                BrowserTier::EmbeddedFallback => self.extension_wait_window(&st, !pairings.is_empty(), Duration::ZERO),
                BrowserTier::None => self.extension_wait_window(&st, !pairings.is_empty(), FIRST_CONNECTION_WAIT),
            };
            (tier, wait)
        };
        if !wait.is_zero() {
            self.wait_until(wait, |st| st.browser_tier(caller) > tier).await;
        }
    }

    /// Says a keepOpen tab still closes when idle: the connected extension runs its own idle cleanup and can't hold
    /// one back.
    pub fn warn_keep_open_unavailable(&self, tab: i64, link: &Link) {
        let version = link.version.as_deref().map(|v| format!(" ({v})")).unwrap_or_default();
        let warning = format!("The connected browse extension{version} can't keep tabs open yet, so this tab still closes when idle. Update the extension to 0.1.2 or newer to keep it open.");
        if let Some(entry) = self.st().tabs.get_mut(&tab) {
            entry.add_warning(warning);
        }
    }

    /// Resolve a call that specifically requires a Chrome extension link.
    pub async fn link_for(self: &Arc<Self>, browser: Option<&str>) -> anyhow::Result<Arc<Link>> {
        match self.target_for(browser).await? {
            BrowserRef::Extension(link) => Ok(link),
            BrowserRef::Direct(driver) => bail!("Browser '{}' is driven directly. This call needs a browse Chrome extension.", driver.id),
        }
    }

    /// Only end the wait on driver failure if there is no independent reconnect or startup wait.
    fn named_wait(&self, caller: &Caller, name: &str) -> (Duration, bool) {
        let pairings = crate::pairing::read_browser_pairings(&self.paths);
        let st = self.st();
        let recent = |key: &str| st.last_disconnected.get(key).is_some_and(|at| at.elapsed() < RECENT_CONNECTION);
        let wanted = name.to_lowercase();
        let mut paired = st.exact_browser_key(name).is_none() && pairings.values().any(|p| {
            p.id.as_deref() == Some(&wanted) || p.name.as_deref().is_some_and(|n| n.to_lowercase() == wanted)
        });
        let mut reconnecting = name.starts_with("ws://") && recent(name);
        for key in st.known_browser_keys(name) {
            if key.starts_with("driver:") && crate::ffext::profile_key(key).is_none() {
                // A stored BiDi identity alone never dials in after a restart.
                reconnecting |= recent(key);
            } else if pairings.contains_key(crate::ffext::profile_key(key).unwrap_or(key)) {
                // Revoking an extension also closes its socket. Only paired profiles can reconnect.
                paired = true;
                reconnecting |= recent(key);
            }
        }
        let wait = if paired && self.age() < COLD_START_WAIT {
            self.cold_start_wait()
        } else if reconnecting || (paired && st.browser_by_name(caller, name).is_some()) {
            RECONNECT_WAIT
        } else {
            Duration::ZERO
        };
        if st.driver_pending(name) {
            (wait.max(RECONNECT_WAIT), wait.is_zero())
        } else {
            (wait, false)
        }
    }

    /// How long to wait for a paired/recently connected extension to come back, or `unpaired_wait` if none was seen.
    fn extension_wait_window(&self, st: &State, paired: bool, unpaired_wait: Duration) -> Duration {
        if paired && !st.connected() && self.age() < COLD_START_WAIT {
            self.cold_start_wait()
        } else if !st.links.is_empty() || st.last_connected.is_some_and(|at| at.elapsed() < RECENT_CONNECTION) {
            RECONNECT_WAIT
        } else {
            unpaired_wait
        }
    }

    pub fn not_connected_advice(&self) -> String {
        let status = self.extension_status();
        status["nextStep"].as_str().map(str::to_string).unwrap_or_else(|| "No browser is connected. Open the browser with the browse extension.".into())
    }

    fn not_connected_advice_for(&self, st: &State) -> String {
        if st.connected() { "Wait a moment for it to reconnect, then try again.".into() } else { "Ask the user to open that browser; browse picks the tab up again when it reconnects.".into() }
    }

    pub fn tab_summaries(&self) -> Vec<Value> {
        self.tab_summaries_for(&crate::serve::caller())
    }

    pub(crate) fn tab_summaries_for(&self, caller: &Caller) -> Vec<Value> {
        let st = self.st();
        let mut tabs: Vec<&crate::relay::Tab> = st.tabs.values().filter(|t| t.visible_to(caller)).collect();
        tabs.sort_by_key(|t| t.id());
        tabs.iter()
            .map(|t| {
                let browser = st.browser_id_of(t);
                let mut value = json!({
                    "tab": t.id(),
                    "targetId": t.target_id(),
                    "url": t.url,
                    "title": t.title,
                    "owner": t.owner.name(),
                    "lent": t.owner == Owner::User,
                    "browser": browser,
                    "lastUsed": t.last_used_at,
                    "busy": st.tab_busy(t.id()),
                });
                if let Some(chosen) = t.chosen() {
                    value["id"] = chosen.into();
                }
                if let Some(group) = &t.options.group {
                    value["group"] = group.clone().into();
                }
                if st.tabs.is_crashed(t.id()) {
                    value["crashed"] = true.into();
                }
                if let Some(handoff) = st.tabs.handoff(t.id()) {
                    value["handoff"] = json!(handoff.info());
                }
                value
            })
            .collect()
    }

    /// Direct tabs and lent extension tabs the relay's idle sweep would reap after `ttl`.
    #[cfg(test)]
    pub fn idle_tabs(&self, ttl: Duration) -> Vec<(i64, Owner)> {
        self.idle_candidates().into_iter().filter(|c| c.idle >= ttl).map(|c| (c.tab, c.owner)).collect()
    }

    /// Every tab the relay's own idle sweep may close or release, with how long no call used it and its browser's link.
    /// Agent-opened extension tabs are owned by the extension's `TabCleanup` alarm, which sees whether the user
    /// activated, pinned, ungrouped, or is playing audio in the tab.
    pub fn idle_candidates(&self) -> Vec<IdleCandidate> {
        let st = self.st();
        st.tabs
            .open_values()
            .filter(|t| {
                (t.is_direct() || t.owner == Owner::User)
                    && !t.options.keep_open
                    && !t.is_focused()
                    && !st.tabs.has_handoff(t.id())
                    && !st.tab_busy(t.id())
            })
            .map(|t| IdleCandidate { tab: t.id(), owner: t.owner, direct: t.is_direct(), link_key: t.link_key().to_string(), idle: t.last_used.elapsed() })
            .collect()
    }

    pub fn extension_status(&self) -> Value {
        self.extension_status_for(&crate::serve::caller())
    }

    pub(crate) fn extension_status_for(&self, caller: &Caller) -> Value {
        // Firefox's part of `nextStep`, read from disk before the state lock is taken.
        let hint = if self.st().any_connected(caller) {
            None
        } else {
            self.me().auto_attach_soon();
            let recorded = crate::firefox::read_recorded(&self.paths);
            let busy = self.firefox_busy.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let unpaired = crate::pairing::read_browser_pairings(&self.paths).is_empty();
            crate::firefox::next_step_hint(self.firefox.as_ref().filter(|_| unpaired), &recorded, &busy)
        };
        let st = self.st();
        let default_browser = st.default_browser(caller);
        let default = match &default_browser {
            Some(BrowserRef::Extension(link)) => Some(link),
            _ => st.links.iter().find(|l| l.connected()).or_else(|| st.links.first()),
        };
        let now = Instant::now();
        let refused = st.handshake.last_refused.is_some_and(|at| now - at < Duration::from_secs(65));
        let unpaired = st.handshake.last_unpaired.is_some_and(|at| now - at < crate::handshake::UNPAIRED_PRESENCE_TTL);
        let mismatch = if default.is_none() { st.handshake.mismatch.clone() } else { None };
        let paired = !crate::pairing::read_browser_pairings(&self.paths).is_empty();
        let any = st.any_connected(caller);
        let ffext_connected = st.drivers.iter().any(|d| d.protocol == "firefox-webext" && d.connected());
        let state = if st.connected() || ffext_connected {
            "connected"
        } else if mismatch.is_some() {
            "incompatible"
        } else if refused {
            "refused"
        } else if unpaired {
            "unpaired"
        } else if paired {
            "paired-offline"
        } else {
            "not-seen"
        };
        let reconnecting = state == "paired-offline" && self.age() < COLD_START_WAIT;
        let next = match state {
            "connected" => None,
            _ if default.as_ref().is_some_and(|l| l.unresponsive()) => Some(protocol::BROWSER_UNRESPONSIVE.to_string()),
            "incompatible" => {
                let (version, origin) = mismatch.clone().unwrap_or_default();
                let distribution = match origin.as_deref() {
                    Some(o) if o == protocol::stable_unpacked_origin() => Some("unpacked"),
                    Some(o) if o == format!("chrome-extension://{}", protocol::store_id()) => Some("store"),
                    _ => None,
                };
                Some(protocol::advice(version, distribution))
            }
            "refused" | "unpaired" => Some(format!(
                "{}. Run `browse install` again: it pairs the browser when it can open it, or prints a code to enter in browse's Options (`browse pair` prints one too).",
                if state == "refused" { "browse refused the pairing attempt" } else { "browse is installed but not paired" }
            )),
            "paired-offline" if reconnecting => {
                Some("The paired browser is reconnecting; try again in a few seconds.".into())
            }
            "paired-offline" => Some("The paired browser isn't connected right now: open it (the profile with browse) and check that the extension is turned on. It reconnects by itself.".into()),
            _ => Some(format!(
                "No browser has connected to browse yet. Add the browse extension from https://chromewebstore.google.com/detail/{} (if it's already added, open that browser), then run `browse install` to pair it, or `browse pair` for a code to enter in the extension.",
                protocol::store_id()
            )),
        };
        let mut browsers: Vec<Value> = st
            .links
            .iter()
            .map(|link| {
                let selected = matches!(&default_browser, Some(BrowserRef::Extension(d)) if Arc::ptr_eq(d, link));
                let mut value = json!({
                    "id": link.id,
                    "name": link.name,
                    "driver": "cdp-extension",
                    "protocol": "cdp",
                    "transport": "extension",
                    "default": selected && link.connected(),
                    "connected": link.connected(),
                    "version": link.version,
                    "tabs": st.tabs.values().filter(|t| t.link_key() == link.key).count(),
                });
                if selected && st.effective_preferred_browser(caller).is_some() {
                    value["preferred"] = true.into();
                }
                if link.unresponsive() {
                    value["unresponsive"] = true.into();
                }
                value
            })
            .collect();
        browsers.extend(st.visible_drivers(caller).map(|entry| {
            let selected = matches!(&default_browser, Some(BrowserRef::Direct(d)) if Arc::ptr_eq(d, entry));
            let mut value = json!({
                "id": entry.id,
                "name": entry.name,
                "driver": entry.protocol,
                "protocol": entry.protocol,
                "transport": entry.transport,
                "endpoint": entry.endpoint,
                "local": entry.local,
                "key": entry.key,
                "default": selected && entry.connected(),
                "connected": entry.connected(),
                "version": entry.version,
                "tabs": st.tabs.values().filter(|t| t.link_key() == entry.key && t.visible_to(caller)).count(),
            });
            if selected && st.effective_preferred_browser(caller).is_some() {
                value["preferred"] = true.into();
            }
            value
        }));
        let mut status = json!({
            // The extension's alone: `browse install` polls it to see the extension pair.
            "connected": st.connected(),
            "browserConnected": any,
            "pairingState": state,
            "version": default.as_ref().and_then(|l| l.version.clone()),
            "build": default.as_ref().and_then(|l| l.build.clone()),
            "origin": default.as_ref().and_then(|l| l.origin.clone()).or(mismatch.as_ref().and_then(|m| m.1.clone())),
            "protocolVersion": default.as_ref().and_then(|l| l.protocol.version).or(mismatch.as_ref().and_then(|m| m.0)),
            "protocolCompatible": default.as_ref().map(|l| l.protocol.compatible).or(mismatch.as_ref().map(|_| false)),
            "protocolLegacy": default.as_ref().map(|l| l.protocol.legacy),
            "reconnecting": reconnecting,
            "browsers": browsers,
            "pairingFailures": st.handshake.pairing_failures,
            "activeTargets": st.tabs.values().filter(|t| t.visible_to(caller)).count(),
        });
        if let Some(preferred) = st.effective_preferred_browser(caller) {
            status["preferredBrowser"] = preferred.into();
        }
        if let Some(next) = next.filter(|_| !any) {
            status["nextStep"] = format!("{next}{}", hint.unwrap_or_default()).into();
        }
        status
    }
}

/// The read-only flag the relay knows for a tab, whether it is attached or away (reconnecting or held across a
/// relay restart). None when nothing knows the tab.
pub(crate) fn tab_read_only(st: &crate::relay::State, tab: TabId) -> Option<bool> {
    st.tabs.options(tab).map(|options| options.read_only)
}

/// Semantic policy enforced at the `TabDriver` boundary for every protocol the relay hosts (both Chrome extension
/// tabs and direct WebDriver BiDi tabs).
pub(crate) struct RelayTabPolicy {
    pub(crate) relay: Arc<Relay>,
    pub(crate) tab: TabId,
}

pub(crate) fn handoff_blocked_message(action: &str) -> String {
    format!("browse blocked {action}: a handoff is waiting on the user in this tab; wait for them to click Continue, or call handoff with action \"cancel\" to take the tab back if they already replied in chat or no longer need it")
}

fn check_tab_input(st: &crate::relay::State, caller: &Caller, tab: TabId, action: &str) -> Result<(), String> {
    // Only tasks explicitly scoped as Caller::Internal (e.g. auto-dialog, beforeunload) bypass
    // caller visibility; an unset task-local fails closed.
    if !caller.is_internal() && st.tabs.get(&tab).is_some_and(|t| !t.visible_to(caller)) {
        return Err(format!("Tab {tab} isn't a browse tab: browse didn't open it and the user didn't lend it. Open one with navigate (without tab), or list the tabs you can use with tabs."));
    }
    if st.tabs.options(tab).is_none() {
        return Err(format!("Tab {tab} is closed"));
    }
    if st.tabs.is_closing(tab) {
        return Err(format!("Tab {tab} is closing"));
    }
    if st.tabs.is_away(tab) {
        return Err(format!("Tab {tab} isn't attached"));
    }
    // Answering a JS dialog stays allowed during a handoff so a blocking dialog can still be accepted or dismissed.
    if action != "dialog" && st.tabs.has_handoff(tab) {
        return Err(handoff_blocked_message(action));
    }
    Ok(())
}

#[async_trait]
impl TabPolicy for RelayTabPolicy {
    fn is_read_only(&self) -> bool {
        tab_read_only(&self.relay.st(), self.tab).unwrap_or(true)
    }

    async fn check_navigation(&self, url: &str) -> Result<(), String> {
        let allow_file_urls = self.relay.st().tabs.get(&self.tab).and_then(|t| t.direct()).is_some_and(|d| d.entry.allows_file_urls());
        let policy = crate::guardrails::GuardPolicy::from_env(false, allow_file_urls);
        if let Some(refusal) = crate::guardrails::guard_with("Page.navigate", &json!({ "url": url }), policy, &Vec::new) {
            return Err(refusal);
        }
        if crate::drivers::is_javascript(url) {
            return Err("browse blocked navigate to a javascript: URL: run script with the evaluate tool instead".into());
        }
        let options = self.relay.st().tabs.options(self.tab).cloned().ok_or_else(|| format!("Tab {} is closed", self.tab))?;
        match self.relay.navigation_refusal(&options, Some(self.tab), "navigate", url).await {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    fn check_input(&self, action: &str) -> Result<(), String> {
        check_tab_input(&self.relay.st(), &crate::serve::caller(), self.tab, action)
    }
}

/// The relay as `browse_core::Browser`, handed to every tool.
#[derive(Clone)]
pub struct RelayBrowser(pub Arc<Relay>);

impl RelayBrowser {
    /// Raw CDP handle for a tab (used by relay-internal CDP guardrail tests, `tab_driver` and `bring_to_front`).
    pub(crate) async fn cdp(&self, tab: TabId) -> anyhow::Result<Arc<dyn Cdp>> {
        self.0.await_tab(tab).await;
        self.0.usable_tab(tab)?;
        if self.0.is_direct_tab(tab) {
            bail!("Tab {tab} is not a CDP extension tab");
        }
        self.0.note_call_tab(tab);
        let mut st = self.0.st();
        let ext = st.tabs.get_mut(&tab).context("The tab went away")?.extension_mut().context("Tab is not a CDP extension tab")?;
        Ok(ext.cdp(&self.0, tab))
    }
}

#[async_trait]
impl Browser for RelayBrowser {
    async fn open_tab(&self, url: Option<&str>, options: &TabOptions) -> anyhow::Result<TabInfo> {
        let tab = self.0.create_tab(url, options, None, None).await?;
        self.0.note_call_tab(tab);
        let st = self.0.st();
        self.0.tab_info(&st, tab).context("The tab went away")
    }

    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
        Ok(self.0.tab_infos())
    }

    /// Through the tab's guarded CDP connection: Page.bringToFront is refused for a read-only tab and
    /// unless OPENCODE_BROWSER_ALLOW_FOREGROUND=1 (guardrails.rs), so nothing reaches Chrome otherwise.
    async fn bring_to_front(&self, tab: TabId) -> anyhow::Result<()> {
        let cdp = self.cdp(tab).await?;
        cdp.send("Page.bringToFront", json!({}), None).await.map(|_| ()).map_err(|error| anyhow!("{error}"))
    }

    async fn close_tab(&self, tab: TabId) -> anyhow::Result<()> {
        self.0.await_tab(tab).await;
        self.0.usable_tab(tab)?;
        self.0.close_or_release(tab).await?;
        Ok(())
    }

    async fn tab_driver(&self, tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
        self.0.await_tab(tab).await;
        self.0.usable_tab(tab)?;
        self.0.note_call_tab(tab);
        let mut st = self.0.st();
        let entry = st.tabs.get_mut(&tab).context("The tab went away")?;
        if let Some(driver) = &entry.driver {
            return Ok(driver.clone());
        }
        let Some(ext) = entry.extension_mut() else {
            bail!("Tab {tab} lost its browser driver");
        };
        let cdp = ext.cdp(&self.0, tab);
        let raw: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(cdp);
        let policy = Arc::new(RelayTabPolicy { relay: self.0.clone(), tab });
        let driver: Arc<dyn TabDriver> = GuardedTabDriver::new(raw, policy);
        entry.driver = Some(driver.clone());
        Ok(driver)
    }

    async fn state(&self, tab: TabId) -> anyhow::Result<Arc<TabState>> {
        self.0.await_tab(tab).await;
        {
            let st = self.0.st();
            let caller = crate::serve::caller();
            if let Some(entry) = st.tabs.get(&tab).filter(|t| t.visible_to(&caller)) {
                let (state, live) = (entry.state.clone(), !st.tabs.is_closing(tab));
                drop(st);
                // A call that starts by reading the tab's state (execute with `tab`) works in it from here on, so
                // the tab stays busy even while the call waits before its first command.
                if live {
                    self.0.note_call_tab(tab);
                }
                return Ok(state);
            }
            if let Some(known) = st.tabs.reconnect_owner_by_tab(tab) {
                return Ok(known.state.clone());
            }
            if let Some(gone) = st.tabs.gone_tab(tab).filter(|g| g.visible_to(&st, &caller)) {
                return Ok(gone.state.clone());
            }
        }
        self.0.usable_tab(tab)?;
        bail!("Tab {tab} went away")
    }

    async fn handoff(&self, tab: TabId, message: &str) -> anyhow::Result<HandoffResult> {
        self.0.await_tab(tab).await;
        self.0.usable_tab(tab)?;
        self.0.note_call_tab(tab);
        self.0.run_handoff(tab, message, crate::presentation::DEFAULT_HANDOFF_TIMEOUT).await
    }

    fn set_busy(&self, tab: TabId, key: &str, busy: bool) {
        let changed = {
            let mut st = self.0.st();
            st.last_activity = Instant::now();
            let was = st.tab_busy(tab);
            let Some(entry) = st.tabs.get_mut(&tab) else { return };
            let key_changed = if busy { entry.busy_keys.insert(key.to_string()) } else { entry.busy_keys.remove(key) };
            entry.touch();
            was != st.tab_busy(tab) || (key == "recording" && key_changed)
        };
        if changed {
            self.0.refresh_presentation(tab, false);
        }
    }

    async fn human_input(&self, tab: TabId) -> bool {
        let link = self.0.st().browser_tab(tab).map(|(link, _)| link);
        match link {
            Some(link) => self.0.human_input_for_link(&link),
            None => crate::settings::human_input_override().unwrap_or(true),
        }
    }

    async fn lab_enabled(&self, tab: TabId, lab: &str) -> bool {
        let link = self.0.st().browser_tab(tab).map(|(link, _)| link);
        link.is_some_and(|link| link.lab_enabled(lab))
    }

    async fn connected_locally(&self, tab: TabId) -> bool {
        let st = self.0.st();
        if let Some(direct) = st.tabs.get(&tab).and_then(|t| t.direct()) {
            return direct.entry.local;
        }
        st.browser_tab(tab).map(|(link, _)| link.local).unwrap_or(false)
    }

    async fn read_only(&self, tab: TabId) -> bool {
        if tab_read_only(&self.0.st(), tab) == Some(true) {
            return true;
        }
        if !self.0.st().tabs.contains_key(&tab) {
            self.0.await_tab(tab).await;
        }
        tab_read_only(&self.0.st(), tab).unwrap_or(true)
    }

    async fn check_input(&self, tab: TabId, action: &str) -> Result<(), String> {
        if self.0.st().tabs.is_away(tab) {
            self.0.await_tab(tab).await;
        }
        check_tab_input(&self.0.st(), &crate::serve::caller(), tab, action)?;
        if crate::cdp::is_interactive_tool(action) {
            self.0.note_interactive_tab(tab);
        }
        Ok(())
    }

    /// A numeric tab id, or a caller-chosen id like `work-mail`.
    fn resolve_tab(&self, value: &Value) -> anyhow::Result<TabId> {
        match browse_core::tab_argument(value)? {
            browse_core::TabArg::Id(tab) => Ok(tab),
            browse_core::TabArg::Chosen(chosen) => self.0.resolve_chosen_tab(&chosen),
        }
    }

    fn resolve_tab_for_cancel(&self, value: &Value) -> anyhow::Result<TabId> {
        match browse_core::tab_argument(value)? {
            browse_core::TabArg::Id(tab) => Ok(tab),
            browse_core::TabArg::Chosen(chosen) => self.0.resolve_chosen_tab_including_away(&chosen),
        }
    }
}

impl Relay {
    /// The tab a caller-chosen id like `work-mail` stands for, or why it can't be used.
    pub fn resolve_chosen_tab(&self, chosen: &str) -> anyhow::Result<TabId> {
        self.resolve_chosen_tab_for(&crate::serve::caller(), chosen)
    }

    pub(crate) fn resolve_chosen_tab_for(&self, caller: &Caller, chosen: &str) -> anyhow::Result<TabId> {
        self.resolve_chosen_tab_inner(caller, chosen, false)
    }

    /// Atomically resolves an active or `Away` caller-chosen id under one state lock without waiting for reconnect.
    pub fn resolve_chosen_tab_including_away(&self, chosen: &str) -> anyhow::Result<TabId> {
        self.resolve_chosen_tab_inner(&crate::serve::caller(), chosen, true)
    }

    fn resolve_chosen_tab_inner(&self, caller: &Caller, chosen: &str, allow_away: bool) -> anyhow::Result<TabId> {
        if !browse_core::valid_chosen_id(chosen) {
            bail!("tab must be a numeric tab id (from navigate or tabs) or a chosen id like `work-mail` (lowercase letters, digits and dashes, starting with a letter), not {chosen:?}");
        }
        let st = self.st();
        if let Some(tab) = st.tabs.tab_by_chosen(chosen) {
            if st.tabs.get(&tab).is_some_and(|t| t.visible_to(caller)) {
                return Ok(tab);
            }
            bail!("No tab has the id `{chosen}`. Open it with tabs {{ action: \"new\", id: \"{chosen}\", url }}; tabs lists the tabs you can use.");
        }
        if let Some(tab) = st.tabs.away_tab_by_chosen(chosen) {
            if allow_away {
                return Ok(tab);
            }
            bail!("`{chosen}` is in a browser that isn't connected right now. Open that browser and try again; browse gives the tab back when it reconnects.");
        }
        if let Some(gone) = st.tabs.gone_tab_by_chosen(chosen).filter(|g| g.visible_to(&st, caller)) {
            bail!("`{chosen}` is gone ({}). Open it again with tabs {{ action: \"new\", id: \"{chosen}\", url }}, or list the tabs you can use with tabs.", gone.why);
        }
        bail!("No tab has the id `{chosen}`. Open it with tabs {{ action: \"new\", id: \"{chosen}\", url }}; tabs lists the tabs you can use.")
    }
}
