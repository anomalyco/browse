//! Finished-handoff events: the bounded ring, its cursors, and long-polling readers.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::relay::{Caller, HandoffEvent, PaneId, Relay, State, TabOwner};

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

/// Whose ring a cursor from this relay instance points into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorScope {
    Shared,
    /// A pane of this instance, whether or not it exists.
    Pane(PaneId),
    /// Another relay instance.
    Stale,
}

impl CursorScope {
    fn parse(prefix: &str, instance: &str) -> Self {
        if prefix == instance {
            return Self::Shared;
        }
        prefix
            .strip_prefix(instance)
            .and_then(|rest| rest.strip_prefix("-p"))
            .filter(|id| !id.starts_with(['0', '+']))
            .and_then(|id| id.parse().ok())
            .map_or(Self::Stale, |id| Self::Pane(PaneId(id)))
    }

    fn owner(self) -> Option<TabOwner> {
        match self {
            Self::Shared => Some(TabOwner::Shared),
            Self::Pane(pane) => Some(TabOwner::Pane(pane)),
            Self::Stale => None,
        }
    }
}

fn within_age(event: &HandoffEvent, max_age_ms: Option<u64>, now_ms: u64) -> bool {
    match max_age_ms {
        None => true,
        Some(0) => false,
        Some(limit) => now_ms.saturating_sub(event.recorded_at_ms) <= limit,
    }
}

fn reply(cursor: String, truncated: bool, events: Vec<HandoffEvent>) -> Value {
    let events: Vec<Value> = events.iter().map(HandoffEvent::to_json).collect();
    json!({ "cursor": cursor, "truncated": truncated, "events": events })
}

/// The answer once a handoffId matched pane event `event`; None when the cursor is already at or past it.
fn capability_reply(event: HandoffEvent, pane: PaneId, cursor: Option<(CursorScope, u64)>, max_age_ms: Option<u64>, now_ms: u64) -> Option<Value> {
    let in_scope = match cursor {
        Some((CursorScope::Pane(p), c)) if p == pane => Some(c),
        _ => None,
    };
    if in_scope.is_some_and(|c| event.seq <= c) {
        return None;
    }
    let at = event.cursor.clone();
    let fresh = within_age(&event, max_age_ms, now_ms);
    // Past an expired event as much as a fresh one, so the next poll, which may set no age limit, doesn't deliver it.
    // Like the shared ring, expiring counts as truncation only for a reader that came with a cursor.
    let truncated = matches!(cursor, Some((CursorScope::Stale, _))) || (!fresh && cursor.is_some());
    Some(reply(at, truncated, if fresh { vec![event] } else { Vec::new() }))
}

impl Relay {
    /// Records a finished handoff event in its owner's bounded ring buffer and wakes long-polling readers to inspect
    /// it in order.
    pub(crate) fn record_handoff_event(&self, handoff_id: String, tab: i64, outcome: &str) -> HandoffEvent {
        let event = self.st().record_handoff(&self.instance_id, handoff_id, tab, outcome);
        self.handoff_events_notify.notify_waiters();
        event
    }

    /// Claims the single winning terminal outcome for a handoff so racing completion/timeout/cancellation paths never
    /// emit duplicate or conflicting events. Returns `(won, winning_outcome)`.
    pub(super) fn claim_handoff_outcome(terminal: &std::sync::OnceLock<&'static str>, outcome: &'static str) -> (bool, &'static str) {
        if terminal.set(outcome).is_ok() {
            (true, outcome)
        } else {
            (false, terminal.get().copied().expect("terminal outcome is set when OnceLock::set fails"))
        }
    }

    /// Locks in the terminal outcome for a handoff whose lifecycle task is already gone, reattaches the tab (and
    /// enforces `allowedOrigins`) if needed, and publishes `handoff.finished` only afterwards.
    pub(super) fn finish_orphaned_handoff(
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
    #[cfg(test)]
    pub async fn poll_handoff_events(&self, cursor: Option<(&str, u64)>, handoff_id: Option<&str>, tab: Option<i64>, max_age_ms: Option<u64>, wait_ms: u64) -> Value {
        self.poll_handoff_events_for(&Caller::Shared, cursor, handoff_id, tab, max_age_ms, wait_ms).await
    }

    /// Without a handoffId, a pane tab's events reach only that pane's callers and everything else reads the shared
    /// ring. A handoffId is itself the capability to read its one event, wherever that is.
    pub async fn poll_handoff_events_for(
        &self,
        caller: &Caller,
        cursor: Option<(&str, u64)>,
        handoff_id: Option<&str>,
        tab: Option<i64>,
        max_age_ms: Option<u64>,
        wait_ms: u64,
    ) -> Value {
        let wait_ms = wait_ms.min(25_000);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let capability = |event: &HandoffEvent| handoff_id.is_none_or(|id| crate::secrets::secrets_equal(&event.handoff_id, Some(id)));
        let matches = |event: &HandoffEvent| tab.is_none_or(|t| event.tab == t) && capability(event);
        let pane_match = |st: &State| handoff_id.and_then(|id| st.pane_handoff_event(id)).filter(|(_, e)| tab.is_none_or(|t| e.tab == t));
        let within = |event: &HandoffEvent, now_ms: u64| within_age(event, max_age_ms, now_ms);
        let scoped = cursor.map(|(prefix, c)| (CursorScope::parse(prefix, &self.instance_id), c));

        // The ring this poll reads, chosen once and re-checked on every wakeup.
        let (owner, ring_tab) = match (handoff_id, tab) {
            (None, Some(t)) if TabOwner::of(t).is_pane() && self.st().may_name(caller, t) => (TabOwner::of(t), t),
            _ => (TabOwner::Shared, 0),
        };
        let scope = owner.cursor_scope(&self.instance_id);
        let answer = |latest: u64, truncated: bool, events: Vec<HandoffEvent>| reply(format_handoff_cursor(&scope, latest), truncated, events);

        let foreign = scoped.is_some_and(|(from, _)| from.owner() != Some(owner));
        // With a handoffId, a cursor into another ring of this instance says nothing about where this one stands.
        let echo = match (scoped, cursor) {
            (Some((CursorScope::Pane(_), c)), Some((prefix, _))) if handoff_id.is_some() => Some(format_handoff_cursor(prefix, c)),
            _ => None,
        };

        // A cursor from another relay instance is always stale: reply immediately with truncated: true and retained matches.
        if foreign && echo.is_none() {
            let st = self.st();
            let now_ms = browse_core::time::now_ms();
            if let Some((pane, event)) = pane_match(&st)
                && let Some(found) = capability_reply(event, pane, scoped, max_age_ms, now_ms)
            {
                return found;
            }
            let ring = st.ring_of(ring_tab);
            let matched = ring.events.iter().filter(|e| matches(e) && within(e, now_ms)).cloned().collect();
            return answer(ring.seq, true, matched);
        }

        let mut after = if echo.is_some() { Some(0) } else { cursor.map(|(_, seq)| seq) };
        let mut apply_age = true;
        // Where a cursorless reader resumes after skipping the expired event it named.
        let mut resume = None;
        loop {
            // Register wake interest before locking `st` so concurrent insertions always wake an ordered buffer read.
            let woken = self.handoff_events_notify.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();

            let (latest, truncated, matched) = {
                let st = self.st();
                let now_ms = browse_core::time::now_ms();
                if owner.is_pane() && !st.may_name(caller, ring_tab) {
                    // Membership ended: from here this reads like any other foreign tab's stream.
                    return reply(format_handoff_cursor(&self.instance_id, st.handoffs.seq), true, Vec::new());
                }
                if resume.is_none()
                    && let Some((pane, event)) = pane_match(&st)
                    && let Some(found) = capability_reply(event, pane, scoped, max_age_ms.filter(|_| apply_age), now_ms)
                {
                    if cursor.is_some() || found["events"].as_array().is_some_and(|events| !events.is_empty()) {
                        return found;
                    }
                    resume = found["cursor"].as_str().map(str::to_string);
                }
                let ring = st.ring_of(ring_tab);
                let latest = ring.seq;
                let oldest = ring.events.front().map(|e| e.seq);
                let (min_seq, mut truncated) = match after {
                    _ if echo.is_some() => (after.unwrap_or(0), false),
                    Some(c) => (c, c > latest || oldest.is_some_and(|first| c.saturating_add(1) < first)),
                    None => (0, false),
                };
                let mut matched = Vec::new();
                // Without a cursor, only replay an explicit handoffId so a 0 ms race after handoff(wait: false) never misses.
                if after.is_some_and(|c| c <= latest) || (after.is_none() && handoff_id.is_some()) {
                    for event in ring.events.iter().filter(|e| e.seq > min_seq && matches(e)) {
                        if !apply_age || within(event, now_ms) {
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
            let answer = |truncated: bool, events: Vec<HandoffEvent>| match resume.as_ref().or(echo.as_ref()) {
                Some(echo) if events.is_empty() => reply(echo.clone(), truncated, events),
                _ => answer(latest, truncated, events),
            };

            if !matched.is_empty() || truncated || wait_ms == 0 || tokio::time::Instant::now() >= deadline {
                return answer(truncated, matched);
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
            return answer(false, Vec::new());
        }
    }

    /// The cursor before anything a handoff on `tab` starting now will emit.
    pub(super) fn handoff_cursor(&self, st: &State, tab: i64) -> String {
        format_handoff_cursor(&TabOwner::of(tab).cursor_scope(&self.instance_id), st.ring_of(tab).seq)
    }
}
