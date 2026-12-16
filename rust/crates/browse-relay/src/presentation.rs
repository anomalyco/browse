//! What the extension shows for an agent tab (cli/src/relay/tab-presentation.ts): the page status card, the toolbar
//! badge and the tab group, kept current one tab at a time (the latest state wins); focus emulation while a call
//! works in a tab; and handoffs, where the agent waits for the user to finish something in the tab.

use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use browse_core::HandoffResult;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::link::Link;
use crate::relay::{Handoff, Owner, Relay, State};
use crate::rlog;

pub const DEFAULT_HANDOFF_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Default timeout for non-blocking handoffs (`wait: false`).
pub const DEFAULT_ASYNC_HANDOFF_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Formats a relay-instance-scoped handoff event cursor `<instance_id>:<seq>`.
pub fn format_handoff_cursor(instance_id: &str, seq: u64) -> String {
    format!("{instance_id}:{seq}")
}

/// Parses a relay-instance-scoped handoff event cursor `<instance_id>:<seq>`.
pub fn parse_handoff_cursor(raw: &str) -> Option<(&str, u64)> {
    let (instance, seq) = raw.split_once(':')?;
    if instance.is_empty()
        || instance.len() > 128
        || !instance.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let seq = seq.parse::<u64>().ok()?;
    Some((instance, seq))
}
/// What a call its client cancelled answers (the client doesn't wait for it).
const CANCELLED: &str = "The call was cancelled by its client.";
/// How long a cancel that arrived before its call is remembered.
const CANCELLED_KEY_TTL: Duration = Duration::from_secs(60);
const IDLE_AFTER_CALL: Duration = Duration::from_millis(1500);

/// The page status, badge and group the extension should show. An agent tab is grouped by its `group` label (the
/// extension's Grouping setting decides whether that is a group of its own, the shared agent group or none); a lent
/// tab stays where the user has it. The status names the group as `sessionId`, which the extension shows as the
/// agent's name.
fn desired(st: &State, tab: i64) -> Option<(Value, Value, Value)> {
    let entry = st.tabs.get(&tab)?;
    let agent = entry.owner == Owner::Relay;
    let handoff = st.handoff_for_tab(tab);
    let read_only = entry.options.read_only;
    let state = if handoff.is_some() {
        "waiting"
    } else if st.tab_busy(tab) {
        "running"
    } else {
        "attached"
    };
    let mut status = json!({ "state": state, "owner": if agent { "session" } else { "user" } });
    if let Some(group) = entry.options.group.as_ref().filter(|_| agent) {
        status["sessionId"] = group.clone().into();
    }
    if read_only {
        status["readOnly"] = true.into();
    }
    if entry.busy_keys.contains("recording") {
        status["recording"] = true.into();
    }
    if let Some(handoff) = handoff {
        status["message"] = handoff.message.clone().into();
        status["handoffId"] = handoff.id.clone().into();
    }
    let badge = match (state, handoff) {
        ("waiting", Some(h)) => json!({ "text": "WAIT", "color": "#2563eb", "title": format!("browse is waiting for you: {} Click here when you're done.", h.message) }),
        ("running", _) if !read_only => json!({ "text": "RUN", "color": "#f59e0b", "title": "browse is working in this tab. Click to stop it and take this tab back." }),
        _ => json!({ "text": "ON", "color": "#7c3aed", "title": "Detach from browse" }),
    };
    let group = match (agent, &entry.options.group) {
        (true, Some(group)) => json!({ "method": "tabs.group", "params": { "sessionId": group } }),
        (true, None) => json!({ "method": "tabs.group", "params": {} }),
        (false, _) => json!({ "method": "tabs.ungroup", "params": {} }),
    };
    Some((status, badge, group))
}

struct PendingHandoff {
    relay: Arc<Relay>,
    id: String,
    tab: i64,
    armed: bool,
}

impl PendingHandoff {
    fn done(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingHandoff {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.relay.st().handoffs.get(&self.tab).is_some_and(|h| h.id == self.id) {
            rlog!("handoff.finished", tabId = self.tab, outcome = "cancelled", reason = "call stopped");
        }
        let orphaned = self.relay.finish_handoff_id(self.tab, &self.id, "cancelled");
        if orphaned && let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.relay.refresh_presentation(self.tab, false);
            let relay = self.relay.clone();
            let tab = self.tab;
            handle.spawn(async move { relay.reattach_after_handoff(tab).await });
        }
    }
}

/// Cleans up a handoff registration if `start_handoff` fails or is aborted before spawning its lifecycle task.
struct StartGuard {
    relay: Arc<Relay>,
    id: String,
    tab: i64,
    armed: bool,
}

impl StartGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.relay.remove_handoff_id(self.tab, &self.id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            self.relay.refresh_presentation(self.tab, false);
            let relay = self.relay.clone();
            let tab = self.tab;
            handle.spawn(async move { relay.reattach_after_handoff(tab).await });
        }
    }
}

/// A handoff that has been registered and shown to the user. Blocking callers await `wait()`; non-blocking callers
/// drop the handle and watch for the `handoff.finished` event.
pub struct StartedHandoff {
    pub id: String,
    pub tab: i64,
    pub cursor: String,
    relay: Arc<Relay>,
    finished: oneshot::Receiver<anyhow::Result<HandoffResult>>,
}

impl StartedHandoff {
    pub async fn wait(self) -> anyhow::Result<HandoffResult> {
        let mut pending = PendingHandoff { relay: self.relay, id: self.id, tab: self.tab, armed: true };
        let result = match self.finished.await {
            Ok(result) => result,
            Err(_) => Ok(HandoffResult { outcome: "cancelled".into(), note: None }),
        };
        pending.done();
        result
    }
}

/// Takes a direct tab's handoff card down when its handoff ends, however it ends.
struct CardGuard {
    driver: Arc<dyn browse_core::TabDriver>,
    id: String,
}

impl Drop for CardGuard {
    fn drop(&mut self) {
        let driver = self.driver.clone();
        let id = self.id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), crate::handoff_card::remove(driver, &id)).await;
            });
        }
    }
}

impl Relay {
    /// Brings what the extension shows for the tab up to date; `regroup` resends its group even when unchanged.
    pub fn refresh_presentation(self: &Arc<Self>, tab: i64, regroup: bool) {
        let worker = {
            let mut st = self.st();
            // A direct tab has no extension to show a status, badge or group.
            if st.tabs.get(&tab).is_none_or(|t| t.is_direct()) {
                return;
            }
            if !st.presented.contains_key(&tab) {
                let epoch = st.next_epoch();
                st.presented.insert(tab, crate::relay::Presented { epoch, ..Default::default() });
            }
            let regroup_epoch = if regroup { Some(st.next_epoch()) } else { None };
            let next_worker = if st.presented[&tab].busy { None } else { Some(st.next_epoch()) };
            let presented = st.presented.get_mut(&tab).unwrap();
            presented.dirty = true;
            if let Some(epoch) = regroup_epoch {
                presented.epoch = epoch;
                presented.group = None;
                presented.status = None;
            }
            if let Some(worker) = next_worker {
                presented.busy = true;
                presented.worker = worker;
            }
            next_worker
        };
        let Some(worker) = worker else { return };
        let relay = self.clone();
        tokio::spawn(async move {
            loop {
                let (epoch, status, badge, group) = {
                    let mut st = relay.st();
                    let wanted = desired(&st, tab);
                    let Some(presented) = st.presented.get_mut(&tab) else { return };
                    if presented.worker != worker {
                        return;
                    }
                    if !presented.dirty {
                        presented.busy = false;
                        return;
                    }
                    presented.dirty = false;
                    let Some((status, badge, group)) = wanted else {
                        presented.busy = false;
                        return;
                    };
                    let epoch = presented.epoch;
                    let status = (presented.status.as_ref() != Some(&status)).then(|| status.clone());
                    let badge = (presented.badge.as_ref() != Some(&badge)).then(|| badge.clone());
                    let group = (presented.group.as_ref() != Some(&group)).then(|| group.clone());
                    (epoch, status, badge, group)
                };
                let is_current = || {
                    let st = relay.st();
                    st.tabs.contains_key(&tab) && st.presented.get(&tab).is_some_and(|p| p.epoch == epoch)
                };
                let record = |apply: fn(&mut crate::relay::Presented, Value), value: Value| {
                    let mut st = relay.st();
                    if st.tabs.contains_key(&tab)
                        && let Some(presented) = st.presented.get_mut(&tab)
                        && presented.epoch == epoch
                    {
                        apply(presented, value);
                    }
                };
                if let Some(badge) = badge
                    && is_current()
                    && relay.ext_tab(tab, "action.setBadge", badge.clone()).await.is_ok()
                {
                    record(|p, v| p.badge = Some(v), badge);
                }
                if let Some(status) = status
                    && is_current()
                    && relay.ext_tab(tab, "pageStatus.set", json!({ "status": status })).await.is_ok()
                {
                    record(|p, v| p.status = Some(v), status);
                }
                if let Some(group) = group
                    && is_current()
                {
                    let method = if group["method"] == "tabs.group" { "tabs.group" } else { "tabs.ungroup" };
                    if relay.ext_tab(tab, method, group["params"].clone()).await.is_ok() {
                        record(|p, v| p.group = Some(v), group);
                    }
                }
            }
        });
    }

    pub fn call_started(self: &Arc<Self>, id: u64, abort: tokio::task::AbortHandle, pid: Option<u32>, key: Option<String>) {
        let mut st = self.st();
        if key.as_ref().is_some_and(|key| st.calls.cancelled.remove(key).is_some()) {
            st.calls.stopped.insert(id, CANCELLED.into());
            abort.abort();
        }
        st.calls.running.insert(id, crate::registry::RunningCall { abort, pid, key, tabs: std::collections::HashSet::new() });
        if let Some(pid) = pid {
            st.calls.clients.insert(pid);
        }
    }

    /// The call ended: returns the tabs it used. A tab with nothing left running goes idle shortly (focus released,
    /// the extension shows it attached again), unless another call starts in it first.
    pub fn call_finished(self: &Arc<Self>, id: u64) -> Vec<i64> {
        let (tabs, idle): (Vec<i64>, Vec<(i64, u64)>) = {
            let mut st = self.st();
            st.calls.stopped.remove(&id);
            st.calls.chosen.remove(&id);
            let Some(call) = st.calls.running.remove(&id) else { return Vec::new() };
            let mut tabs: Vec<i64> = call.tabs.into_iter().collect();
            tabs.sort();
            let quiet: Vec<i64> = tabs.iter().copied().filter(|tab| !st.tab_busy(*tab)).collect();
            let mut idle = Vec::new();
            for tab in quiet {
                if let Some(entry) = st.tabs.get_mut(&tab) {
                    entry.touch();
                    if let Some(ext) = entry.extension_mut() {
                        ext.idle_epoch += 1;
                        idle.push((tab, ext.idle_epoch));
                    }
                }
            }
            (tabs, idle)
        };
        if !idle.is_empty() {
            let relay = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(IDLE_AFTER_CALL).await;
                for (tab, epoch) in idle {
                    let still = {
                        let st = relay.st();
                        st.tabs.get(&tab).and_then(|t| t.extension()).is_some_and(|e| e.idle_epoch == epoch) && !st.tab_busy(tab)
                    };
                    if still {
                        relay.release_focus(tab, false);
                        relay.refresh_presentation(tab, false);
                    }
                }
            });
        }
        tabs
    }

    /// Stops the call its caller keyed `key` (CALL_HEADER). A call that hasn't started yet is stopped as it starts.
    pub fn cancel_call(&self, key: &str) -> bool {
        let mut st = self.st();
        let picked: Vec<u64> = st.calls.running.iter().filter(|(_, call)| call.key.as_deref() == Some(key)).map(|(id, _)| *id).collect();
        st.calls.stop_ids(&picked, CANCELLED);
        if picked.is_empty() {
            let now = std::time::Instant::now();
            st.calls.cancelled.retain(|_, at| now.duration_since(*at) < CANCELLED_KEY_TTL);
            st.calls.cancelled.insert(key.to_string(), now);
        }
        !picked.is_empty()
    }

    /// Ends the running calls that use the tab (except the one asking); their callers get `message`.
    pub fn stop_calls(&self, tab: i64, message: &str) -> usize {
        self.stop_calls_where(message, |call| call.tabs.contains(&tab))
    }

    /// Ends the running calls `which` picks (never the one asking); their callers get `message`.
    pub fn stop_calls_where(&self, message: &str, which: impl Fn(&crate::registry::RunningCall) -> bool) -> usize {
        let own = crate::serve::CALL.try_with(|id| *id).ok();
        let mut st = self.st();
        let picked: Vec<u64> = st.calls.running.iter().filter(|(id, call)| Some(**id) != own && which(call)).map(|(id, _)| *id).collect();
        st.calls.stop_ids(&picked, message)
    }

    /// Whether `tab` should currently hold `Emulation.setFocusEmulationEnabled(true)` on this `focus_lock` instance.
    fn focus_desired(st: &State, tab: i64, lock: &Arc<tokio::sync::Mutex<()>>) -> Option<bool> {
        let ext = st.tabs.get(&tab)?.extension()?;
        if !Arc::ptr_eq(&ext.focus_lock, lock) || ext.debugger_detached {
            return None;
        }
        Some(ext.focused && !st.handoffs.contains_key(&tab))
    }

    /// Drops `ext.focused` under an existing lock and returns the tab's focus lock if Chromium needs `enabled: false`.
    fn clear_focus(st: &mut State, tab: i64, all: bool) -> Option<Arc<tokio::sync::Mutex<()>>> {
        match st.tabs.get_mut(&tab) {
            Some(t) if all || !(t.options.keep_visible && t.owner == Owner::Relay) => {
                let ext = t.extension_mut().filter(|e| e.focused)?;
                ext.focused = false;
                let lock = (!ext.debugger_detached).then(|| ext.focus_lock.clone());
                t.touch();
                lock
            }
            _ => None,
        }
    }

    fn spawn_focus_sync(&self, tab: i64, lock: Arc<tokio::sync::Mutex<()>>, enabled: bool) {
        let relay = self.me();
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            if Self::focus_desired(&relay.st(), tab, &lock) == Some(enabled) {
                let _ = relay
                    .debugger(tab, None, "Emulation.setFocusEmulationEnabled", json!({ "enabled": enabled }), Some(Duration::from_secs(5)))
                    .await;
            }
        });
    }

    /// While a call works in a tab, the page sees it focused, so background tabs aren't throttled.
    /// Chromium reports `document.visibilityState === "visible"`, `document.hidden === false`, and
    /// `document.hasFocus() === true` together while unthrottling `requestAnimationFrame` without stealing focus.
    pub async fn focus_for_call(&self, tab: i64) {
        let lock = {
            let mut st = self.st();
            let busy = st.tab_busy(tab);
            let waiting = st.handoffs.contains_key(&tab);
            match st.tabs.get_mut(&tab).and_then(|t| t.extension_mut()) {
                Some(ext) if busy && !waiting && !ext.focused && !ext.debugger_detached => {
                    ext.focused = true;
                    Some(ext.focus_lock.clone())
                }
                _ => None,
            }
        };
        if let Some(lock) = lock {
            let _guard = lock.lock().await;
            if Self::focus_desired(&self.st(), tab, &lock) == Some(true) {
                let _ = self
                    .debugger(tab, None, "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }), Some(Duration::from_secs(3)))
                    .await;
            }
        }
    }

    /// Re-applies `Emulation.setFocusEmulationEnabled(true)` after a main-frame navigation if the tab still wants
    /// focus emulation once its turn on `focus_lock` arrives.
    pub(crate) fn reassert_focus(&self, tab: i64, lock: Arc<tokio::sync::Mutex<()>>) {
        self.spawn_focus_sync(tab, lock, true);
    }

    /// Drops the focus a call held; a keepVisible agent tab keeps it unless `all`.
    pub fn release_focus(&self, tab: i64, all: bool) {
        if let Some(lock) = Self::clear_focus(&mut self.st(), tab, all) {
            self.spawn_focus_sync(tab, lock, false);
        }
    }

    /// Records a finished handoff event in the bounded ring buffer and wakes long-polling readers to inspect it in order.
    pub(crate) fn record_handoff_event(&self, handoff_id: String, tab: i64, outcome: &str) -> crate::relay::HandoffEvent {
        let event = {
            let mut st = self.st();
            st.handoff_event_seq += 1;
            let seq = st.handoff_event_seq;
            let recorded_at_ms = browse_core::time::now_ms();
            let event = crate::relay::HandoffEvent {
                seq,
                cursor: format_handoff_cursor(&self.instance_id, seq),
                event_id: format!("handoff-{}-{seq}", self.instance_id),
                handoff_id,
                tab,
                outcome: outcome.to_string(),
                recorded_at_ms,
                timestamp: browse_core::time::iso(recorded_at_ms),
            };
            if st.handoff_events.len() >= crate::relay::HANDOFF_EVENT_CAP {
                st.handoff_events.pop_front();
            }
            st.handoff_events.push_back(event.clone());
            event
        };
        self.handoff_events_notify.notify_waiters();
        event
    }

    /// Publishes the single terminal `handoff.finished` event for a handoff, returning the atomic winning outcome so
    /// racing completion/timeout/cancellation paths never emit duplicate or conflicting outcomes.
    fn publish_handoff_once(
        &self,
        terminal: &std::sync::OnceLock<&'static str>,
        handoff_id: String,
        tab: i64,
        outcome: &'static str,
    ) -> &'static str {
        if terminal.set(outcome).is_ok() {
            self.record_handoff_event(handoff_id, tab, outcome);
            outcome
        } else {
            terminal.get().copied().expect("terminal outcome is set when OnceLock::set fails")
        }
    }

    /// Polls finished handoff events matching the optional `handoff_id` / `tab` / `max_age_ms` filters after `cursor`,
    /// optionally long-polling up to `wait_ms` (clamped to 25 s) until an event arrives or the relay stops.
    pub async fn poll_handoff_events(
        &self,
        cursor: Option<(&str, u64)>,
        handoff_id: Option<&str>,
        tab: Option<i64>,
        max_age_ms: Option<u64>,
        wait_ms: u64,
    ) -> Value {
        let wait_ms = wait_ms.min(25_000);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let matches = |event: &crate::relay::HandoffEvent| {
            handoff_id.is_none_or(|id| event.handoff_id == id) && tab.is_none_or(|t| event.tab == t)
        };
        let within_age = |event: &crate::relay::HandoffEvent, now_ms: u64| match max_age_ms {
            None => true,
            Some(0) => false,
            Some(limit) => now_ms.saturating_sub(event.recorded_at_ms) <= limit,
        };
        let mut scan_after: Option<u64> = None;
        let mut first_pass = true;
        loop {
            // Register wake interest before locking `st` so concurrent insertions always wake an ordered buffer read.
            let woken = self.handoff_events_notify.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();

            let (latest, truncated, matched) = {
                let st = self.st();
                let now_ms = browse_core::time::now_ms();
                let latest = st.handoff_event_seq;
                let oldest = st.handoff_events.front().map(|e| e.seq);
                if first_pass {
                    match cursor {
                        Some((inst, _)) if inst != self.instance_id => {
                            let matched = st
                                .handoff_events
                                .iter()
                                .filter(|e| matches(e) && within_age(e, now_ms))
                                .cloned()
                                .collect();
                            (latest, true, matched)
                        }
                        Some((_, c)) => {
                            let mut truncated = c > latest || oldest.is_some_and(|first| c.saturating_add(1) < first);
                            let mut matched = Vec::new();
                            if c <= latest {
                                for event in st.handoff_events.iter().filter(|e| e.seq > c && matches(e)) {
                                    if within_age(event, now_ms) {
                                        matched.push(event.clone());
                                    } else {
                                        truncated = true;
                                    }
                                }
                            }
                            (latest, truncated, matched)
                        }
                        // Without a cursor, still replay a matching handoffId so a 0 ms race after handoff(wait: false) never misses.
                        None if handoff_id.is_some() => {
                            let matched = st
                                .handoff_events
                                .iter()
                                .filter(|e| matches(e) && within_age(e, now_ms))
                                .cloned()
                                .collect();
                            (latest, false, matched)
                        }
                        None => (latest, false, Vec::new()),
                    }
                } else {
                    let after = scan_after.unwrap_or(latest);
                    let truncated = oldest.is_some_and(|first| after.saturating_add(1) < first);
                    let matched = st
                        .handoff_events
                        .iter()
                        .filter(|e| e.seq > after && matches(e))
                        .cloned()
                        .collect();
                    (latest, truncated, matched)
                }
            };
            first_pass = false;
            scan_after = Some(latest);

            if !matched.is_empty() || truncated || wait_ms == 0 {
                let events: Vec<Value> = matched.iter().map(crate::relay::HandoffEvent::to_json).collect();
                return json!({
                    "cursor": format_handoff_cursor(&self.instance_id, latest),
                    "truncated": truncated,
                    "events": events,
                });
            }
            if tokio::time::Instant::now() >= deadline {
                return json!({
                    "cursor": format_handoff_cursor(&self.instance_id, latest),
                    "truncated": false,
                    "events": [],
                });
            }
            let stopped = self.stopped.notified();
            tokio::pin!(stopped);
            stopped.as_mut().enable();
            if self.is_stopping() {
                return json!({
                    "cursor": format_handoff_cursor(&self.instance_id, latest),
                    "truncated": false,
                    "events": [],
                });
            }
            tokio::select! {
                _ = &mut woken => continue,
                _ = tokio::time::sleep_until(deadline) => {
                    return json!({
                        "cursor": format_handoff_cursor(&self.instance_id, latest),
                        "truncated": false,
                        "events": [],
                    });
                }
                _ = &mut stopped => {
                    return json!({
                        "cursor": format_handoff_cursor(&self.instance_id, latest),
                        "truncated": false,
                        "events": [],
                    });
                }
            }
        }
    }

    /// Registers a handoff, shows the card (failing synchronously if `pageStatus.set` fails on an extension tab), and
    /// spawns the lifecycle task that awaits completion or timeout, removes the handoff, emits a `HandoffEvent`,
    /// refreshes presentation, and runs `reattach_after_handoff`.
    pub async fn start_handoff(
        self: &Arc<Self>,
        tab: i64,
        message: &str,
        timeout: Duration,
        client_pid: Option<u32>,
    ) -> anyhow::Result<StartedHandoff> {
        enum HandoffUi {
            Extension(Value, Option<Arc<tokio::sync::Mutex<()>>>),
            Direct(Arc<dyn browse_core::TabDriver>),
        }
        let message = message.trim();
        let message = if message.is_empty() { "Finish this step in the tab, then click Continue" } else { message };
        let (done, outcome_rx) = oneshot::channel();
        let id = browse_core::rand::random_hex(16);
        let terminal = Arc::new(std::sync::OnceLock::new());
        let (ui, cursor, replaced_orphan) = {
            let mut st = self.st();
            let Some(entry) = st.tabs.get(&tab) else { bail!("Tab {tab} isn't attached") };
            let target_id = entry.target_id.clone();
            let direct = entry.direct().map(|d| d.raw_driver.clone());
            let replaced_orphan = st.handoffs.remove(&tab).and_then(|mut previous| {
                let no_listener = previous.done.take().is_none_or(|d| d.send("cancelled").is_err());
                no_listener.then_some((previous.id, previous.terminal))
            });
            let cursor = format_handoff_cursor(&self.instance_id, st.handoff_event_seq);
            st.handoffs.insert(
                tab,
                Handoff {
                    id: id.clone(),
                    tab,
                    target_id,
                    message: message.to_string(),
                    started_at: browse_core::time::now_iso(),
                    pid: client_pid,
                    done: Some(done),
                    terminal: terminal.clone(),
                },
            );
            let ui = match direct {
                Some(raw) => HandoffUi::Direct(raw),
                None => {
                    let (status, badge, _) = desired(&st, tab).expect("the tab is attached");
                    let epoch = st.next_epoch();
                    let presented = st.presented.entry(tab).or_default();
                    presented.epoch = epoch;
                    presented.status = Some(status.clone());
                    presented.badge = Some(badge.clone());
                    let release_focus = Self::clear_focus(&mut st, tab, true);
                    self.ext_best_effort(tab, "action.setBadge", badge);
                    HandoffUi::Extension(status, release_focus)
                }
            };
            (ui, cursor, replaced_orphan)
        };
        if let Some((prev_id, prev_terminal)) = replaced_orphan {
            self.publish_handoff_once(&prev_terminal, prev_id, tab, "cancelled");
        }
        let mut start_guard = StartGuard { relay: self.clone(), id: id.clone(), tab, armed: true };
        let (finished_tx, finished_rx) = oneshot::channel();
        match ui {
            HandoffUi::Extension(status, release_focus) => {
                // Release any focus emulation already held by a prior call or keepVisible tab so the user controls real focus.
                if let Some(lock) = release_focus {
                    self.spawn_focus_sync(tab, lock, false);
                }
                rlog!("handoff.started", tabId = tab);
                if let Err(error) = self.ext_tab(tab, "pageStatus.set", json!({ "status": status })).await {
                    drop(start_guard);
                    bail!("Couldn't show the handoff in tab {tab}: {error}");
                }
                start_guard.disarm();
                let relay = self.clone();
                let task_id = id.clone();
                tokio::spawn(async move {
                    let outcome = match tokio::time::timeout(timeout, outcome_rx).await {
                        Ok(Ok(outcome)) => outcome,
                        Ok(Err(_)) => "cancelled",
                        Err(_) => "timeout",
                    };
                    relay.remove_handoff_id(tab, &task_id);
                    let outcome = relay.publish_handoff_once(&terminal, task_id, tab, outcome);
                    rlog!("handoff.finished", tabId = tab, outcome = outcome);
                    relay.refresh_presentation(tab, false);
                    relay.reattach_after_handoff(tab).await;
                    let _ = finished_tx.send(Ok(HandoffResult { outcome: outcome.to_string(), note: None }));
                });
            }
            HandoffUi::Direct(raw) => {
                rlog!("handoff.started", tabId = tab, direct = true);
                start_guard.disarm();
                let relay = self.clone();
                let task_id = id.clone();
                let message = message.to_string();
                tokio::spawn(async move {
                    let _card = CardGuard { driver: raw.clone(), id: task_id.clone() };
                    let deadline = browse_core::time::now_ms() + timeout.as_millis() as u64;
                    let shown = tokio::select! {
                        outcome = outcome_rx => Ok(outcome.unwrap_or("cancelled")),
                        clicked = crate::handoff_card::run(raw.clone(), &task_id, &message, deadline) => clicked,
                        _ = tokio::time::sleep(timeout) => Ok("timeout"),
                    };
                    relay.remove_handoff_id(tab, &task_id);
                    match shown {
                        Ok(outcome) => {
                            let outcome = relay.publish_handoff_once(&terminal, task_id, tab, outcome);
                            rlog!("handoff.finished", tabId = tab, outcome = outcome);
                            let _ = finished_tx.send(Ok(HandoffResult { outcome: outcome.to_string(), note: None }));
                        }
                        Err(error) => {
                            let outcome = relay.publish_handoff_once(&terminal, task_id, tab, "cancelled");
                            rlog!("handoff.finished", tabId = tab, outcome = outcome, error = error.to_string());
                            let _ = finished_tx.send(Err(anyhow::anyhow!("Couldn't show the handoff in tab {tab}: {error}")));
                        }
                    }
                });
            }
        }
        Ok(StartedHandoff { id, tab, cursor, relay: self.clone(), finished: finished_rx })
    }

    /// Shows the user a card in the tab and waits until they click Continue (or the toolbar button), the time runs
    /// out, the tab goes away, or the call is stopped. Extension tabs show the card via `pageStatus.set`; directly
    /// driven tabs draw a closed-shadow-root card in the page's isolated world.
    pub async fn run_handoff(self: &Arc<Self>, tab: i64, message: &str, timeout: Duration) -> anyhow::Result<HandoffResult> {
        let pid = crate::serve::CLIENT.try_with(|pid| *pid).ok().flatten();
        self.start_handoff(tab, message, timeout, pid).await?.wait().await
    }

    fn remove_handoff_id(&self, tab: i64, id: &str) {
        let mut st = self.st();
        if st.handoffs.get(&tab).is_some_and(|h| h.id == id) {
            st.handoffs.remove(&tab);
        }
    }

    /// Removes a handoff matching `id` and signals its lifecycle task. Returns true if no lifecycle task was listening.
    fn finish_handoff_id(&self, tab: i64, id: &str, outcome: &'static str) -> bool {
        let orphaned = {
            let mut st = self.st();
            if st.handoffs.get(&tab).is_some_and(|h| h.id == id)
                && let Some(mut handoff) = st.handoffs.remove(&tab)
            {
                handoff.done.take().is_none_or(|d| d.send(outcome).is_err()).then_some(handoff.terminal)
            } else {
                return false;
            }
        };
        if let Some(terminal) = orphaned {
            self.publish_handoff_once(&terminal, id.to_string(), tab, outcome);
            true
        } else {
            false
        }
    }

    /// Cancels the handoffs process `pid` waits for (it exited).
    pub fn finish_client_handoffs(self: &Arc<Self>, pid: u32) {
        let tabs: Vec<i64> = self.st().handoffs.values().filter(|h| h.pid == Some(pid)).map(|h| h.tab).collect();
        for tab in tabs {
            rlog!("handoff.finished", tabId = tab, outcome = "cancelled", reason = "client exited", pid = pid);
            self.finish_handoff(tab, "cancelled");
        }
    }

    pub fn finish_handoff(self: &Arc<Self>, tab: i64, outcome: &'static str) {
        let orphaned = {
            let mut st = self.st();
            let Some(mut handoff) = st.handoffs.remove(&tab) else { return };
            let no_listener = handoff.done.take().is_none_or(|d| d.send(outcome).is_err());
            no_listener.then_some((handoff.id, handoff.terminal))
        };
        self.refresh_presentation(tab, false);
        // Nobody waits on this handoff any more to record its event or reattach a tab Chrome detached during it.
        if let Some((handoff_id, terminal)) = orphaned {
            self.publish_handoff_once(&terminal, handoff_id, tab, outcome);
            let relay = self.clone();
            tokio::spawn(async move { relay.reattach_after_handoff(tab).await });
        }
    }

    /// Brings a tab with a handoff waiting on the user to the front: the tab selected and its window raised, as a
    /// click on browse's handoff notification does. `tab` None picks the only waiting one. Only a waiting handoff's
    /// tab: the agent already asked for the user there, so this doesn't let an agent take the user's focus.
    /// Errors are for the user, with an HTTP status (404 nothing waiting there, 409 more than one waiting, 422 a
    /// tab browse can't raise).
    pub async fn show_handoff_tab(self: &Arc<Self>, tab: Option<i64>) -> Result<Value, (u16, String)> {
        let (tab, url, handoff, detached) = {
            let st = self.st();
            let tab = match tab {
                Some(tab) if st.handoffs.contains_key(&tab) => tab,
                Some(tab) => return Err((404, format!("Tab {tab} isn't waiting on you: only a tab with a handoff waiting can be brought to the front"))),
                None => {
                    let mut waiting: Vec<i64> = st.handoffs.keys().copied().collect();
                    waiting.sort_unstable();
                    match waiting.as_slice() {
                        [] => return Err((404, "No tab is waiting on you".into())),
                        [tab] => *tab,
                        tabs => {
                            let list = tabs.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
                            return Err((409, format!("Tabs {list} are waiting on you; name one")));
                        }
                    }
                }
            };
            let handoff = st.handoffs.get(&tab).map(Handoff::info);
            let entry = st.tabs.get(&tab);
            let url = entry.map(|t| t.url.clone()).unwrap_or_default();
            let detached = entry.and_then(crate::relay::Tab::extension).is_some_and(|e| e.debugger_detached);
            (tab, url, handoff, detached)
        };
        if self.is_direct_tab(tab) {
            return Err((422, format!("Tab {tab} is in a browser browse drives directly, which can't be brought to the front from here; switch to it in that browser")));
        }
        // The relay's own command, not an agent's: the guardrail on agents' Page.bringToFront doesn't apply.
        // A detached passkey handoff can't answer CDP, so fall back to the extension's waiting-gated `tabs.focus`.
        let brought = if detached {
            self.ext_tab(tab, "tabs.focus", json!({})).await.map(|_| ())
        } else {
            match self.debugger(tab, None, "Page.bringToFront", json!({}), Some(Duration::from_secs(5))).await {
                Ok(_) => Ok(()),
                Err(crate::link::RpcError::ProtectedUi { .. }) => self.ext_tab(tab, "tabs.focus", json!({})).await.map(|_| ()),
                Err(crate::link::RpcError::Remote(ref m))
                    if m.contains("not attached") || m.contains("Detached while handling command") =>
                {
                    self.ext_tab(tab, "tabs.focus", json!({})).await.map(|_| ())
                }
                Err(error) => Err(error),
            }
        };
        if let Err(error) = brought {
            return Err((502, format!("Couldn't bring tab {tab} to the front: {error}")));
        }
        rlog!("handoff.shown", tabId = tab);
        Ok(json!({ "tab": tab, "url": url, "handoff": handoff }))
    }

    /// The page's Continue button (`handoff.completed`): only the waiter named by its id and tab.
    pub fn complete_handoff(self: &Arc<Self>, tab: i64, id: &str) {
        let waiting = self.st().handoffs.get(&tab).is_some_and(|h| h.id == id);
        if waiting {
            rlog!("handoff.completed", tabId = tab, from = "page");
            self.finish_handoff(tab, "continued");
        }
    }

    pub fn auto_update_status(&self) -> Value {
        if let Some(status) = &self.auto_update {
            return status();
        }
        let stored = crate::paths::read_json::<Value>(&self.paths.auto_update())
            .and_then(|v| v.get("mode").and_then(Value::as_str).map(str::to_string))
            .filter(|m| matches!(m.as_str(), "on" | "notify" | "off"))
            .unwrap_or_else(|| "on".into());
        let override_mode = match std::env::var("OPENCODE_BROWSER_AUTO_UPDATE").ok().map(|v| v.trim().to_lowercase()).as_deref() {
            Some("on" | "1" | "true") => Some("on"),
            Some("notify") => Some("notify"),
            Some("off" | "0" | "false") => Some("off"),
            _ if std::env::var("OPENCODE_BROWSER_UPDATE_CHECK").is_ok_and(|v| v == "0") => Some("off"),
            _ => None,
        };
        let mut status = json!({ "install": "binary", "cli": "browse", "mode": stored, "effective": override_mode.unwrap_or(&stored), "version": self.version });
        if override_mode.is_some() {
            status["overriddenBy"] = if std::env::var_os("OPENCODE_BROWSER_AUTO_UPDATE").is_some() { "OPENCODE_BROWSER_AUTO_UPDATE" } else { "OPENCODE_BROWSER_UPDATE_CHECK" }.into();
        }
        status
    }

    pub fn store_auto_update_mode(&self, mode: &str) {
        let path = self.paths.auto_update();
        let mut state = crate::paths::read_json::<Value>(&path).filter(Value::is_object).unwrap_or_else(|| json!({}));
        state["mode"] = mode.into();
        let _ = crate::paths::write_private_json(&path, &state);
    }

    /// What the status pages show from the relay: the settings its environment fixes, updates, and its name for them.
    pub fn send_relay_settings(self: &Arc<Self>, only: Option<&Arc<Link>>) {
        let links: Vec<Arc<Link>> = self.st().links.iter().filter(|l| l.connected() && only.is_none_or(|o| Arc::ptr_eq(o, l))).cloned().collect();
        for link in links {
            let params = json!({
                "overrides": crate::settings::extension_overrides(),
                "autoUpdate": self.auto_update_status(),
                "browser": { "id": link.id, "name": link.name },
            });
            let relay = self.clone();
            tokio::spawn(async move {
                let _ = relay.ext_link(&link, "relay.settings", params).await;
            });
        }
    }

    /// Tells the extension's pages about a newer browse (or that there is none), now and on every reconnect.
    pub fn set_update_notice(self: &Arc<Self>, notice: Option<(String, String)>) {
        self.st().update_notice = notice;
        let links: Vec<Arc<Link>> = self.st().links.iter().filter(|l| l.connected()).cloned().collect();
        for link in links {
            self.send_update_notice(&link);
        }
    }

    pub fn send_update_notice(self: &Arc<Self>, link: &Arc<Link>) {
        let params = match &self.st().update_notice {
            Some((summary, command)) => json!({ "summary": summary, "command": command }),
            None => Value::Null,
        };
        let relay = self.clone();
        let link = link.clone();
        tokio::spawn(async move {
            let _ = relay.ext_link(&link, "update.notice", params).await;
        });
    }

    /// The extension's own settings (its `settings` event after pairing and on every change).
    pub fn apply_extension_settings(self: &Arc<Self>, link: &Arc<Link>, params: &Value) {
        match params.get("humanInput").and_then(Value::as_str) {
            Some("on") => *link.human_input.lock().unwrap() = Some(true),
            Some("off") => *link.human_input.lock().unwrap() = Some(false),
            _ => {}
        }
        if let Some(labs) = params.get("labs").and_then(Value::as_object) {
            *link.labs.lock().unwrap() = crate::settings::LABS
                .iter()
                .filter(|lab| labs.get(**lab).and_then(Value::as_str) == Some("on"))
                .map(|lab| lab.to_string())
                .collect();
        }
        if let Some(minutes) = params.get("idleMinutes").and_then(Value::as_u64) {
            link.set_idle_ttl((minutes > 0).then(|| Duration::from_secs(minutes.saturating_mul(60))));
        }
        if let Some(mode) = params.get("autoUpdate").and_then(Value::as_str).filter(|m| matches!(*m, "on" | "notify" | "off")) {
            self.store_auto_update_mode(mode);
            rlog!("autoupdate.mode", mode = mode);
        }
        rlog!("extension.settings", browser = link.id.clone(), humanInput = if self.human_input_for_link(link) { "on" } else { "off" });
        if link.connected() {
            self.send_relay_settings(None);
        }
    }

    /// Whether a connected browser has the Labs feature `lab` on.
    pub fn lab_on_anywhere(&self, lab: &str) -> bool {
        self.st().links.iter().any(|link| link.connected() && link.lab_enabled(lab))
    }

    pub fn human_input_for_link(&self, link: &Link) -> bool {
        crate::settings::human_input_override().or(link.human_input()).unwrap_or(true)
    }
}
