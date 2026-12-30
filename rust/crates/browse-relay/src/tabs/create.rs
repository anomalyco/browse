//! Opening an agent's new tab: which browser and window it goes in, and its first navigation.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use browse_core::{TabOptions, TargetId};
use serde_json::{Value, json};

use crate::drivers::DirectPlacement;
use crate::link::Link;
use crate::observe::url_allowed;
use crate::protocol::{CAPABILITY_TAB_WINDOWS, short_url};
use crate::relay::{ChosenId, Relay, Tab};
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
                    browse_core::TabArg::Chosen(chosen) => {
                        self.await_chosen_tab(&chosen).await;
                        self.resolve_chosen_tab(&chosen)?
                    }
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
        options.initial_url = None;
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
