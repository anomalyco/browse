//! Active tool calls, client PIDs, pre-arrival cancellations, and per-tab call reservations.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::registry::RunningCall;

use super::State;

/// Active tool calls, client PIDs, pre-arrival cancellations, and chosen-id call reservations.
#[derive(Default)]
pub struct CallTracker {
    /// Tool calls running, by call id.
    pub running: HashMap<u64, RunningCall>,
    /// Why running calls were stopped (the toolbar button, their client exiting), by call id.
    pub stopped: HashMap<u64, String>,
    /// Keys of calls cancelled before they reached the relay (POST /tools/cancel won the race), and when.
    pub cancelled: HashMap<String, Instant>,
    /// Every client process that has called (OpenCode-Browser-Client-Pid), while it lives.
    pub clients: HashSet<u32>,
    /// The chosen-id tabs running calls hold, by call id: a second call on one gets a busy error instead of interleaving.
    pub chosen: HashMap<u64, i64>,
    /// Tabs with an admitted `handoff` or `demonstrate` call, by call id: a second chosen-id user wait gets busy.
    pub user_waits: HashMap<u64, i64>,
}

impl CallTracker {
    pub fn stop_ids(&mut self, ids: &[u64], message: &str) -> usize {
        for id in ids {
            self.stopped.insert(*id, message.to_string());
            self.running[id].abort.abort();
        }
        ids.len()
    }
}

impl State {
    /// Ends the running calls among `ids` that work in `tab`, with `message` as their error; returns how many.
    pub fn stop_calls_with_ids(&mut self, ids: &[u64], tab: i64, message: &str) -> usize {
        let picked: Vec<u64> = ids.iter().copied().filter(|id| self.calls.running.get(id).is_some_and(|call| call.tabs.contains(&tab))).collect();
        self.calls.stop_ids(&picked, message)
    }

    /// A call is running in the tab.
    pub fn tab_call_busy(&self, tab: i64) -> bool {
        self.calls.running.values().any(|c| c.tabs.contains(&tab)) || self.calls.chosen.values().any(|held| *held == tab)
    }

    /// A call is holding the tab against another call naming it by chosen id. Calls waiting on the user (`handoff`,
    /// `demonstrate`) still count in [`Self::tab_busy`], but don't hold up calls after them.
    pub fn tab_chosen_busy(&self, tab: i64) -> bool {
        self.calls.running.values().any(|c| c.holds_chosen && c.tabs.contains(&tab)) || self.calls.chosen.values().any(|held| *held == tab)
    }

    /// A `handoff` or `demonstrate` call holds the tab's user-wait slot (including setup before `start_handoff` and
    /// an active `wait: false` handoff after its call returns).
    pub fn tab_user_wait_busy(&self, tab: i64) -> bool {
        self.table_of(tab).has_handoff(tab)
            || self.calls.running.values().any(|c| !c.holds_chosen && c.tabs.contains(&tab))
            || self.calls.user_waits.values().any(|held| *held == tab)
    }

    /// A call is running in the tab, or a capture or recording.
    pub fn tab_busy(&self, tab: i64) -> bool {
        self.table_of(tab).get(&tab).is_some_and(|t| !t.busy_keys.is_empty()) || self.tab_call_busy(tab)
    }

    /// Background work or another call is using the tab. The chosen-id hold a running call takes on its own tab is
    /// not counted, so a tool can still decide whether that tab is idle.
    pub fn tab_work_busy(&self, tab: i64) -> bool {
        self.table_of(tab).get(&tab).is_some_and(|t| !t.busy_keys.is_empty()) || self.calls.running.values().any(|call| call.tabs.contains(&tab))
    }

    pub fn busy(&self) -> bool {
        !self.calls.running.is_empty() || self.all_tables().any(|table| table.values().any(|t| !t.busy_keys.is_empty()))
    }
}
