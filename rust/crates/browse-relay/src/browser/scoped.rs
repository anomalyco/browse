//! The relay as one caller sees it: shared tabs and that caller's own in-app pane, nothing else.

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use browse_core::{Browser, GuardedTabDriver, HandoffResult, TabDriver, TabId, TabInfo, TabOptions, TabState};
use serde_json::{Value, json};

use super::{RelayBrowser, RelayTabPolicy, check_tab_input, tab_read_only, unknown_tab_error};
use crate::config::IN_APP_KEY;
use crate::relay::{Caller, LATE_SESSION_WAIT, PaneId, Relay, State, TabOwner};
use crate::tabs::{navigation_target, waits_for_session};

/// Extra time a call that opens an in-app tab gets: a cold embedded browser can take most of a minute.
const PANE_OPEN_GRACE: Duration = Duration::from_secs(60);

/// A tab id the caller may name: a shared one, or one in the caller's live pane. Only [`ScopedBrowser::admit`] makes
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Admitted(i64);

impl Admitted {
    pub fn id(self) -> i64 {
        self.0
    }
}

#[derive(Clone)]
pub struct ScopedBrowser {
    relay: Arc<Relay>,
    caller: Caller,
    call: Arc<CallScope>,
}

/// What one call learned and opened, shared by every tool it runs.
#[derive(Default)]
struct CallScope {
    /// The caller's pane as last seen, used only to release busy marks after the caller left it.
    bound_pane: Mutex<Option<PaneId>>,
    /// When the one wait this call gets for a late session ends: opens inside `execute` share it.
    late_until: OnceLock<tokio::time::Instant>,
    /// Tabs [`Browser::open_tab`] returned to this call, each of which it may abandon once.
    opened_tabs: Mutex<HashSet<TabId>>,
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ScopedBrowser {
    pub fn new(relay: Arc<Relay>, caller: Caller) -> Self {
        let scoped = Self { relay, caller, call: Arc::default() };
        if scoped.caller != Caller::Shared {
            scoped.has_pane();
        }
        scoped
    }

    #[cfg(test)]
    pub(crate) fn waited_late(&self) -> bool {
        self.call.late_until.get().is_some()
    }

    fn bind(&self, pane: PaneId) {
        *held(&self.call.bound_pane) = Some(pane);
    }

    /// The relay view behind a tool's browser.
    pub(crate) fn of(browser: &dyn Browser) -> anyhow::Result<Cow<'_, Self>> {
        let host = browser.host();
        if let Some(scoped) = host.and_then(|host| host.downcast_ref::<Self>()) {
            return Ok(Cow::Borrowed(scoped));
        }
        match host.and_then(|host| host.downcast_ref::<RelayBrowser>()) {
            Some(shared) => Ok(Cow::Owned(shared.scoped())),
            None => Err(anyhow!("This tool runs only inside the browse relay")),
        }
    }

    pub(crate) fn relay(&self) -> &Arc<Relay> {
        &self.relay
    }

    pub(crate) fn caller(&self) -> &Caller {
        &self.caller
    }

    pub fn admit(&self, tab: TabId) -> Option<Admitted> {
        if TabOwner::of(tab) == TabOwner::Shared { Some(Admitted(tab)) } else { self.admit_in(&self.relay.st(), tab) }
    }

    pub(crate) fn admit_in(&self, st: &State, tab: TabId) -> Option<Admitted> {
        if !st.may_name(&self.caller, tab) {
            return None;
        }
        if let TabOwner::Pane(pane) = TabOwner::of(tab) {
            self.bind(pane);
        }
        Some(Admitted(tab))
    }

    /// Admits a tab this call just opened. One in a pane the caller left meanwhile closes: nobody will learn its id.
    pub(crate) async fn admit_opened(&self, tab: TabId) -> anyhow::Result<Admitted> {
        match self.admitted(tab) {
            Err(error) => {
                let _ = self.discard(tab).await;
                Err(error)
            }
            admitted => admitted,
        }
    }

    /// Closes a pane tab this call opened, whether or not the caller still belongs there. Pane ids are never reused,
    /// so the id names that one tab. The close finishes even if nobody waits for it.
    async fn discard(&self, tab: TabId) -> anyhow::Result<()> {
        let relay = self.relay.clone();
        tokio::spawn(async move {
            relay.usable_tab(tab)?;
            relay.close_or_release(tab).await.map(drop)
        })
        .await?
    }

    /// [`Self::admit`], or the error an unknown tab gets.
    pub(crate) fn admitted(&self, tab: TabId) -> anyhow::Result<Admitted> {
        self.admit(tab).ok_or_else(|| unknown_tab_error(tab))
    }

    /// An admitted tab calls can use now.
    pub(crate) async fn usable(&self, tab: TabId) -> anyhow::Result<Admitted> {
        let admitted = self.admitted(tab)?;
        self.relay.await_tab(tab).await;
        self.relay.usable_tab(tab)?;
        self.admitted(admitted.id())
    }

    pub(crate) fn has_pane(&self) -> bool {
        let pane = self.relay.st().pane_of(&self.caller).map(|pane| pane.id);
        pane.inspect(|pane| self.bind(*pane)).is_some()
    }

    pub(crate) fn resolve_chosen(&self, chosen: &str, allow_away: bool) -> anyhow::Result<TabId> {
        self.relay.resolve_chosen_tab_for(&self.caller, chosen, allow_away)
    }

    pub(crate) async fn await_chosen(&self, chosen: &str) -> anyhow::Result<TabId> {
        self.relay.await_chosen_tab_for(&self.caller, chosen).await;
        self.resolve_chosen(chosen, false)
    }

    pub(crate) fn tab_infos(&self) -> Vec<TabInfo> {
        let st = self.relay.st();
        let mut ids: Vec<i64> = st.visible_tables(&self.caller).flat_map(|table| table.open_values()).map(|t| t.id()).collect();
        ids.sort();
        ids.into_iter().filter_map(|tab| self.relay.tab_info(&st, tab)).collect()
    }

    pub(crate) fn tab_summaries(&self) -> Vec<Value> {
        self.relay.tab_summaries_for(&self.caller)
    }

    /// `extension_status`, plus this caller's pane when it has one.
    pub(crate) fn status(&self) -> Value {
        let mut status = self.relay.extension_status();
        if self.caller == Caller::Shared {
            return status;
        }
        let known = self.relay.external_known();
        let st = self.relay.st();
        let Some(pane) = st.pane_of(&self.caller) else { return status };
        let default = self.relay.pane_is_default(&st, known);
        let entry = &pane.entry;
        if let Some(browsers) = status["browsers"].as_array_mut() {
            if default {
                browsers.iter_mut().for_each(|browser| browser["default"] = false.into());
            }
            browsers.push(json!({
                "id": entry.id,
                "name": entry.name,
                "driver": entry.protocol,
                "protocol": entry.protocol,
                "transport": entry.transport,
                "endpoint": entry.endpoint,
                "local": entry.local,
                "key": IN_APP_KEY,
                "default": default,
                "connected": true,
                "version": entry.version,
                "tabs": pane.tabs.active_count(),
            }));
        }
        status["browserConnected"] = true.into();
        status["activeTargets"] = (st.tabs.active_count() + pane.tabs.active_count()).into();
        if let Some(map) = status.as_object_mut() {
            map.remove("nextStep");
        }
        status
    }
}

#[async_trait]
impl Browser for ScopedBrowser {
    async fn open_tab(&self, url: Option<&str>, options: &TabOptions) -> anyhow::Result<TabInfo> {
        self.prepare_open(options.browser.as_deref(), Some(navigation_target(url.filter(|u| !u.is_empty()).unwrap_or("about:blank"), options))).await;
        let tab = self.relay.create_tab_for(&self.caller, url, options, None, None, None).await?;
        self.relay.note_call_tab(self.admit_opened(tab).await?);
        let st = self.relay.st();
        let info = self.relay.tab_info(&st, tab).context("The tab went away")?;
        if self.caller != Caller::Shared {
            held(&self.call.opened_tabs).insert(tab);
        }
        Ok(info)
    }

    async fn abandon_new_tab(&self, tab: TabId) -> anyhow::Result<()> {
        let own = held(&self.call.opened_tabs).remove(&tab);
        // Shared tabs need no pass, and a shared id can come to mean another tab.
        if own && TabOwner::of(tab).is_pane() { self.discard(tab).await } else { self.close_tab(tab).await }
    }

    async fn prepare_open(&self, browser: Option<&str>, url: Option<&str>) {
        if self.caller == Caller::Shared {
            return;
        }
        if waits_for_session(browser, url) && self.relay.may_be_late(&self.caller) {
            let deadline = *self.call.late_until.get_or_init(|| tokio::time::Instant::now() + LATE_SESSION_WAIT);
            self.relay.await_pane(&self.caller, deadline).await;
        }
        self.has_pane();
    }

    async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
        Ok(self.tab_infos())
    }

    /// Through the tab's guarded CDP connection: Page.bringToFront is refused for a read-only tab and
    /// unless OPENCODE_BROWSER_ALLOW_FOREGROUND=1 (guardrails.rs), so nothing reaches Chrome otherwise.
    async fn bring_to_front(&self, tab: TabId) -> anyhow::Result<()> {
        let tab = self.admitted(tab)?.id();
        let cdp = RelayBrowser(self.relay.clone()).cdp(tab).await?;
        cdp.send("Page.bringToFront", json!({}), None).await.map(|_| ()).map_err(|error| anyhow!("{error}"))
    }

    async fn close_tab(&self, tab: TabId) -> anyhow::Result<()> {
        let tab = self.usable(tab).await?.id();
        self.relay.close_or_release(tab).await?;
        Ok(())
    }

    async fn tab_driver(&self, tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
        let admitted = self.usable(tab).await?;
        self.relay.note_call_tab(admitted);
        let mut st = self.relay.st();
        let entry = st.table_of_mut(tab).get_mut(&tab).context("The tab went away")?;
        if let Some(driver) = &entry.driver {
            return Ok(driver.clone());
        }
        let Some(ext) = entry.extension_mut() else {
            bail!("Tab {tab} lost its browser driver");
        };
        let cdp = ext.cdp(&self.relay, tab);
        let raw: Arc<dyn TabDriver> = browse_cdp::CdpTabDriver::new(cdp);
        let policy = Arc::new(RelayTabPolicy { relay: self.relay.clone(), tab });
        let driver: Arc<dyn TabDriver> = GuardedTabDriver::new(raw, policy);
        entry.driver = Some(driver.clone());
        Ok(driver)
    }

    async fn state(&self, tab: TabId) -> anyhow::Result<Arc<TabState>> {
        let admitted = self.admitted(tab)?;
        self.relay.await_tab(tab).await;
        {
            let st = self.relay.st();
            if let Some(entry) = st.table_of(tab).get(&tab) {
                let (state, live) = (entry.state.clone(), !st.table_of(tab).is_closing(tab));
                drop(st);
                // A call that starts by reading the tab's state (execute with `tab`) works in it from here on, so
                // the tab stays busy even while the call waits before its first command.
                if live {
                    self.relay.note_call_tab(admitted);
                }
                return Ok(state);
            }
            if let Some(known) = st.table_of(tab).reconnect_owner_by_tab(tab) {
                return Ok(known.state.clone());
            }
            if let Some(gone) = st.table_of(tab).gone_tab(tab) {
                return Ok(gone.state.clone());
            }
        }
        self.relay.usable_tab(tab)?;
        bail!("Tab {tab} went away")
    }

    async fn handoff(&self, tab: TabId, message: &str) -> anyhow::Result<HandoffResult> {
        let admitted = self.usable(tab).await?;
        self.relay.note_call_tab(admitted);
        self.relay.run_handoff(tab, message, crate::presentation::DEFAULT_HANDOFF_TIMEOUT).await
    }

    fn set_busy(&self, tab: TabId, key: &str, busy: bool) {
        let changed = {
            let mut st = self.relay.st();
            let own_release = !busy && matches!(TabOwner::of(tab), TabOwner::Pane(p) if *held(&self.call.bound_pane) == Some(p));
            if self.admit_in(&st, tab).is_none() && !own_release {
                return;
            }
            st.last_activity = Instant::now();
            let was = st.tab_busy(tab);
            let Some(entry) = st.table_of_mut(tab).get_mut(&tab) else { return };
            let key_changed = if busy { entry.busy_keys.insert(key.to_string()) } else { entry.busy_keys.remove(key) };
            entry.touch();
            was != st.tab_busy(tab) || (key == "recording" && key_changed)
        };
        if changed {
            self.relay.refresh_presentation(tab, false);
        }
    }

    async fn human_input(&self, tab: TabId) -> bool {
        let link = self.relay.st().browser_tab(tab).map(|(link, _)| link);
        match link {
            Some(link) => self.relay.human_input_for_link(&link),
            None => crate::settings::human_input_override().unwrap_or(true),
        }
    }

    async fn lab_enabled(&self, tab: TabId, lab: &str) -> bool {
        crate::settings::labs_override().contains(&lab)
            || (self.admit(tab).is_some() && self.relay.st().browser_tab(tab).is_some_and(|(link, _)| link.lab_enabled(lab)))
    }

    async fn connected_locally(&self, tab: TabId) -> bool {
        let st = self.relay.st();
        if self.admit_in(&st, tab).is_none() {
            return false;
        }
        if let Some(direct) = st.table_of(tab).get(&tab).and_then(|t| t.direct()) {
            return direct.entry.local;
        }
        st.browser_tab(tab).map(|(link, _)| link.local).unwrap_or(false)
    }

    async fn read_only(&self, tab: TabId) -> bool {
        if self.admit(tab).is_none() {
            return true;
        }
        if tab_read_only(&self.relay.st(), tab) == Some(true) {
            return true;
        }
        if !self.relay.st().table_of(tab).contains_key(&tab) {
            self.relay.await_tab(tab).await;
        }
        tab_read_only(&self.relay.st(), tab).unwrap_or(true)
    }

    async fn check_input(&self, tab: TabId, action: &str) -> Result<(), String> {
        let admitted = self.admit(tab).ok_or_else(|| format!("Tab {tab} is closed"))?;
        if self.relay.st().table_of(tab).is_away(tab) {
            self.relay.await_tab(tab).await;
        }
        check_tab_input(&self.relay.st(), tab, action)?;
        if crate::cdp::is_interactive_tool(action) {
            self.relay.note_interactive_tab(admitted);
        }
        Ok(())
    }

    /// A numeric tab id, or a caller-chosen id like `work-mail`.
    fn resolve_tab(&self, value: &Value) -> anyhow::Result<TabId> {
        match browse_core::tab_argument(value)? {
            browse_core::TabArg::Id(tab) => Ok(tab),
            browse_core::TabArg::Chosen(chosen) => self.resolve_chosen(&chosen, false),
        }
    }

    fn resolve_tab_for_cancel(&self, value: &Value) -> anyhow::Result<TabId> {
        match browse_core::tab_argument(value)? {
            browse_core::TabArg::Id(tab) => Ok(tab),
            browse_core::TabArg::Chosen(chosen) => self.resolve_chosen(&chosen, true),
        }
    }
    fn host(&self) -> Option<&dyn Any> {
        Some(self)
    }
    fn accepts_scheme(&self, scheme: &str) -> bool {
        scheme == "artifact" && self.has_pane()
    }
    fn open_grace(&self, browser: Option<&str>, url: Option<&str>) -> Duration {
        if self.relay.routes_to_pane(&self.caller, browser, url) { PANE_OPEN_GRACE } else { Duration::ZERO }
    }
}
