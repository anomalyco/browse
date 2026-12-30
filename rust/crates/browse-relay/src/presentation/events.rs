//! Finished-handoff events: the bounded ring, its cursors, and long-polling readers.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::relay::Relay;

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

impl Relay {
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
            let matched = st.handoff_events.iter().filter(|e| matches(e) && within_age(e, now_ms)).cloned().collect();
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
                    for event in st.handoff_events.iter().filter(|e| e.seq > min_seq && matches(e)) {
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
}
