//! Opening an agent's new tab: which browser and window it goes in, and its first navigation.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use browse_core::{TabOptions, TargetId};
use serde_json::{Value, json};

use crate::browser::BrowserRef;
use crate::config::is_reserved_name;
use crate::drivers::DirectPlacement;
use crate::guardrails::{local_scheme, navigation_guard};
use crate::link::Link;
use crate::observe::url_allowed;
use crate::protocol::{CAPABILITY_TAB_WINDOWS, short_url};
use crate::relay::{Caller, ChosenClaim, ChosenId, DriverEntry, IN_APP_UNAVAILABLE, Relay, ReserveChosen, Tab, TabOwner};
use crate::rlog;

use super::{Attach, target_info};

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

const WINDOW_TAB_GONE: &str = "The tab named for the window is gone or in a window tabs can't open in";

/// Where a pane caller's new tab, or one explicitly asking for in-app, goes.
pub(crate) enum Route {
    Pane(Arc<DriverEntry>),
    /// An external browser. `named`: the `browser` a pane caller asked for. `target`: decided already.
    External { hint: bool, named: Option<String>, target: Option<BrowserRef> },
}

/// Holds a `tabs new` reservation in the table it was made in.
pub(crate) struct Reservation<'a> {
    relay: &'a Relay,
    owner: TabOwner,
    claim: Option<ChosenClaim>,
}

impl Reservation<'_> {
    pub(crate) fn chosen(&self) -> Option<ChosenId> {
        self.claim.clone().map(ChosenId::Reserved)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            self.relay.st().table_for_mut(self.owner).release_chosen(&claim.id, claim.token);
        }
    }
}

fn navigation_target<'a>(url: &'a str, options: &'a TabOptions) -> &'a str {
    if url == "about:blank" { options.initial_url.as_deref().unwrap_or(url) } else { url }
}

/// Whether a tab bound for `url` that names `browser` explicitly wants an in-app pane.
fn wants_pane(browser: Option<&str>, url: Option<&str>) -> bool {
    match browser {
        Some(name) => is_reserved_name(name),
        None => url.and_then(local_scheme).is_some(),
    }
}

impl Relay {
    /// Before a tool runs: an explicit in-app or artifact: request from a session the host may be about to announce
    /// waits for that, since `Browser::accepts_scheme` can't.
    pub(crate) async fn await_late_session(&self, caller: &Caller, tool: &str, args: &Value) {
        let new_tab = (tool == "navigate" && args.get("tab").is_none_or(Value::is_null)) || (tool == "tabs" && args["action"].as_str().map(str::trim) == Some("new"));
        let browser = args["browser"].as_str().map(str::trim).filter(|b| !b.is_empty());
        if new_tab && caller.session().is_some() && browser.map_or_else(|| args["url"].as_str().and_then(local_scheme) == Some("artifact"), is_reserved_name) {
            self.await_pane(caller).await;
        }
    }

    /// Whether this open would go to the caller's pane now, without waiting.
    pub(crate) fn routes_to_pane(&self, caller: &Caller, browser: Option<&str>, url: Option<&str>) -> bool {
        if self.st().pane_of(caller).is_none() {
            return false;
        }
        wants_pane(browser, url) || (browser.is_none() && self.pane_default_for(caller))
    }

    /// None: the caller has nothing to do with panes, and creation goes as it always did.
    async fn route(&self, caller: &Caller, url: &str, options: &TabOptions) -> anyhow::Result<Option<Route>> {
        let target = navigation_target(url, options);
        let browser = options.browser.as_deref();
        let wanted = match browser {
            _ if options.window_of.is_some() => false,
            Some(name) => {
                if is_reserved_name(name) {
                    return match self.await_pane(caller).await {
                        Some(entry) => Ok(Some(Route::Pane(entry))),
                        None => bail!(IN_APP_UNAVAILABLE),
                    };
                }
                false
            }
            None => wants_pane(None, Some(target)),
        };
        if caller.session().is_none() {
            return Ok(None);
        }
        let entry = if wanted && local_scheme(target) == Some("artifact") { self.await_pane(caller).await } else { self.st().pane_entry(caller) };
        let Some(entry) = entry else { return Ok(None) };
        if options.window_of.is_some() {
            return Ok(Some(Route::External { hint: false, named: browser.map(str::to_string), target: None }));
        }
        if wanted || (browser.is_none() && self.pane_default_for(caller)) {
            return Ok(Some(Route::Pane(entry)));
        }
        if let Some(refusal) = navigation_guard("Target.createTarget", target, TabOwner::Shared, Some(browser.unwrap_or_default())) {
            bail!(refusal);
        }
        Ok(Some(Route::External { hint: browser.is_none(), named: browser.map(str::to_string), target: None }))
    }

    async fn external_target(self: &Arc<Self>, browser: Option<&str>, hint: bool) -> anyhow::Result<BrowserRef> {
        self.target_for(browser).await.map_err(|error| {
            if hint { anyhow::anyhow!("{error} Or pass browser: \"in-app\" to open without your external browser's logins.") } else { error }
        })
    }

    /// Claims `id` for a `tabs new` before it opens: `Err` carries why it can't be (the tab exists, is away or busy).
    pub(crate) async fn claim_chosen(
        self: &Arc<Self>,
        caller: &Caller,
        id: &str,
        url: Option<&str>,
        options: &TabOptions,
    ) -> anyhow::Result<Result<(Reservation<'_>, Option<Route>), ReserveChosen>> {
        let claim = |owner: TabOwner, outcome: ReserveChosen, route: Option<Route>| match outcome {
            ReserveChosen::Reserved(token) => Ok((Reservation { relay: self, owner, claim: Some(ChosenClaim { id: id.to_string(), token }) }, route)),
            other => Err(other),
        };
        let url = url.filter(|u| !u.is_empty()).unwrap_or("about:blank");
        let explicit = options.browser.as_deref();
        if explicit.is_some_and(is_reserved_name) {
            self.await_pane(caller).await;
        }
        let pane = self.st().pane_of(caller).map(|pane| pane.id);
        let Some(pane) = pane else {
            if explicit.is_some_and(is_reserved_name) {
                bail!(IN_APP_UNAVAILABLE);
            }
            self.await_chosen_tab(id).await;
            let outcome = self.st().tabs.reserve_chosen(id);
            return Ok(claim(TabOwner::Shared, outcome, None));
        };
        let mut route = None;
        let owner = if options.window_of.is_some() {
            let named = self.named_window_tab(caller, options.window_of.as_deref().unwrap_or_default()).await?;
            if !self.st().may_name(caller, named) || (TabOwner::of(named).is_pane() && self.direct_tab_of(named).is_none()) {
                bail!(WINDOW_TAB_GONE);
            }
            TabOwner::of(named)
        } else if explicit.is_some_and(is_reserved_name) {
            TabOwner::Pane(pane)
        } else if explicit.is_some() {
            TabOwner::Shared
        } else {
            self.await_chosen_tab_for(caller, id).await;
            {
                let mut guard = self.st();
                let st = &mut *guard;
                if let Some(existing) = existing_chosen(st, pane, id)? {
                    return Ok(Err(existing));
                }
            }
            let mut picked = self.route(caller, url, &Self::normalize_options(options)?).await?.context("The tab went away")?;
            let owner = match &mut picked {
                Route::Pane(entry) => entry.owner,
                Route::External { hint, target, .. } => {
                    *target = Some(self.external_target(None, *hint).await?);
                    TabOwner::Shared
                }
            };
            route = Some(picked);
            owner
        };
        if owner == TabOwner::Shared && (explicit.is_some() || options.window_of.is_some()) {
            self.await_chosen_tab(id).await;
        }
        let mut guard = self.st();
        let st = &mut *guard;
        if explicit.is_none()
            && options.window_of.is_none()
            && let Some(existing) = existing_chosen(st, pane, id)?
        {
            return Ok(Err(existing));
        }
        if let TabOwner::Pane(pane) = owner
            && st.pane_of(caller).is_none_or(|own| own.id != pane)
        {
            bail!(IN_APP_UNAVAILABLE);
        }
        let outcome = st.table_for_mut(owner).reserve_chosen(id);
        Ok(claim(owner, outcome, route))
    }

    async fn open_pane_tab(self: &Arc<Self>, entry: Arc<DriverEntry>, caller: &Caller, url: &str, options: &TabOptions, chosen: Option<ChosenId>, placement: DirectPlacement) -> anyhow::Result<i64> {
        // The guard preflights the URL the new tab is about to load before a blank one opens.
        if let Some(refusal) = options.initial_url.as_deref().and_then(|url| navigation_guard("Target.createTarget", url, entry.owner, None)) {
            bail!(refusal);
        }
        self.create_tab_direct_reserved(entry, Some(url), options, None, chosen, placement, None, caller.session()).await
    }

    async fn named_window_tab(&self, caller: &Caller, named: &str) -> anyhow::Result<i64> {
        Ok(match browse_core::tab_argument(&json!(named))? {
            browse_core::TabArg::Id(tab) => tab,
            browse_core::TabArg::Chosen(chosen) => {
                self.await_chosen_tab_for(caller, &chosen).await;
                self.resolve_chosen_tab_for(caller, &chosen, false)?
            }
        })
    }
}

/// What `id` already is across a pane and the shared table.
fn existing_chosen(st: &mut crate::relay::State, pane: crate::relay::PaneId, id: &str) -> anyhow::Result<Option<ReserveChosen>> {
    let Some(live) = st.panes.get_mut(&pane) else { bail!(IN_APP_UNAVAILABLE) };
    let probe = |table: &mut crate::relay::TabTable| match table.reserve_chosen(id) {
        ReserveChosen::Reserved(token) => {
            table.release_chosen(id, token);
            None
        }
        other => Some(other),
    };
    let (hosted, shared) = (probe(&mut live.tabs), probe(&mut st.tabs));
    match (hosted, shared) {
        (Some(ReserveChosen::Live(p) | ReserveChosen::Away(p)), Some(ReserveChosen::Live(s) | ReserveChosen::Away(s))) => {
            Err(crate::browser::ambiguous_chosen(st, id, p, s))
        }
        (hosted, shared) => Ok(hosted.or(shared)),
    }
}
impl Relay {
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
        self.create_tab_for(&Caller::Shared, url, options, opener, chosen.map(|id| ChosenId::Unreserved(id.to_string())), None).await
    }

    /// `create_tab_reserved` for `caller`, optionally along a route `claim_chosen` already picked.
    pub(crate) async fn create_tab_for(
        self: &Arc<Self>,
        caller: &Caller,
        url: Option<&str>,
        options: &TabOptions,
        opener: Option<i64>,
        chosen: Option<ChosenId>,
        routed: Option<Route>,
    ) -> anyhow::Result<i64> {
        let url = url.filter(|u| !u.is_empty()).unwrap_or("about:blank");
        let mut options = Self::normalize_options(options)?;
        let target = navigation_target(url, &options).to_string();
        let route = match routed {
            Some(route) => Some(route),
            None => self.route(caller, url, &options).await?,
        };
        if let Some(Route::Pane(entry)) = route {
            if options.new_window && options.window_of.is_some() {
                bail!("Give newWindow or windowOf, not both.");
            }
            let placement = if options.new_window { DirectPlacement::NewWindow } else { DirectPlacement::Auto };
            return self.open_pane_tab(entry, caller, url, &options, chosen, placement).await;
        }
        let (scoped, hint, named, decided) = match route {
            Some(Route::External { hint, named, target }) => (true, hint, named, target),
            _ => (false, false, None, None),
        };
        // With a pane, which schemes may open depends on where the tab goes.
        if !scoped {
            for url in [url, target.as_str()] {
                if let Some(refusal) = navigation_guard("Target.createTarget", url, TabOwner::Shared, None) {
                    bail!(refusal);
                }
            }
        }
        if let Some(refusal) = self.navigation_refusal(&options, None, "Target.createTarget", url).await {
            bail!(refusal);
        }
        let external = |name: Option<&str>| -> anyhow::Result<()> {
            let named = named.as_deref().or(name).unwrap_or_default();
            for url in [url, target.as_str()] {
                if scoped && let Some(refusal) = navigation_guard("Target.createTarget", url, TabOwner::Shared, Some(named)) {
                    bail!(refusal);
                }
            }
            Ok(())
        };
        // One tab's request: the tab doesn't keep it, so its popups and later tabs don't open windows of their own.
        options.initial_url = None;
        let new_window = std::mem::take(&mut options.new_window);
        let window_of = options.window_of.take();
        if new_window && window_of.is_some() {
            bail!("Give newWindow or windowOf, not both.");
        }
        let placed = new_window || window_of.is_some();
        // windowOf names a tab: the new one goes in its browser, beside it.
        let named_tab = match &window_of {
            Some(named) => Some((named.to_string(), self.named_window_tab(caller, named).await?)),
            None => None,
        };
        let opener = opener.filter(|o| !TabOwner::of(*o).is_pane());
        let direct_opener = opener.and_then(|o| self.st().tabs.get(&o).and_then(Tab::direct).map(|d| d.entry.clone()));
        if let Some(entry) = direct_opener {
            let placement = if new_window {
                DirectPlacement::NewWindow
            } else if let Some((named, tab)) = &named_tab {
                match self.direct_tab_of(*tab).filter(|(beside, _)| !beside.owner.is_pane()) {
                    Some((beside, target)) if beside.key == entry.key => DirectPlacement::Beside(TargetId::from(target)),
                    Some(_) => bail!("windowOf: tab {named} is in another browser than {}.", entry.name),
                    None if *tab >= crate::relay::DIRECT_TAB_BASE => bail!("The tab named for the window is gone or in a window tabs can't open in"),
                    None => bail!("windowOf: tab {named} isn't in {}; a tab opened from one of its tabs stays in that browser.", entry.name),
                }
            } else {
                DirectPlacement::Auto
            };
            external(Some(&entry.id))?;
            return self
                .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override(), None)
                .await;
        }
        // windowOf naming a direct tab goes in that tab's browser, beside it.
        if let Some((named, tab)) = &named_tab {
            let found = if self.st().may_name(caller, *tab) { self.direct_tab_of(*tab) } else { None };
            match found {
                Some((entry, target)) => {
                    if let Some(wanted) = options.browser.as_deref()
                        && !(entry.owner.is_pane() && is_reserved_name(wanted))
                        && self.st().driver_by_name(wanted).is_none_or(|named| named.key != entry.key)
                    {
                        bail!("windowOf: tab {named} is in another browser than {wanted}.");
                    }
                    let placement = DirectPlacement::Beside(TargetId::from(target));
                    if entry.owner.is_pane() {
                        return self.open_pane_tab(entry, caller, url, &options, chosen, placement).await;
                    }
                    external(Some(&entry.id))?;
                    return self
                        .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override(), None)
                        .await;
                }
                None if *tab >= crate::relay::DIRECT_TAB_BASE => bail!(WINDOW_TAB_GONE),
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
            (None, None) => match match decided {
                Some(decided) => decided,
                None => self.external_target(options.browser.as_deref(), hint).await?,
            } {
                crate::browser::BrowserRef::Extension(link) => link,
                crate::browser::BrowserRef::Direct(entry) => {
                    let placement = if new_window { DirectPlacement::NewWindow } else { DirectPlacement::Auto };
                    external(Some(&entry.id))?;
                    return self
                        .create_tab_direct_reserved(entry, Some(url), &options, opener, chosen, placement, crate::settings::agent_window_override(), None)
                        .await;
                }
            },
        };
        external(Some(&link.id))?;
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
