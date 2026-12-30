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
/// How long after the last call ends before the tab's status returns to `attached` (and a lent tab drops focus).
const IDLE_AFTER_CALL: Duration = Duration::from_millis(1500);
/// How long an idle agent-owned tab holds focus emulation before releasing it, so normal pauses between calls do not
/// repeatedly toggle `visibilityState` and `hasFocus()`.
const RELAY_FOCUS_IDLE: Duration = Duration::from_secs(30);

/// Outcome of an in-flight `Emulation.setFocusEmulationEnabled(true)` and its initiating command's enqueue barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusEnable {
    /// The leader is enabling focus emulation or has not yet enqueued the command that triggered it.
    Pending,
    /// Focus emulation succeeded and the leader's initiating command has been enqueued (or abandoned).
    Enabled,
    /// The leader was cancelled, failed, or stood down without enabling focus; waiters should re-check and retry.
    Retry,
}

/// Whether the leader's `Emulation.setFocusEmulationEnabled(true)` may have reached Chromium without committing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusDispatch {
    /// Not yet queued (or definitively rejected without taking effect).
    PreDispatch,
    /// Queued to the extension and not yet committed; dropping must reconcile Chromium back to `enabled: false`.
    Dispatched,
    /// Committed into `ext.attach` as `focused = true`.
    Committed,
}

/// Whether an error from `Emulation.setFocusEmulationEnabled(true)` leaves it possible that Chromium applied it.
fn focus_enable_may_have_applied(err: &crate::link::RpcError) -> bool {
    use crate::link::RpcError;
    use browse_core::WireError;
    matches!(
        err,
        RpcError::Timeout { .. }
            | RpcError::Closed { interrupted: true, .. }
            | RpcError::Wire {
                kind: WireError::Timeout { .. }
                    | WireError::Detached { interrupted: true, .. }
                    | WireError::ProtectedUi { interrupted: true, .. }
                    | WireError::Unattachable { interrupted: true },
                ..
            }
    )
}

/// Releases concurrent `focus_for_call` waiters when dropped, once the leader has enqueued its initiating command.
pub(crate) struct FocusOrderGuard<'a> {
    relay: &'a Relay,
    tab: i64,
    lock: Arc<tokio::sync::Mutex<()>>,
    epoch: u64,
    done: tokio::sync::watch::Sender<FocusEnable>,
    rx: tokio::sync::watch::Receiver<FocusEnable>,
    outcome: FocusEnable,
    dispatch: FocusDispatch,
}

impl Drop for FocusOrderGuard<'_> {
    fn drop(&mut self) {
        let disable = {
            let mut st = self.relay.st();
            if let Some(ext) = st.tabs.get_mut(&self.tab).and_then(|t| t.extension_mut())
                && Arc::ptr_eq(&ext.focus_lock, &self.lock)
                && ext.focus_enabling.as_ref().is_some_and(|cur| cur.same_channel(&self.rx))
            {
                ext.focus_enabling = None;
            }
            self.dispatch == FocusDispatch::Dispatched
                && st.tabs.get(&self.tab).is_some_and(|t| t.attachment_epoch == self.epoch)
                && Relay::focus_desired(&st, self.tab, &self.lock) == Some(false)
        };
        self.done.send_replace(self.outcome);
        if disable {
            self.relay.spawn_focus_disable_fenced(self.tab, self.lock.clone(), self.epoch);
        }
    }
}

/// The page status, badge and group the extension should show. An agent tab is grouped by its `group` label (the
/// extension's Grouping setting decides whether that is a group of its own, the shared agent group or none); a lent
/// tab stays where the user has it. The status names the group as `sessionId`, which the extension shows as the
/// agent's name.
fn desired(st: &State, tab: i64) -> Option<(Value, Value, Value)> {
    let entry = st.tabs.get(&tab)?;
    let agent = entry.owner == Owner::Relay;
    let handoff = st.tabs.handoff(tab);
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
        if let Some(terminal) = self.relay.finish_handoff_id(self.tab, &self.id, "cancelled") {
            self.relay.refresh_presentation(self.tab, false);
            self.relay.finish_orphaned_handoff(self.tab, self.id.clone(), terminal, "cancelled");
        }
    }
}

/// Cleans up a handoff registration and records its terminal `handoff.finished` event if `start_handoff` fails or is
/// aborted before spawning its lifecycle task (preserving any outcome already sent on `done`).
struct StartGuard {
    relay: Arc<Relay>,
    id: String,
    tab: i64,
    terminal: Arc<std::sync::OnceLock<&'static str>>,
    outcome_rx: Option<oneshot::Receiver<&'static str>>,
}

impl StartGuard {
    fn disarm(mut self) -> oneshot::Receiver<&'static str> {
        self.outcome_rx.take().expect("StartGuard disarmed once")
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        let Some(mut outcome_rx) = self.outcome_rx.take() else {
            return;
        };
        self.relay.remove_handoff_id(self.tab, &self.id);
        // Close before `try_recv` so a concurrent `done.send` either lands in `outcome_rx` (observed here) or fails
        // and lets that caller finish the orphan; `terminal` deduplicates the winning outcome.
        outcome_rx.close();
        let outcome = outcome_rx.try_recv().unwrap_or("cancelled");
        if tokio::runtime::Handle::try_current().is_ok() {
            self.relay.refresh_presentation(self.tab, false);
        }
        rlog!("handoff.finished", tabId = self.tab, outcome = outcome);
        self.relay.finish_orphaned_handoff(self.tab, self.id.clone(), self.terminal.clone(), outcome);
    }
}

/// Outcome of withdrawing a waiting handoff via [`Relay::cancel_handoff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CancelHandoff {
    /// This call withdrew the waiting handoff and recorded `outcome` (`"cancelled"`).
    Cancelled { id: String, outcome: &'static str },
    /// The handoff had already finished (or a concurrent finish won the race) with `outcome`.
    AlreadyFinished { id: String, outcome: String },
    /// No handoff was waiting on the tab (and no matching finished `handoffId` was retained).
    NoneWaiting,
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
            handle.spawn(crate::serve::as_internal(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), crate::handoff_card::remove(driver, &id)).await;
            }));
        }
    }
}

impl Relay {
    /// Sends a presentation update only while `(worker, epoch)` is still current under the `State` lock that enqueues
    /// it, returning `Ok(None)` when a newer epoch (such as a newly started handoff) or worker superseded it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_presentation_fenced(
        &self, link: &Arc<Link>, tab: i64, local: i64, attachment_epoch: u64, worker: u64, epoch: u64, method: &str, params: Value,
    ) -> Result<Option<Value>, crate::link::RpcError> {
        self.ext_tab_on_fenced_if(link, tab, local, attachment_epoch, method, params, |st| {
            st.tabs.presented(tab).is_some_and(|p| p.worker == worker && p.epoch == epoch)
        })
        .await
    }

    /// Brings what the extension shows for the tab up to date; `regroup` resends its group even when unchanged.
    pub fn refresh_presentation(self: &Arc<Self>, tab: i64, regroup: bool) {
        let worker = {
            let mut st = self.st();
            // A direct tab has no extension to show a status, badge or group.
            if st.tabs.get(&tab).is_none_or(|t| t.is_direct()) {
                return;
            }
            if st.tabs.presented(tab).is_some_and(|p| p.epoch == 0) {
                let epoch = st.next_epoch();
                if let Some(presented) = st.tabs.presented_mut(tab) {
                    presented.epoch = epoch;
                }
            }
            let regroup_epoch = if regroup { Some(st.next_epoch()) } else { None };
            let next_worker = if st.tabs.presented(tab).is_some_and(|p| p.busy) { None } else { Some(st.next_epoch()) };
            let Some(presented) = st.tabs.presented_mut(tab) else { return };
            presented.dirty = true;
            if let Some(epoch) = regroup_epoch {
                presented.epoch = epoch;
                presented.group = None;
                presented.status = None;
                presented.badge = None;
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
                let (epoch, link, local, attachment_epoch, status, badge, group) = {
                    let mut st = relay.st();
                    let wanted = desired(&st, tab);
                    let dest = st.tabs.get(&tab).filter(|t| t.extension().is_some()).and_then(|t| {
                        let (link, local) = st.browser_tab(tab)?;
                        Some((link, local, t.attachment_epoch))
                    });
                    let Some(presented) = st.tabs.presented_mut(tab) else { return };
                    if presented.worker != worker {
                        return;
                    }
                    if !presented.dirty {
                        presented.busy = false;
                        return;
                    }
                    presented.dirty = false;
                    let (Some((status, badge, group)), Some((link, local, attachment_epoch))) = (wanted, dest) else {
                        presented.busy = false;
                        return;
                    };
                    let epoch = presented.epoch;
                    let status = (presented.status.as_ref() != Some(&status)).then(|| status.clone());
                    let badge = (presented.badge.as_ref() != Some(&badge)).then(|| badge.clone());
                    let group = (presented.group.as_ref() != Some(&group)).then(|| group.clone());
                    (epoch, link, local, attachment_epoch, status, badge, group)
                };
                let is_current = || {
                    let st = relay.st();
                    st.tabs.presented(tab).is_some_and(|p| p.worker == worker && p.epoch == epoch)
                        && crate::observe::same_extension_attachment(&st, &link, tab, local, attachment_epoch)
                };
                let record = |apply: fn(&mut crate::relay::Presented, Value), value: Value| {
                    let mut st = relay.st();
                    if crate::observe::same_extension_attachment(&st, &link, tab, local, attachment_epoch)
                        && let Some(presented) = st.tabs.presented_mut(tab)
                        && presented.worker == worker
                        && presented.epoch == epoch
                    {
                        apply(presented, value);
                    }
                };
                if let Some(badge) = badge {
                    match relay.send_presentation_fenced(&link, tab, local, attachment_epoch, worker, epoch, "action.setBadge", badge.clone()).await {
                        Ok(Some(_)) => record(|p, v| p.badge = Some(v), badge),
                        Ok(None) => continue,
                        Err(_) => {}
                    }
                }
                if let Some(status) = status {
                    match relay.send_presentation_fenced(&link, tab, local, attachment_epoch, worker, epoch, "pageStatus.set", json!({ "status": status })).await {
                        Ok(Some(_)) => record(|p, v| p.status = Some(v), status),
                        Ok(None) => continue,
                        Err(_) => {}
                    }
                }
                if let Some(group) = group
                    && is_current()
                {
                    let method = if group["method"] == "tabs.group" { "tabs.group" } else { "tabs.ungroup" };
                    if relay.ext_tab_on_fenced(&link, tab, local, attachment_epoch, method, group["params"].clone()).await.is_ok() {
                        record(|p, v| p.group = Some(v), group);
                    }
                }
            }
        });
    }

    pub fn call_started(self: &Arc<Self>, id: u64, abort: tokio::task::AbortHandle, pid: Option<u32>, key: Option<String>, holds_chosen: bool) {
        let mut st = self.st();
        if key.as_ref().is_some_and(|key| st.calls.cancelled.remove(key).is_some()) {
            st.calls.stopped.insert(id, CANCELLED.into());
            abort.abort();
        }
        st.calls.running.insert(
            id,
            crate::registry::RunningCall {
                abort,
                pid,
                key,
                tabs: std::collections::HashSet::new(),
                interactive_tabs: std::collections::HashSet::new(),
                holds_chosen,
            },
        );
        if let Some(pid) = pid {
            st.calls.clients.insert(pid);
        }
    }

    /// The call ended: returns the tabs it used. A tab with nothing left running returns to `attached` shortly unless
    /// another call starts in it first; lent tabs drop focus then, while agent-owned tabs hold focus until
    /// `RELAY_FOCUS_IDLE` (or handoff/detach) to avoid toggling visibility between turns.
    pub fn call_finished(self: &Arc<Self>, id: u64) -> Vec<i64> {
        let (tabs, idle) = {
            let mut st = self.st();
            st.calls.stopped.remove(&id);
            st.calls.chosen.remove(&id);
            st.calls.user_waits.remove(&id);
            let Some(call) = st.calls.running.remove(&id) else { return Vec::new() };
            let mut tabs: Vec<i64> = call.tabs.into_iter().collect();
            tabs.sort();
            let quiet: Vec<i64> = tabs.iter().copied().filter(|tab| !st.tab_busy(*tab)).collect();
            let mut idle = Vec::new();
            for tab in quiet {
                let next_idle = st.next_epoch();
                if let Some(entry) = st.tabs.get_mut(&tab) {
                    entry.touch();
                    let attachment_epoch = entry.attachment_epoch;
                    if let Some(ext) = entry.extension_mut() {
                        ext.idle_epoch = next_idle;
                        idle.push((tab, attachment_epoch, next_idle, ext.focus_lock.clone()));
                    }
                }
            }
            (tabs, idle)
        };
        if !idle.is_empty() {
            let relay = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(IDLE_AFTER_CALL).await;
                let mut hold_focus = Vec::new();
                for (tab, attachment_epoch, idle_epoch, focus_lock) in idle {
                    let (matched, release_lock, hold) = {
                        let mut st = relay.st();
                        let info = if st.tab_busy(tab) {
                            None
                        } else {
                            st.tabs.get(&tab).and_then(|t| {
                                if t.attachment_epoch != attachment_epoch {
                                    return None;
                                }
                                let ext = t.extension().filter(|e| e.idle_epoch == idle_epoch && Arc::ptr_eq(&e.focus_lock, &focus_lock))?;
                                Some((t.owner, t.options.keep_visible, ext.attach.is_focused() || ext.focus_enabling.is_some()))
                            })
                        };
                        match info {
                            Some((Owner::User, _, _)) => (true, Self::clear_focus(&mut st, tab, false), false),
                            Some((_, keep_visible, focused)) => (true, None, focused && !keep_visible),
                            None => (false, None, false),
                        }
                    };
                    if let Some(lock) = release_lock {
                        relay.spawn_focus_sync(tab, lock, false);
                    }
                    if hold {
                        hold_focus.push((tab, attachment_epoch, idle_epoch, focus_lock));
                    }
                    if matched {
                        relay.refresh_presentation(tab, false);
                    }
                }
                if hold_focus.is_empty() {
                    return;
                }
                tokio::time::sleep(RELAY_FOCUS_IDLE.saturating_sub(IDLE_AFTER_CALL)).await;
                for (tab, attachment_epoch, idle_epoch, focus_lock) in hold_focus {
                    let release_lock = {
                        let mut st = relay.st();
                        let still = !st.tab_busy(tab)
                            && st.tabs.get(&tab).is_some_and(|t| {
                                t.attachment_epoch == attachment_epoch
                                    && t.extension().is_some_and(|e| e.idle_epoch == idle_epoch && Arc::ptr_eq(&e.focus_lock, &focus_lock))
                            });
                        if still { Self::clear_focus(&mut st, tab, false) } else { None }
                    };
                    if let Some(lock) = release_lock {
                        relay.spawn_focus_sync(tab, lock, false);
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
        let entry = st.tabs.get(&tab)?;
        let ext = entry.extension()?;
        if !Arc::ptr_eq(&ext.focus_lock, lock) || !ext.attach.is_attached() {
            return None;
        }
        Some(!entry.options.read_only && ext.attach.is_focused() && !st.tabs.has_handoff(tab))
    }

    /// Whether `rx` is still the active in-flight focus enable for this tab attachment.
    fn focus_enable_active(
        st: &State,
        tab: i64,
        lock: &Arc<tokio::sync::Mutex<()>>,
        epoch: u64,
        rx: &tokio::sync::watch::Receiver<FocusEnable>,
    ) -> bool {
        if st.tabs.has_handoff(tab) {
            return false;
        }
        let Some(entry) = st.tabs.get(&tab) else { return false };
        if entry.options.read_only || entry.attachment_epoch != epoch {
            return false;
        }
        let Some(ext) = entry.extension() else { return false };
        Arc::ptr_eq(&ext.focus_lock, lock)
            && ext.attach.is_attached()
            && ext.focus_enabling.as_ref().is_some_and(|cur| cur.same_channel(rx))
    }

    /// Drops focus emulation under an existing lock and returns the tab's focus lock if Chromium needs `enabled: false`.
    pub(crate) fn clear_focus(st: &mut State, tab: i64, all: bool) -> Option<Arc<tokio::sync::Mutex<()>>> {
        if all {
            for call in st.calls.running.values_mut() {
                call.interactive_tabs.remove(&tab);
            }
        }
        match st.tabs.get_mut(&tab) {
            Some(t) if all || !(t.options.keep_visible && t.owner == Owner::Relay) => {
                let ext = t.extension_mut()?;
                let was_focused = ext.attach.is_focused();
                let was_enabling = ext.focus_enabling.take().is_some();
                if !was_focused && !was_enabling {
                    return None;
                }
                if was_focused {
                    ext.apply_attach(crate::relay::AttachEvent::SetFocused(false));
                }
                let lock = ext.attach.is_attached().then(|| ext.focus_lock.clone());
                if was_focused {
                    t.touch();
                }
                lock
            }
            _ => None,
        }
    }

    pub(crate) fn spawn_focus_sync(&self, tab: i64, lock: Arc<tokio::sync::Mutex<()>>, enabled: bool) {
        let relay = self.me();
        tokio::spawn(async move {
            let _guard = lock.lock().await;
            let target = {
                let st = relay.st();
                (Self::focus_desired(&st, tab, &lock) == Some(enabled))
                    .then(|| st.browser_tab(tab).zip(st.tabs.get(&tab).map(|t| t.attachment_epoch)))
                    .flatten()
            };
            if let Some(((link, local), epoch)) = target {
                let _ = relay
                    .debugger_on_inner(
                        &link, tab, local, Some(epoch), None, "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": enabled }), Some(Duration::from_secs(5)), None, enabled,
                    )
                    .await;
            }
        });
    }

    /// Reconciles Chromium back to `enabled: false` after an uncommitted `setFocusEmulationEnabled(true)` may have
    /// been applied (cancel, timeout, or superseded reply), serialized on `focus_lock` and fenced to `epoch`.
    fn spawn_focus_disable_fenced(&self, tab: i64, lock: Arc<tokio::sync::Mutex<()>>, epoch: u64) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let relay = self.me();
        handle.spawn(async move {
            let _guard = lock.lock().await;
            let target = {
                let st = relay.st();
                let same_epoch = st.tabs.get(&tab).is_some_and(|t| t.attachment_epoch == epoch);
                if same_epoch && Self::focus_desired(&st, tab, &lock) == Some(false) {
                    st.browser_tab(tab)
                } else {
                    None
                }
            };
            if let Some((link, local)) = target {
                let _ = relay
                    .debugger_on_fenced(
                        &link,
                        tab,
                        local,
                        Some(epoch),
                        None,
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                        Some(Duration::from_secs(5)),
                    )
                    .await;
            }
        });
    }

    /// While a call works in a tab, the page sees it focused, so background tabs aren't throttled.
    /// Chromium reports `document.visibilityState === "visible"`, `document.hidden === false`, and
    /// `document.hasFocus() === true` together while unthrottling `requestAnimationFrame` without stealing focus.
    /// Concurrent callers arriving while `setFocusEmulationEnabled(true)` is in flight wait until the returned guard is
    /// dropped (right after the initiating command is enqueued, before its reply) so a follow-up command (such as
    /// `mousePressed`) cannot overtake the command that triggered focus (such as `mouseMoved`).
    pub(crate) async fn focus_for_call(&self, tab: i64) -> Option<FocusOrderGuard<'_>> {
        enum Step {
            Ready,
            Enable {
                lock: Arc<tokio::sync::Mutex<()>>,
                epoch: u64,
                done: tokio::sync::watch::Sender<FocusEnable>,
                rx: tokio::sync::watch::Receiver<FocusEnable>,
            },
            Wait(tokio::sync::watch::Receiver<FocusEnable>),
        }
        loop {
            let step = {
                let mut st = self.st();
                let busy = st.tab_busy(tab);
                let waiting = st.tabs.has_handoff(tab);
                match st.tabs.get_mut(&tab).filter(|t| !t.options.read_only) {
                    Some(entry) => {
                        let epoch = entry.attachment_epoch;
                        match entry.extension_mut() {
                            Some(ext) if busy && !waiting && ext.attach.is_attached() => {
                                if let Some(rx) = ext.focus_enabling.clone() {
                                    Step::Wait(rx)
                                } else if !ext.attach.is_focused() {
                                    let (done, rx) = tokio::sync::watch::channel(FocusEnable::Pending);
                                    ext.focus_enabling = Some(rx.clone());
                                    Step::Enable { lock: ext.focus_lock.clone(), epoch, done, rx }
                                } else {
                                    Step::Ready
                                }
                            }
                            _ => Step::Ready,
                        }
                    }
                    None => Step::Ready,
                }
            };
            match step {
                Step::Ready => return None,
                Step::Wait(mut rx) => match rx.wait_for(|state| *state != FocusEnable::Pending).await.map(|state| *state) {
                    Ok(FocusEnable::Retry) => continue,
                    _ => return None,
                },
                Step::Enable { lock, epoch, done, rx } => {
                    let mut guard = FocusOrderGuard {
                        relay: self,
                        tab,
                        lock: lock.clone(),
                        epoch,
                        done,
                        rx: rx.clone(),
                        outcome: FocusEnable::Retry,
                        dispatch: FocusDispatch::PreDispatch,
                    };
                    let _lock_guard = lock.lock().await;
                    let target = {
                        let st = self.st();
                        (st.tab_busy(tab) && Self::focus_enable_active(&st, tab, &lock, epoch, &rx))
                            .then(|| st.browser_tab(tab))
                            .flatten()
                    };
                    let (link, local) = target?;
                    guard.dispatch = FocusDispatch::Dispatched;
                    let result = self
                        .debugger_on_inner(
                            &link, tab, local, Some(epoch), None, "Emulation.setFocusEmulationEnabled",
                            json!({ "enabled": true }), Some(Duration::from_secs(3)), None, true,
                        )
                        .await;
                    match result {
                        Ok(_) => {
                            let committed = {
                                let mut st = self.st();
                                if Self::focus_enable_active(&st, tab, &lock, epoch, &rx)
                                    && let Some(ext) = st.tabs.get_mut(&tab).and_then(|t| t.extension_mut())
                                {
                                    ext.apply_attach(crate::relay::AttachEvent::SetFocused(true));
                                    ext.attach.is_focused()
                                } else {
                                    false
                                }
                            };
                            if committed {
                                guard.outcome = FocusEnable::Enabled;
                                guard.dispatch = FocusDispatch::Committed;
                            }
                        }
                        Err(err) if !focus_enable_may_have_applied(&err) => {
                            guard.dispatch = FocusDispatch::PreDispatch;
                        }
                        Err(_) => {}
                    }
                    return Some(guard);
                }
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
        self.record_handoff_event_scoped(handoff_id, tab, outcome, None)
    }

    pub(crate) fn record_handoff_event_scoped(
        &self,
        handoff_id: String,
        tab: i64,
        outcome: &str,
        scope: Option<crate::relay::TabScope>,
    ) -> crate::relay::HandoffEvent {
        let event = {
            let mut st = self.st();
            let scope = scope
                .or_else(|| st.tabs.get(&tab).map(crate::relay::Tab::scope))
                .or_else(|| st.tabs.gone_tab(tab).map(|g| g.scope.clone()))
                .unwrap_or(crate::relay::TabScope::Shared);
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
                scope,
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

    /// Claims the single winning terminal outcome for a handoff so racing completion/timeout/cancellation paths never
    /// emit duplicate or conflicting events. Returns `(won, winning_outcome)`.
    fn claim_handoff_outcome(terminal: &std::sync::OnceLock<&'static str>, outcome: &'static str) -> (bool, &'static str) {
        if terminal.set(outcome).is_ok() {
            (true, outcome)
        } else {
            (false, terminal.get().copied().expect("terminal outcome is set when OnceLock::set fails"))
        }
    }

    /// Locks in the terminal outcome for a handoff whose lifecycle task is already gone, reattaches the tab (and
    /// enforces `allowedOrigins`) if needed, and publishes `handoff.finished` only afterwards.
    fn finish_orphaned_handoff(
        self: &Arc<Self>,
        tab: i64,
        handoff_id: String,
        terminal: Arc<std::sync::OnceLock<&'static str>>,
        outcome: &'static str,
    ) {
        if terminal.set(outcome).is_err() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let relay = self.clone();
            handle.spawn(async move {
                relay.reattach_after_handoff(tab).await;
                relay.record_handoff_event(handoff_id, tab, outcome);
            });
        } else {
            self.record_handoff_event(handoff_id, tab, outcome);
        }
    }

    /// Polls finished handoff events matching the optional `handoff_id` / `tab` / `max_age_ms` filters after `cursor`,
    /// optionally long-polling up to `wait_ms` (clamped to 25 s) until an event arrives or the relay stops.
    pub(crate) async fn poll_handoff_events(
        &self,
        caller: &crate::serve::Caller,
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
        let reply = |latest: u64, truncated: bool, events: Vec<crate::relay::HandoffEvent>| {
            let events: Vec<Value> = events.iter().map(crate::relay::HandoffEvent::to_json).collect();
            json!({
                "cursor": format_handoff_cursor(&self.instance_id, latest),
                "truncated": truncated,
                "events": events,
            })
        };

        // A cursor from another relay instance is always stale: reply immediately with truncated: true and retained matches.
        if let Some((inst, _)) = cursor
            && inst != self.instance_id
        {
            let st = self.st();
            let now_ms = browse_core::time::now_ms();
            let matched = st
                .handoff_events
                .iter()
                .filter(|e| e.visible_to(&st, caller) && matches(e) && within_age(e, now_ms))
                .cloned()
                .collect();
            return reply(st.handoff_event_seq, true, matched);
        }

        let mut after = cursor.map(|(_, seq)| seq);
        let mut apply_age = true;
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
                let (min_seq, mut truncated) = match after {
                    Some(c) => (c, c > latest || oldest.is_some_and(|first| c.saturating_add(1) < first)),
                    None => (0, false),
                };
                let mut matched = Vec::new();
                // Without a cursor, only replay an explicit handoffId so a 0 ms race after handoff(wait: false) never misses.
                if after.is_some_and(|c| c <= latest) || (after.is_none() && handoff_id.is_some()) {
                    for event in st.handoff_events.iter().filter(|e| e.seq > min_seq && e.visible_to(&st, caller) && matches(e)) {
                        if !apply_age || within_age(event, now_ms) {
                            matched.push(event.clone());
                        } else if after.is_some() {
                            truncated = true;
                        }
                    }
                }
                (latest, truncated, matched)
            };
            after = Some(latest);
            apply_age = false;

            if !matched.is_empty() || truncated || wait_ms == 0 || tokio::time::Instant::now() >= deadline {
                return reply(latest, truncated, matched);
            }
            let stopped = self.stopped.notified();
            tokio::pin!(stopped);
            stopped.as_mut().enable();
            if !self.is_stopping() {
                tokio::select! {
                    _ = &mut woken => continue,
                    _ = tokio::time::sleep_until(deadline) => {}
                    _ = &mut stopped => {}
                }
            }
            return reply(latest, false, Vec::new());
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
            Extension {
                dest: Option<(Arc<Link>, i64, u64)>,
                status: Value,
                release_focus: Option<Arc<tokio::sync::Mutex<()>>>,
            },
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
            let target_id = entry.target_id().to_string();
            let attachment_epoch = entry.attachment_epoch;
            let direct = entry.direct().map(|d| d.raw_driver.clone());
            let cursor = format_handoff_cursor(&self.instance_id, st.handoff_event_seq);
            let previous = st
                .tabs
                .start_handoff(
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
                )
                .map_err(|err| match err {
                    crate::relay::StartHandoffError::NotAttached => anyhow::anyhow!("Tab {tab} isn't attached"),
                    crate::relay::StartHandoffError::Crashed => anyhow::anyhow!("Tab {tab} crashed"),
                    crate::relay::StartHandoffError::Closing => anyhow::anyhow!("Tab {tab} is closing"),
                })?;
            let replaced_orphan = previous.and_then(|mut previous| {
                let no_listener = previous.done.take().is_none_or(|d| d.send("cancelled").is_err());
                no_listener.then_some((previous.id, previous.terminal))
            });
            let ui = match direct {
                Some(raw) => HandoffUi::Direct(raw),
                None => {
                    let (status, badge, _) = desired(&st, tab).expect("the tab is attached");
                    let epoch = st.next_epoch();
                    if let Some(presented) = st.tabs.presented_mut(tab) {
                        presented.epoch = epoch;
                        presented.status = Some(status.clone());
                        presented.badge = Some(badge.clone());
                    }
                    let release_focus = Self::clear_focus(&mut st, tab, true);
                    let dest = st.browser_tab(tab).map(|(link, local)| (link, local, attachment_epoch));
                    if let Some((link, local, attachment_epoch)) = dest.clone() {
                        let relay = self.clone();
                        let badge_id = id.clone();
                        tokio::spawn(async move {
                            let _ = relay
                                .ext_tab_on_fenced_if(&link, tab, local, attachment_epoch, "action.setBadge", badge, |st| {
                                    st.tabs.handoff(tab).is_some_and(|h| h.id == badge_id)
                                })
                                .await;
                        });
                    }
                    HandoffUi::Extension { dest, status, release_focus }
                }
            };
            (ui, cursor, replaced_orphan)
        };
        let start_guard = StartGuard {
            relay: self.clone(),
            id: id.clone(),
            tab,
            terminal: terminal.clone(),
            outcome_rx: Some(outcome_rx),
        };
        if let Some((prev_id, prev_terminal)) = replaced_orphan
            && prev_terminal.set("cancelled").is_ok()
        {
            self.record_handoff_event(prev_id, tab, "cancelled");
        }
        let (finished_tx, finished_rx) = oneshot::channel();
        let direct = match ui {
            HandoffUi::Extension { dest, status, release_focus } => {
                // Release any focus emulation already held by a prior call or keepVisible tab so the user controls real focus.
                if let Some(lock) = release_focus {
                    self.spawn_focus_sync(tab, lock, false);
                }
                rlog!("handoff.started", tabId = tab);
                let sent = match dest {
                    Some((link, local, attachment_epoch)) => {
                        self.ext_tab_on_fenced_if(&link, tab, local, attachment_epoch, "pageStatus.set", json!({ "status": status }), |st| {
                            st.tabs.handoff(tab).is_some_and(|h| h.id == id)
                        })
                        .await
                    }
                    None => Err(crate::link::RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into())),
                };
                if let Err(error) = sent {
                    drop(start_guard);
                    bail!("Couldn't show the handoff in tab {tab}: {error}");
                }
                None
            }
            HandoffUi::Direct(raw) => {
                rlog!("handoff.started", tabId = tab, direct = true);
                Some(raw)
            }
        };
        let outcome_rx = start_guard.disarm();
        let relay = self.clone();
        let task_id = id.clone();
        let task_scope = self.st().tabs.get(&tab).map(crate::relay::Tab::scope);
        let message = message.to_string();
        tokio::spawn(crate::serve::as_internal(async move {
            let stopped = relay.stopped.notified();
            tokio::pin!(stopped);
            stopped.as_mut().enable();
            let wait_stop = async {
                if !relay.is_stopping() {
                    stopped.await;
                }
            };
            let stop_err = || {
                anyhow::anyhow!(
                    "The browse relay stopped while waiting for the handoff in tab {tab}; the tab may still be open. Check tabs and call handoff again if needed."
                )
            };
            let shown = match direct {
                None => tokio::select! {
                    biased;
                    outcome = outcome_rx => Ok(outcome.unwrap_or("cancelled")),
                    _ = wait_stop => Err(stop_err()),
                    _ = tokio::time::sleep(timeout) => Ok("timeout"),
                },
                Some(raw) => {
                    let _card = CardGuard { driver: raw.clone(), id: task_id.clone() };
                    let deadline = browse_core::time::now_ms() + timeout.as_millis() as u64;
                    tokio::select! {
                        biased;
                        outcome = outcome_rx => Ok(outcome.unwrap_or("cancelled")),
                        _ = wait_stop => Err(stop_err()),
                        clicked = crate::handoff_card::run(raw.clone(), &task_id, &message, deadline) => {
                            clicked.map_err(|error| anyhow::anyhow!("Couldn't show the handoff in tab {tab}: {error}"))
                        }
                        _ = tokio::time::sleep(timeout) => Ok("timeout"),
                    }
                }
            };
            relay.remove_handoff_id(tab, &task_id);
            let (candidate, show_err) = match shown {
                Ok(outcome) => (outcome, None),
                Err(error) => ("cancelled", Some(error)),
            };
            let (won, outcome) = Self::claim_handoff_outcome(&terminal, candidate);
            match &show_err {
                Some(error) => rlog!("handoff.finished", tabId = tab, outcome = outcome, error = error.to_string()),
                None => rlog!("handoff.finished", tabId = tab, outcome = outcome),
            }
            if !relay.is_stopping() {
                relay.refresh_presentation(tab, false);
                relay.reattach_after_handoff(tab).await;
            }
            if won {
                relay.record_handoff_event_scoped(task_id, tab, outcome, task_scope);
            }
            let result = match show_err {
                Some(error) if won => Err(error),
                _ => Ok(HandoffResult { outcome: outcome.to_string(), note: None }),
            };
            let _ = finished_tx.send(result);
        }));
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
        self.st().tabs.take_handoff_if_id(tab, id);
    }

    /// Removes a handoff matching `id` and signals its lifecycle task. Returns its terminal cell if no task was listening.
    fn finish_handoff_id(&self, tab: i64, id: &str, outcome: &'static str) -> Option<Arc<std::sync::OnceLock<&'static str>>> {
        let mut st = self.st();
        let mut handoff = st.tabs.take_handoff_if_id(tab, id)?;
        handoff.done.take().is_none_or(|d| d.send(outcome).is_err()).then_some(handoff.terminal)
    }

    /// Cancels the handoffs process `pid` waits for (it exited).
    pub fn finish_client_handoffs(self: &Arc<Self>, pid: u32) {
        let taken: Vec<_> = {
            let mut st = self.st();
            let tabs: Vec<i64> = st.tabs.handoffs().filter(|h| h.pid == Some(pid)).map(|h| h.tab).collect();
            tabs.into_iter()
                .filter_map(|tab| {
                    let mut handoff = st.tabs.take_handoff(tab)?;
                    let no_listener = handoff.done.take().is_none_or(|d| d.send("cancelled").is_err());
                    Some((tab, no_listener.then_some((handoff.id, handoff.terminal))))
                })
                .collect()
        };
        for (tab, orphaned) in taken {
            rlog!("handoff.finished", tabId = tab, outcome = "cancelled", reason = "client exited", pid = pid);
            self.refresh_presentation(tab, false);
            if let Some((handoff_id, terminal)) = orphaned {
                self.finish_orphaned_handoff(tab, handoff_id, terminal, "cancelled");
            }
        }
    }

    /// Withdraws a waiting handoff on `tab` (active or `Away`, without stalling on reconnect), clears its card,
    /// awaits `reattach_after_handoff`, and records the single winning `handoff.finished` event.
    pub(crate) async fn cancel_handoff(self: &Arc<Self>, tab: i64, handoff_id: Option<&str>) -> anyhow::Result<CancelHandoff> {
        enum Step {
            Taken { id: String, won: bool, outcome: &'static str },
            Finished { id: String, outcome: String },
            NoneWaiting,
            CheckUsable,
        }
        let step = {
            let mut st = self.st();
            if st.tabs.is_closing(tab) {
                bail!("Tab {tab} is closing.");
            }
            if let Some(active) = st.tabs.handoff(tab) {
                if let Some(want) = handoff_id
                    && want != active.id
                {
                    bail!("Tab {tab} is waiting on a different handoff ({}), not {want}", active.id);
                }
                let id = active.id.clone();
                let mut handoff = st.tabs.take_handoff_if_id(tab, &id).expect("handoff checked under state lock");
                let (won, outcome) = Self::claim_handoff_outcome(&handoff.terminal, "cancelled");
                if let Some(done) = handoff.done.take() {
                    let _ = done.send("cancelled");
                }
                Step::Taken { id, won, outcome }
            } else if let Some(want) = handoff_id
                && let Some(event) = st.handoff_events.iter().rev().find(|e| e.tab == tab && e.handoff_id == want)
            {
                Step::Finished { id: event.handoff_id.clone(), outcome: event.outcome.clone() }
            } else if st.tabs.is_open(tab) || st.tabs.is_away(tab) {
                Step::NoneWaiting
            } else {
                Step::CheckUsable
            }
        };
        match step {
            Step::Taken { id, won, outcome } => {
                if won {
                    rlog!("handoff.cancelled", tabId = tab, from = "agent");
                }
                if !self.is_stopping() {
                    self.refresh_presentation(tab, false);
                }
                // Spawn settlement so aborting the cancel call mid-reattach still finishes reattaching and publishes
                // the single `handoff.finished` event claimed on `terminal`.
                let relay = self.clone();
                let event_id = id.clone();
                let settle = tokio::spawn(async move {
                    if !relay.is_stopping() {
                        relay.reattach_after_handoff(tab).await;
                    }
                    if won {
                        relay.record_handoff_event(event_id, tab, outcome);
                    }
                });
                let _ = settle.await;
                if won {
                    Ok(CancelHandoff::Cancelled { id, outcome })
                } else {
                    Ok(CancelHandoff::AlreadyFinished { id, outcome: outcome.to_string() })
                }
            }
            Step::Finished { id, outcome } => Ok(CancelHandoff::AlreadyFinished { id, outcome }),
            Step::NoneWaiting => Ok(CancelHandoff::NoneWaiting),
            Step::CheckUsable => {
                self.usable_tab(tab)?;
                Ok(CancelHandoff::NoneWaiting)
            }
        }
    }

    pub fn finish_handoff(self: &Arc<Self>, tab: i64, outcome: &'static str) {
        self.finish_handoff_matching(tab, None, outcome);
    }

    fn finish_handoff_matching(self: &Arc<Self>, tab: i64, id: Option<&str>, outcome: &'static str) -> bool {
        let orphaned = {
            let mut st = self.st();
            let taken = match id {
                Some(id) => st.tabs.take_handoff_if_id(tab, id),
                None => st.tabs.take_handoff(tab),
            };
            let Some(mut handoff) = taken else { return false };
            let no_listener = handoff.done.take().is_none_or(|d| d.send(outcome).is_err());
            no_listener.then_some((handoff.id, handoff.terminal))
        };
        self.refresh_presentation(tab, false);
        // Nobody waits on this handoff any more to record its event or reattach a tab Chrome detached during it.
        if let Some((handoff_id, terminal)) = orphaned {
            self.finish_orphaned_handoff(tab, handoff_id, terminal, outcome);
        }
        true
    }

    /// Brings a tab with a handoff waiting on the user to the front: the tab selected and its window raised, as a
    /// click on browse's handoff notification does. `tab` None picks the only waiting one. Only a waiting handoff's
    /// tab: the agent already asked for the user there, so this doesn't let an agent take the user's focus.
    /// Errors are for the user, with an HTTP status (404 nothing waiting there, 409 more than one waiting, 422 a
    /// tab browse can't raise).
    pub(crate) async fn show_handoff_tab(self: &Arc<Self>, caller: &crate::serve::Caller, tab: Option<i64>) -> Result<Value, (u16, String)> {
        let (tab, url, handoff, detached) = {
            let st = self.st();
            let visible_handoff = |id: i64| st.tabs.has_handoff(id) && st.tabs.get(&id).is_none_or(|t| t.visible_to(caller));
            let tab = match tab {
                Some(tab) if visible_handoff(tab) => tab,
                Some(tab) => return Err((404, format!("Tab {tab} isn't waiting on you: only a tab with a handoff waiting can be brought to the front"))),
                None => {
                    let mut waiting: Vec<i64> = st.tabs.handoffs().map(|h| h.tab).filter(|id| visible_handoff(*id)).collect();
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
            let handoff = st.tabs.handoff(tab).map(Handoff::info);
            let entry = st.tabs.get(&tab);
            let url = entry.map(|t| t.url.clone()).unwrap_or_default();
            let detached = entry.and_then(crate::relay::Tab::extension).is_some_and(|e| e.attach.is_detached());
            (tab, url, handoff, detached)
        };
        if let Some((entry, target_id)) = {
            let st = self.st();
            st.tabs.get(&tab).and_then(|t| t.direct().map(|d| (d.entry.clone(), t.target_id().to_string())))
        } {
            return match entry.driver.focus(&browse_core::TargetId::from(target_id)).await {
                Ok(()) => Ok(json!({ "tab": tab, "url": url, "handoff": handoff })),
                Err(browse_core::DriverError::Unsupported(_)) => Err((
                    422,
                    format!("Tab {tab} is in a browser browse drives directly, which can't be brought to the front from here; switch to it in that browser"),
                )),
                Err(error) => Err((502, format!("Couldn't bring tab {tab} to the front: {error}"))),
            };
        }
        // The relay's own command, not an agent's: the guardrail on agents' Page.bringToFront doesn't apply.
        // A detached passkey handoff can't answer CDP, so fall back to the extension's waiting-gated `tabs.focus`.
        let brought = if detached {
            self.ext_tab(tab, "tabs.focus", json!({})).await.map(|_| ())
        } else {
            match self.debugger(tab, None, "Page.bringToFront", json!({}), Some(Duration::from_secs(5))).await {
                Ok(_) => Ok(()),
                Err(crate::link::RpcError::Wire {
                    kind: browse_core::WireError::ProtectedUi { .. }
                        | browse_core::WireError::NotAttached
                        | browse_core::WireError::Detached { .. },
                    ..
                }) => self.ext_tab(tab, "tabs.focus", json!({})).await.map(|_| ()),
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
        if self.finish_handoff_matching(tab, Some(id), "continued") {
            rlog!("handoff.completed", tabId = tab, from = "page");
        }
    }

    /// Completes a waiting handoff on an `Away` tab from a toolbar click under one state lock so expiry or
    /// cancellation cannot turn the click into a `UserLend` attach. Returns `true` when the click was handled
    /// (completed or ignored because `link` is no longer current).
    pub(crate) fn complete_away_toolbar_handoff(self: &Arc<Self>, link: &Arc<Link>, tab: i64) -> bool {
        let orphaned = {
            let mut st = self.st();
            if !st.is_current_link(link) {
                return true;
            }
            if !st.tabs.is_away(tab) || link.take_back_state(tab).0 {
                return false;
            }
            let Some(mut handoff) = st.tabs.take_handoff(tab) else { return false };
            let no_listener = handoff.done.take().is_none_or(|d| d.send("continued").is_err());
            no_listener.then_some((handoff.id, handoff.terminal))
        };
        rlog!("handoff.completed", tabId = tab, from = "toolbar");
        self.refresh_presentation(tab, false);
        if let Some((handoff_id, terminal)) = orphaned {
            self.finish_orphaned_handoff(tab, handoff_id, terminal, "continued");
        }
        true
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

    /// Whether a connected browser, or the relay's OPENCODE_BROWSER_LABS, has the Labs feature `lab` on.
    pub fn lab_on_anywhere(&self, lab: &str) -> bool {
        crate::settings::labs_override().contains(&lab) || self.st().links.iter().any(|link| link.connected() && link.lab_enabled(lab))
    }

    pub fn human_input_for_link(&self, link: &Link) -> bool {
        crate::settings::human_input_override().or(link.human_input()).unwrap_or(true)
    }
}
