//! CDP event observation, domain allowlist enforcement, and protected extension-frame suppression.

use std::sync::Arc;
use std::time::Duration;

use browse_cdp::CdpEvent;
use browse_core::{TabOptions, WireError};
use serde_json::{Value, json};

use crate::domain;
use crate::guardrails::is_restricted_url;
use crate::link::{Link, RpcError};
use crate::protocol::short_url;
use crate::relay::{AttachEvent, ExtAttribution, Owner, Relay, State, Tab, ext_id_from_url, log_attach_effect, resolve_ext_id};
use crate::rlog;
use crate::tabs::{Release, real_url};

impl Relay {
    /// A `debugger.event`: keep the tab's picture current, then hand the event to the tab's subscribers.
    pub fn debugger_event(self: &Arc<Self>, tab: i64, params: &Value) {
        let method = params.get("method").and_then(Value::as_str).unwrap_or("").to_string();
        let event_params = params.get("params").cloned().unwrap_or_else(|| json!({}));
        let source = params.get("sessionId").and_then(Value::as_str).map(str::to_string);
        let mut follow_up: Vec<(Option<String>, &'static str, Value)> = Vec::new();
        let mut reassert_focus: Option<Arc<tokio::sync::Mutex<()>>> = None;
        let mut release_focus: Option<Arc<tokio::sync::Mutex<()>>> = None;
        let mut committed: Option<String> = None;
        let mut crashed = false;
        let mut recovered = false;
        let mut look_up_frame = false;
        let target;
        let epoch;
        {
            let mut st = self.st();
            let waiting = st.tabs.has_handoff(tab);
            let was_crashed = st.tabs.is_crashed(tab);
            let root = source.is_none();
            target = st.browser_tab(tab);
            let Some(entry) = st.tabs.get_mut(&tab) else { return };
            epoch = entry.attachment_epoch;
            let narrowed = root && method.starts_with("Page.") && target.is_some() && rules(&entry.options).is_some();
            let Some((ext, meta)) = entry.extension_and_meta_mut() else { return };
            if let Some(source) = &source {
                if !ext.children.contains_key(source) && !ext.suppressed.contains(source) {
                    return;
                }
                let lifecycle = matches!(method.as_str(), "Target.attachedToTarget" | "Target.detachedFromTarget" | "Target.targetInfoChanged");
                if ext.suppressed.contains(source) && !lifecycle {
                    return;
                }
            }
            let mut forward = true;
            let mut synthetic: Vec<CdpEvent> = Vec::new();
            if root && method.starts_with("Page.") {
                (forward, synthetic) = observe_protected_frame(tab, meta.main_frame.as_deref(), meta.target_id, ext, &method, &event_params);
                let track_main_frame = narrowed || (target.is_some() && ext.attach.is_focused() && !waiting);
                look_up_frame = unannounced_frame(meta.main_frame.as_deref(), meta.target_id, ext, &method, &event_params)
                    && track_main_frame
                    && !std::mem::replace(&mut ext.frame_lookup, true);
            }
            match method.as_str() {
                "Inspector.targetCrashed" | "Target.targetCrashed" if root => {
                    crashed = true;
                }
                // The user reloaded the crashed page and it runs again in a new renderer. The tab's driver stopped at
                // the crash, so the next tool call builds a fresh one.
                "Inspector.targetReloadedAfterCrash" if root && was_crashed => {
                    recovered = true;
                }
                "Target.attachedToTarget" => {
                    let child = event_params.get("sessionId").and_then(Value::as_str).map(str::to_string);
                    let info = event_params.get("targetInfo");
                    let (Some(child), Some(info)) = (child, info) else { return };
                    let kind = info.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                    let url = info.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                    let waiting = event_params.get("waitingForDebugger") == Some(&Value::Bool(true));
                    let supported = matches!(kind.as_str(), "page" | "iframe" | "worker" | "shared_worker" | "service_worker");
                    if !supported || is_restricted_url(&url) || kind == "page" {
                        ext.suppressed.insert(child.clone());
                        if waiting {
                            follow_up.push((Some(child.clone()), "Runtime.runIfWaitingForDebugger", json!({})));
                        }
                        if kind == "page" {
                            follow_up.push((source.clone(), "Target.detachFromTarget", json!({ "sessionId": child })));
                        }
                        drop(st);
                        return_follow_up(self, target, tab, follow_up);
                        return;
                    }
                    ext.suppressed.remove(&child);
                    let target_id = info.get("targetId").and_then(Value::as_str).unwrap_or("").to_string();
                    ext.children.insert(child, crate::relay::Child { target_id, kind, url });
                }
                "Target.detachedFromTarget" => {
                    if let Some(child) = event_params.get("sessionId").and_then(Value::as_str) {
                        ext.children.remove(child);
                        ext.suppressed.remove(child);
                    }
                }
                "Target.targetInfoChanged" => {
                    let Some(info) = event_params.get("targetInfo") else { return };
                    let target_id = info.get("targetId").and_then(Value::as_str).unwrap_or("");
                    let url = info.get("url").and_then(Value::as_str).unwrap_or("").to_string();
                    if target_id == meta.target_id {
                        if *meta.url != url {
                            *meta.nav_seq += 1;
                        }
                        *meta.url = url;
                        *meta.title = info.get("title").and_then(Value::as_str).unwrap_or("").to_string();
                    } else if let Some(child_session) = ext.children.iter().find(|(_, c)| c.target_id == target_id).map(|(s, _)| s.clone()) {
                        if is_restricted_url(&url) {
                            ext.children.remove(&child_session);
                            ext.suppressed.insert(child_session);
                            return;
                        }
                        if let Some(child) = ext.children.get_mut(&child_session) {
                            child.url = url;
                        }
                    }
                }
                "Page.frameNavigated" if root => {
                    let frame = &event_params["frame"];
                    if frame.get("parentId").is_none()
                        && let Some(url) = frame.get("url").and_then(Value::as_str) {
                            *meta.nav_seq += 1;
                            *meta.url = url.to_string();
                            *meta.main_frame = frame.get("id").and_then(Value::as_str).map(str::to_string).or(meta.main_frame.take());
                            committed = Some(url.to_string());
                            if ext.attach.is_focused() && !waiting {
                                reassert_focus = Some(ext.focus_lock.clone());
                            }
                        }
                }
                "Page.navigatedWithinDocument" if root => {
                    let frame = event_params.get("frameId").and_then(Value::as_str);
                    if (frame.is_none() || frame == meta.main_frame.as_deref())
                        && let Some(url) = event_params.get("url").and_then(Value::as_str) {
                            *meta.nav_seq += 1;
                            *meta.url = url.to_string();
                        }
                }
                _ => {}
            }
            for event in synthetic {
                let _ = ext.events.send(event);
            }
            if forward {
                let _ = ext.events.send(CdpEvent { method: method.clone(), params: event_params.clone(), session_id: source.clone() });
            }
            if crashed
                && let Some(mut handoff) = st.tabs.mark_crashed(tab)
                && let Some(done) = handoff.done.take()
            {
                let _ = done.send("closed");
            }
            if recovered && st.tabs.mark_recovered(tab) {
                let next_epoch = st.next_epoch();
                if let Some(entry) = st.tabs.get_mut(&tab) {
                    entry.driver = None;
                    entry.attachment_epoch = next_epoch;
                    if let Some(ext) = entry.extension_mut() {
                        ext.frame_lookup = false;
                    }
                }
                // Advancing `attachment_epoch` invalidates pending idle-release timers: drop held focus on the
                // reloaded renderer (or re-assert it for a `keepVisible` agent tab, which has no idle timer).
                release_focus = Self::clear_focus(&mut st, tab, false);
                if release_focus.is_none()
                    && let Some(ext) = st.tabs.get_mut(&tab).and_then(Tab::extension_mut)
                {
                    ext.focus_enabling = None;
                    if ext.attach.is_focused() && !waiting {
                        reassert_focus = Some(ext.focus_lock.clone());
                    }
                }
            }
        }
        if let Some(lock) = release_focus {
            self.spawn_focus_sync(tab, lock, false);
        }
        if let Some(lock) = reassert_focus {
            self.reassert_focus(tab, lock);
        }
        return_follow_up(self, target.clone(), tab, follow_up);
        if look_up_frame
            && let Some((link, local)) = target
        {
            self.look_up_main_frame(&link, tab, local, epoch, None);
        }
        if crashed {
            let link = self.st().browser_tab(tab);
            if let Some((link, local)) = link {
                link.reject_tab(local, crate::link::CloseCause::TargetCrashed, &format!("Target crashed: tab {tab}"));
            }
            self.refresh_presentation(tab, false);
        }
        if recovered {
            rlog!("tab.recovered", tabId = tab);
            self.refresh_presentation(tab, false);
        }
        if source.is_none() {
            self.observe_navigation(tab, &method, &event_params, committed);
        }
    }

    /// The tab's allowlist on its own navigations (cli/src/session-manager/navigation-guard.ts).
    fn observe_navigation(self: &Arc<Self>, tab: i64, method: &str, params: &Value, committed: Option<String>) {
        if !matches!(method, "Page.frameNavigated" | "Page.frameRequestedNavigation" | "Page.frameStartedNavigating" | "Network.responseReceived") {
            return;
        }
        let Some((rules, main_frame)) = self.enforced(tab) else { return };
        match method {
            "Page.frameNavigated" => {
                if let Some(url) = committed {
                    self.check_committed_url(tab, &url);
                }
            }
            "Network.responseReceived" => {
                if params.get("type").and_then(Value::as_str) != Some("Document") || params.get("frameId").and_then(Value::as_str) != Some(main_frame.as_str()) {
                    return;
                }
                let response = &params["response"];
                let (Some(address), Some(url)) = (response.get("remoteIPAddress").and_then(Value::as_str), response.get("url").and_then(Value::as_str)) else { return };
                if domain::is_private_address(address) && !domain::explicitly_allows_host(&rules, url) {
                    self.allowlist_violation(tab, url, &format!("its document came from the private address {address} (name it exactly in the allowlist to allow it)"));
                }
            }
            _ => {
                if params.get("frameId").and_then(Value::as_str) != Some(main_frame.as_str()) {
                    return;
                }
                let Some(url) = params.get("url").and_then(Value::as_str) else { return };
                if let domain::UrlDecision::Refused(reason) = domain::check_url(url, &rules, false) {
                    self.debugger_best_effort(tab, None, "Page.stopLoading", json!({}));
                    let warning = format!(
                        "Domain allowlist: tab {tab} started to navigate to {}, but {reason}; browse stopped it. Ask the user before going elsewhere.",
                        short_url(url)
                    );
                    if self.stop_navigate_calls(tab, &warning) == 0
                        && let Some(entry) = self.st().tabs.get_mut(&tab)
                    {
                        entry.add_warning(warning);
                    }
                    rlog!("allowlist.stopped", tabId = tab, method = method, reason = reason);
                }
            }
        }
    }

    /// Chrome swaps a prerendered page into the tab without a `Page.frameNavigated`: its main frame has a new id that
    /// only later events name. Asks the frame tree for the main frame, and judges its URL when it changed. A tab just
    /// taken over passes `always`, the URL its target reported: its page is judged either way, by that URL when the
    /// frame tree can't be read.
    pub(crate) fn look_up_main_frame(self: &Arc<Self>, link: &Arc<Link>, tab: i64, local: i64, epoch: u64, always: Option<String>) {
        let relay = self.clone();
        let link = link.clone();
        tokio::spawn(async move {
            let tree = relay.debugger_on_fenced(&link, tab, local, Some(epoch), None, "Page.getFrameTree", json!({}), Some(Duration::from_secs(5))).await;
            let navigating = navigate_calls(&relay.inflight);
            let mut reassert_focus: Option<Arc<tokio::sync::Mutex<()>>> = None;
            let refused = {
                let mut st = relay.st();
                if !same_extension_attachment(&st, &link, tab, local, epoch) {
                    return;
                }
                let waiting = st.tabs.has_handoff(tab);
                let judge = {
                    let Some((ext, meta)) = st.tabs.get_mut(&tab).and_then(Tab::extension_and_meta_mut) else { return };
                    ext.frame_lookup = false;
                    let tree = tree.as_ref().ok().map(|tree| &tree["frameTree"]);
                    match tree.and_then(|tree| Some((tree, tree["frame"]["id"].as_str()?, tree["frame"]["url"].as_str()?))) {
                        Some((tree, id, url)) => {
                            let mut children: Vec<&Value> = tree["childFrames"].as_array().into_iter().flatten().collect();
                            while let Some(child) = children.pop() {
                                if let Some(child_id) = child["frame"]["id"].as_str() {
                                    ext.child_frames.insert(child_id.to_string());
                                }
                                children.extend(child["childFrames"].as_array().into_iter().flatten());
                            }
                            if meta.main_frame.as_deref().unwrap_or(meta.target_id) != id {
                                rlog!("tab.main_frame", tabId = tab, url = short_url(url));
                                *meta.main_frame = Some(id.to_string());
                                if *meta.url != url {
                                    *meta.nav_seq += 1;
                                    *meta.url = url.to_string();
                                }
                                if ext.attach.is_focused() && !waiting {
                                    reassert_focus = Some(ext.focus_lock.clone());
                                }
                                Some(url.to_string())
                            } else {
                                always.map(|_| url.to_string())
                            }
                        }
                        None => always,
                    }
                };
                judge
                    .filter(|url| real_url(url))
                    .and_then(|url| Self::check_committed_url_locked(&mut st, &navigating, tab, &url).map(|popup| (url, popup)))
            };
            if let Some(lock) = reassert_focus {
                relay.reassert_focus(tab, lock);
            }
            if let Some((url, popup)) = refused {
                relay.spawn_allowlist_remediation(tab, &url, popup, Some((link, local, epoch)));
            }
        });
    }

    /// Ends the navigate calls running in `tab` with `message` as their error; returns how many.
    fn stop_navigate_calls(&self, tab: i64, message: &str) -> usize {
        let navigating = navigate_calls(&self.inflight);
        if navigating.is_empty() {
            return 0;
        }
        self.st().stop_calls_with_ids(&navigating, tab, message)
    }

    /// The tab's rules and main frame, when it has an allowlist.
    pub(crate) fn enforced(&self, tab: i64) -> Option<(Vec<domain::OriginRule>, String)> {
        let st = self.st();
        let entry = st.table_of(tab).get(&tab)?;
        Some((rules(&entry.options)?, entry.main_frame.clone().unwrap_or_else(|| entry.target_id().to_string())))
    }

    pub fn check_committed_url(self: &Arc<Self>, tab: i64, url: &str) -> bool {
        let Some((rules, _)) = self.enforced(tab) else {
            // No allowlist to judge it, but a real document still ends the popup's fresh state.
            self.document_checked(tab, url);
            return true;
        };
        match domain::check_url(url, &rules, false) {
            domain::UrlDecision::Allowed { .. } => {
                self.document_checked(tab, url);
                true
            }
            domain::UrlDecision::Refused(reason) => {
                self.allowlist_violation(tab, url, &reason);
                false
            }
        }
    }

    /// A real document was checked: the popup no longer waits for its first one.
    fn document_checked(&self, tab: i64, url: &str) {
        if real_url(url)
            && let Some(entry) = self.st().table_of_mut(tab).get_mut(&tab) {
                entry.fresh_popup = false;
            }
    }

    pub(crate) fn navigate_call_ids(&self) -> Vec<u64> {
        navigate_calls(&self.inflight)
    }

    /// Evaluates `url` against `tab`'s allowlist under an already-held `State` lock, returning `Some(popup)` when
    /// refused (so the caller can spawn fenced remediation after releasing the lock) or `None` when allowed or gone.
    pub(crate) fn check_committed_url_locked(st: &mut State, navigating: &[u64], tab: i64, url: &str) -> Option<bool> {
        let tab_rules = {
            let entry = st.table_of_mut(tab).get_mut(&tab)?;
            match rules(&entry.options) {
                Some(tab_rules) => tab_rules,
                None => {
                    if real_url(url) {
                        entry.fresh_popup = false;
                    }
                    return None;
                }
            }
        };
        match domain::check_url(url, &tab_rules, false) {
            domain::UrlDecision::Allowed { .. } => {
                if real_url(url)
                    && let Some(entry) = st.table_of_mut(tab).get_mut(&tab)
                {
                    entry.fresh_popup = false;
                }
                None
            }
            domain::UrlDecision::Refused(reason) => record_allowlist_violation_locked(st, navigating, tab, url, &reason),
        }
    }

    pub(crate) fn allowlist_violation(self: &Arc<Self>, tab: i64, url: &str, reason: &str) {
        let navigating = navigate_calls(&self.inflight);
        let Some(popup) = record_allowlist_violation_locked(&mut self.st(), &navigating, tab, url, reason) else {
            return;
        };
        self.spawn_allowlist_remediation(tab, url, popup, None);
    }

    pub(crate) fn spawn_allowlist_remediation(self: &Arc<Self>, tab: i64, url: &str, popup: bool, fence: Option<(Arc<Link>, i64, u64)>) {
        rlog!("allowlist.violation", tabId = tab, url = short_url(url), popup = popup);
        let relay = self.clone();
        tokio::spawn(async move {
            if let Some((link, local, epoch)) = fence {
                relay.remediate_allowlist_fenced(&link, tab, local, epoch, popup).await;
                return;
            }
            if popup {
                let _ = relay.close_or_release(tab).await;
                return;
            }
            // A direct tab is blanked through its unguarded driver, so even a read-only tab leaves the page.
            let raw = relay.st().table_of(tab).get(&tab).and_then(Tab::direct).map(|d| d.raw_driver.clone());
            if let Some(raw) = raw {
                let _ = tokio::time::timeout(Duration::from_secs(10), raw.navigate("about:blank", None)).await;
                return;
            }
            if crate::relay::TabOwner::of(tab).is_pane() {
                return;
            }
            let _ = relay.debugger(tab, None, "Page.stopLoading", json!({}), Some(Duration::from_secs(3))).await;
            let _ = relay.debugger(tab, None, "Page.navigate", json!({ "url": "about:blank" }), Some(Duration::from_secs(10))).await;
        });
    }

    pub(crate) async fn remediate_allowlist_fenced(self: &Arc<Self>, link: &Arc<Link>, tab: i64, local: i64, epoch: u64, popup: bool) {
        if popup {
            self.close_popup_fenced(link, tab, local, epoch).await;
            return;
        }
        if matches!(
            self.debugger_on_fenced(link, tab, local, Some(epoch), None, "Page.stopLoading", json!({}), Some(Duration::from_secs(3))).await,
            Err(RpcError::NotConnected(_) | RpcError::Closed { interrupted: false, .. })
        ) {
            return;
        }
        let _ = self.debugger_on_fenced(link, tab, local, Some(epoch), None, "Page.navigate", json!({ "url": "about:blank" }), Some(Duration::from_secs(10))).await;
    }

    async fn close_popup_fenced(self: &Arc<Self>, link: &Arc<Link>, tab: i64, local: i64, epoch: u64) {
        // Validate the epoch fence and enqueue `tabs.remove` under one `State` lock so a replacement cannot be removed.
        let (close_token, call) = {
            let mut st = self.st();
            if !same_extension_attachment(&st, link, tab, local, epoch) {
                return;
            }
            if st.table_of(tab).get(&tab).is_none_or(|entry| entry.owner != Owner::Relay) {
                return;
            }
            let Ok(call) = link.enqueue("tabs.remove", json!({ "tabId": local }), None) else {
                return;
            };
            let Some((token, _)) = st.table_of_mut(tab).begin_close(tab) else {
                return;
            };
            (token, call)
        };
        match call.wait().await {
            Ok(_) | Err(RpcError::Wire { kind: WireError::MissingTab, .. }) => {
                let (removed, handoff_done) = {
                    let mut st = self.st();
                    if !same_extension_attachment(&st, link, tab, local, epoch) || !st.table_of(tab).is_closing_with(tab, close_token) {
                        st.table_of_mut(tab).cancel_close(tab, close_token);
                        return;
                    }
                    crate::tabs::remove_tab_locked(&mut st, tab, "target-closed")
                };
                self.finish_remove_tab(tab, removed, handoff_done, None, Release { gone: true, ..Release::default() }, "target-closed");
            }
            Err(_) => {
                self.st().table_of_mut(tab).cancel_close(tab, close_token);
            }
        }
    }

    /// A fresh popup whose URL couldn't be asked again is unverified: close it, leaving the news with its opener the
    /// way `allowlist_violation` does. Fresh and still open means no document of it passed a check, whatever its
    /// stored URL says.
    pub(crate) fn close_unverified_popup(self: &Arc<Self>, tab: i64, error: &str) {
        {
            let mut st = self.st();
            let Some(entry) = st.table_of_mut(tab).get_open_mut(tab) else { return };
            if !entry.fresh_popup || entry.owner != Owner::Relay {
                return;
            }
            entry.fresh_popup = false;
            let warning = format!("Domain allowlist: browse could not confirm tab {tab}'s first document, so it closed the popup. Ask the user before going elsewhere.");
            // A closed popup can't carry the news: its opener does.
            match entry.opener {
                Some(opener) => {
                    if let Some(opener) = st.table_of_mut(opener).get_mut(&opener) {
                        opener.add_warning(warning);
                    }
                }
                None => entry.add_warning(warning),
            }
        }
        rlog!("allowlist.popup-unverified", tabId = tab, error = error);
        let relay = self.clone();
        tokio::spawn(async move {
            let _ = relay.close_or_release(tab).await;
        });
    }
}

pub(crate) fn same_extension_attachment(st: &State, link: &Arc<Link>, tab: i64, local: i64, epoch: u64) -> bool {
    st.is_current_link(link)
        && st.browser_tab(tab).is_some_and(|(l, loc)| Arc::ptr_eq(&l, link) && loc == local)
        && st.table_of(tab).get(&tab).is_some_and(|entry| entry.extension().is_some() && entry.attachment_epoch == epoch)
}

fn record_allowlist_violation_locked(st: &mut State, navigating: &[u64], tab: i64, url: &str, reason: &str) -> Option<bool> {
    let entry = st.table_of_mut(tab).get_mut(&tab)?;
    let popup = entry.fresh_popup && entry.owner == Owner::Relay;
    entry.fresh_popup = false;
    let opener = entry.opener.filter(|_| popup);
    let action = if popup { "closed the popup" } else { "sent the tab back to about:blank" };
    let warning = format!("Domain allowlist: tab {tab} went to {}, but {reason}; browse {action}. Ask the user before going elsewhere.", short_url(url));
    // A navigate call that led there ends now with this as its error, instead of reporting a load that didn't
    // happen (or waiting out its timeout).
    let stopped = !popup && st.stop_calls_with_ids(navigating, tab, &warning) > 0;
    // A closed popup can't carry the news: its opener does.
    match opener {
        _ if stopped => {}
        Some(opener) => {
            if let Some(opener) = st.table_of_mut(opener).get_mut(&opener) {
                opener.add_warning(warning);
            }
        }
        None => {
            if let Some(entry) = st.table_of_mut(tab).get_mut(&tab) {
                entry.add_warning(warning);
            }
        }
    }
    Some(popup)
}

/// The ids of the running `navigate` calls.
fn navigate_calls(inflight: &std::sync::Mutex<std::collections::HashMap<u64, crate::relay::InFlight>>) -> Vec<u64> {
    inflight.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().filter(|(_, call)| call.tool == "navigate").map(|(id, _)| *id).collect()
}

/// The tab's allowlist rules, when it has one. An empty or unparseable persisted list stays `Some(vec![])` so it
/// refuses every http(s) origin instead of failing open to unrestricted.
pub fn rules(options: &TabOptions) -> Option<Vec<domain::OriginRule>> {
    let origins = options.allowed_origins.as_ref()?;
    Some(domain::parse_origin_patterns(origins).unwrap_or_default())
}

pub fn url_allowed(options: &TabOptions, url: &str) -> bool {
    match rules(options) {
        Some(rules) => domain::check_url(url, &rules, false).allowed(),
        None => true,
    }
}

/// Child frames showing another extension's document (a password manager's inline menu) stay hidden from tools,
/// and the tab counts as blocked while one is there (cli/src/cdp/protected-frames.ts). Returns whether to forward
/// the event, and synthetic events to send first: a `Page.frameDetached` for a frame that just became protected,
/// a `Page.frameAttached` for one that came back to an ordinary document.
fn observe_protected_frame(
    tab: i64,
    main_frame: Option<&str>,
    target_id: &str,
    ext: &mut crate::relay::ExtensionTab,
    method: &str,
    params: &Value,
) -> (bool, Vec<CdpEvent>) {
    let frame = params.get("frame");
    let Some(frame_id) = params.get("frameId").and_then(Value::as_str).or_else(|| frame.and_then(|f| f.get("id")).and_then(Value::as_str)).map(str::to_string) else {
        return (true, Vec::new());
    };
    if Some(frame_id.as_str()) == main_frame || frame_id == target_id {
        return (true, Vec::new());
    }
    if method == "Page.frameAttached" && params.get("parentFrameId").and_then(Value::as_str).is_some() {
        ext.child_frames.insert(frame_id.clone());
    }
    let frame_url = frame.and_then(|f| f.get("url")).and_then(Value::as_str);
    let parent = frame.and_then(|f| f.get("parentId")).and_then(Value::as_str).map(str::to_string);
    let intent = matches!(method, "Page.frameRequestedNavigation" | "Page.frameScheduledNavigation" | "Page.frameStartedNavigating");
    let event = |method: &str, params: Value| CdpEvent { method: method.into(), params, session_id: None };
    if ext.passive_frames.contains_key(&frame_id) {
        if method == "Page.frameDetached" {
            ext.passive_frames.remove(&frame_id);
            ext.child_frames.remove(&frame_id);
            if ext.passive_frames.is_empty() {
                let effect = ext.apply_attach(AttachEvent::PassiveFramesCleared);
                log_attach_effect(tab, effect, None, None, "");
            }
            return (false, Vec::new());
        }
        if method == "Page.frameNavigated"
            && let (Some(url), Some(parent)) = (frame_url, parent)
        {
            if !is_restricted_url(url) {
                ext.passive_frames.remove(&frame_id);
                if ext.passive_frames.is_empty() {
                    let effect = ext.apply_attach(AttachEvent::PassiveFramesCleared);
                    log_attach_effect(tab, effect, None, None, "");
                }
                return (true, vec![event("Page.frameAttached", json!({ "frameId": frame_id, "parentFrameId": parent }))]);
            }
            ext.passive_frames.insert(frame_id, ext_id_from_url(url));
            if matches!(resolve_ext_id(None, &ext.passive_frames), ExtAttribution::Ambiguous) {
                ext.apply_attach(AttachEvent::PassiveFramesAmbiguous);
            }
        }
        return (false, Vec::new());
    }
    let restricted_url = if intent {
        params.get("url").and_then(Value::as_str).filter(|u| is_restricted_url(u) && ext.child_frames.contains(&frame_id))
    } else if method == "Page.frameNavigated" && parent.is_some() {
        frame_url.filter(|u| is_restricted_url(u))
    } else {
        None
    };
    if method == "Page.frameDetached" {
        ext.child_frames.remove(&frame_id);
    }
    let Some(url) = restricted_url else {
        return (true, Vec::new());
    };
    let ext_id = ext_id_from_url(url);
    if ext.passive_frames.insert(frame_id.clone(), ext_id.clone()).is_none() {
        rlog!("tab.extension_frame", tabId = tab, extId = ext_id);
    }
    if matches!(resolve_ext_id(None, &ext.passive_frames), ExtAttribution::Ambiguous) {
        ext.apply_attach(AttachEvent::PassiveFramesAmbiguous);
    }
    (false, vec![event("Page.frameDetached", json!({ "frameId": frame_id, "reason": "remove" }))])
}

/// Whether a top-level `Page` event names a frame that is neither the main frame nor a child frame browse has seen.
/// A frame the event says has a parent is remembered as a child instead.
fn unannounced_frame(main_frame: Option<&str>, target_id: &str, ext: &mut crate::relay::ExtensionTab, method: &str, params: &Value) -> bool {
    let frame = params.get("frame");
    let Some(frame_id) = params.get("frameId").and_then(Value::as_str).or_else(|| frame.and_then(|f| f.get("id")).and_then(Value::as_str)) else {
        return false;
    };
    if method == "Page.frameDetached" || frame_id == main_frame.unwrap_or(target_id) || ext.child_frames.contains(frame_id) || ext.passive_frames.contains_key(frame_id) {
        return false;
    }
    let parent = params.get("parentFrameId").or_else(|| frame.and_then(|f| f.get("parentId")));
    if parent.and_then(Value::as_str).is_some() {
        ext.child_frames.insert(frame_id.to_string());
        return false;
    }
    // A main-frame `Page.frameNavigated` carries its own id and URL.
    method != "Page.frameNavigated"
}

fn return_follow_up(relay: &Arc<Relay>, target: Option<(Arc<Link>, i64)>, tab: i64, commands: Vec<(Option<String>, &'static str, Value)>) {
    let Some((link, local)) = target else { return };
    for (session, method, params) in commands {
        relay.debugger_best_effort_on(&link, tab, local, session, method, params);
    }
}
