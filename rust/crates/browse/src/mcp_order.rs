//! Per-tab call order for `browse mcp`. Clients often send several tool calls at once, and each runs on its own
//! thread; without this, calls for one tab reach the page in whatever order those threads get there (a click before
//! the fill sent ahead of it, a snapshot before the click). Calls that name a tab take a ticket in the order they
//! arrive and run one at a time in that order; calls for other tabs, and calls without a tab, stay parallel.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::Value;

/// How a tool takes part in its tab's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Waits for the calls before it and holds the tab until it finishes.
    Hold,
    /// Waits for the calls before it, then lets the next one go: it waits on the user, not the page (handoff,
    /// demonstrate), and holding the tab for that long would stall every later call.
    Start,
}

/// A normalized tab identity as parsed by `browse_core::tab_argument`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum TabKey {
    Id(i64),
    Chosen(String),
}

impl TabKey {
    /// Whether two keys may name the same physical tab. Each tab has one numeric id and at most one unique chosen id,
    /// but `browse mcp` cannot resolve a chosen id to its numeric id, so numeric and chosen keys order conservatively.
    fn may_alias(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Id(a), Self::Id(b)) => a == b,
            (Self::Chosen(a), Self::Chosen(b)) => a == b,
            (Self::Id(_), Self::Chosen(_)) | (Self::Chosen(_), Self::Id(_)) => true,
        }
    }
}

/// Which tabs a tool call orders against.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    /// One or more named tabs (sorted, deduplicated, non-empty).
    Tabs(Vec<TabKey>),
    /// Every tab: `tabs close` by `group`, since `browse mcp` doesn't know which tabs belong to a group.
    All,
}

/// The scope and mode for a tool call, or None when it takes no part: no tab, or `dialog`, which answers a dialog
/// that can be what keeps an earlier call from finishing.
fn mode(name: &str, arguments: &Value) -> Option<(Scope, Mode)> {
    if name == "dialog" {
        return None;
    }
    if name == "tabs" && arguments.get("action").and_then(Value::as_str).map(str::trim) == Some("close") {
        // `group` (with or without `idleMinutes`) can close any tab, and this proxy doesn't track group membership.
        if arguments.get("group").and_then(Value::as_str).is_some_and(|group| !group.trim().is_empty()) {
            return Some((Scope::All, Mode::Hold));
        }
        let mut keys: Vec<TabKey> = arguments.get("tab").and_then(tab_key).into_iter().collect();
        if let Some(list) = arguments.get("tabs").and_then(Value::as_array) {
            keys.extend(list.iter().filter_map(tab_key));
        }
        keys.sort_unstable();
        keys.dedup();
        return (!keys.is_empty()).then_some((Scope::Tabs(keys), Mode::Hold));
    }
    let key = tab_key(arguments.get("tab")?)?;
    let mode = match name {
        "handoff" if !browse_core::is_handoff_cancel(name, arguments) => Mode::Start,
        "demonstrate" => Mode::Start,
        _ => Mode::Hold,
    };
    Some((Scope::Tabs(vec![key]), mode))
}

/// One key per tab, normalized with the relay's parser: `7`, `"7"`, and `"007"` are the same tab, and `" work-mail "`
/// matches `"work-mail"`. Invalid values are rejected by the relay before touching any tab.
fn tab_key(tab: &Value) -> Option<TabKey> {
    match browse_core::tab_argument(tab).ok()? {
        browse_core::TabArg::Id(id) => Some(TabKey::Id(id)),
        browse_core::TabArg::Chosen(chosen) => Some(TabKey::Chosen(chosen)),
    }
}

#[derive(Default)]
pub(crate) struct TabOrder {
    state: Mutex<State>,
    turn: Condvar,
}

#[derive(Default)]
struct State {
    next: u64,
    queues: HashMap<TabKey, VecDeque<u64>>,
    barriers: VecDeque<u64>,
}

impl State {
    /// Whether `seq` has no earlier conflicting call ahead of it. Every ticket waits only on strictly smaller
    /// sequence numbers assigned under one lock, so multi-tab, alias, and barrier waits cannot form a cycle.
    fn is_ready(&self, scope: &Scope, seq: u64) -> bool {
        match scope {
            Scope::Tabs(keys) => {
                self.barriers.front().is_none_or(|&barrier| barrier > seq)
                    && self.queues.iter().all(|(other, queue)| {
                        queue.front().is_none_or(|&front| front >= seq || !keys.iter().any(|key| key.may_alias(other)))
                    })
            }
            Scope::All => {
                self.barriers.front() == Some(&seq)
                    && self.queues.values().all(|queue| queue.front().is_none_or(|&front| front > seq))
            }
        }
    }
}

/// A call's place in line. Dropping it lets later calls for the same tab(s) go.
pub(crate) struct Ticket {
    order: Arc<TabOrder>,
    place: Option<(Scope, u64, Mode)>,
}

impl TabOrder {
    /// Takes the call's place in line. Called on the thread that reads requests, so places follow arrival order.
    pub(crate) fn enqueue(self: &Arc<Self>, name: &str, arguments: &Value) -> Ticket {
        let place = mode(name, arguments).map(|(scope, mode)| {
            let mut state = self.state.lock().unwrap();
            let seq = state.next;
            state.next += 1;
            match &scope {
                Scope::Tabs(keys) => {
                    for key in keys {
                        state.queues.entry(key.clone()).or_default().push_back(seq);
                    }
                }
                Scope::All => state.barriers.push_back(seq),
            }
            (scope, seq, mode)
        });
        Ticket { order: self.clone(), place }
    }

    /// Wakes waiting calls so a cancelled one notices.
    pub(crate) fn wake(&self) {
        self.turn.notify_all();
    }

    fn leave(&self, scope: &Scope, seq: u64) {
        let mut state = self.state.lock().unwrap();
        match scope {
            Scope::Tabs(keys) => {
                for key in keys {
                    if let Some(queue) = state.queues.get_mut(key) {
                        queue.retain(|&each| each != seq);
                        if queue.is_empty() {
                            state.queues.remove(key);
                        }
                    }
                }
            }
            Scope::All => state.barriers.retain(|&each| each != seq),
        }
        drop(state);
        self.turn.notify_all();
    }
}

impl Ticket {
    /// Blocks until every call that arrived before this one for the same tab has finished. Returns false, and gives
    /// up the place, when `cancelled` says the call was cancelled while it waited.
    pub(crate) fn wait(&mut self, cancelled: impl Fn() -> bool) -> bool {
        let Some((scope, seq, mode)) = self.place.clone() else { return !cancelled() };
        let mut state = self.order.state.lock().unwrap();
        loop {
            if cancelled() {
                drop(state);
                self.release();
                return false;
            }
            if state.is_ready(&scope, seq) {
                break;
            }
            // The timeout is a backstop; leave and wake notify.
            state = self.order.turn.wait_timeout(state, Duration::from_millis(250)).unwrap().0;
        }
        drop(state);
        if mode == Mode::Start {
            self.release();
        }
        true
    }

    fn release(&mut self) {
        if let Some((scope, seq, _)) = self.place.take() {
            self.order.leave(&scope, seq);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    fn is_ready(order: &TabOrder, ticket: &Ticket) -> bool {
        let Some((scope, seq, _)) = ticket.place.as_ref() else { return true };
        order.state.lock().unwrap().is_ready(scope, *seq)
    }

    #[test]
    fn calls_for_one_tab_run_in_arrival_order_and_other_tabs_stay_parallel() {
        let order = Arc::new(TabOrder::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        // Placed in this order on one thread, as requests are read; the threads then start in reverse.
        let calls = [("fill", json!({ "tab": 1 })), ("click", json!({ "tab": "1" })), ("snapshot", json!({ "tab": 1 }))];
        let tickets: Vec<_> = calls.iter().map(|(name, args)| order.enqueue(name, args)).collect();
        let mut other = order.enqueue("click", &json!({ "tab": 2 }));
        assert!(other.wait(|| false), "another tab doesn't wait for tab 1");
        drop(other);
        let handles: Vec<_> = tickets
            .into_iter()
            .zip(calls)
            .rev()
            .map(|(mut ticket, (name, _))| {
                let log = log.clone();
                std::thread::spawn(move || {
                    assert!(ticket.wait(|| false));
                    log.lock().unwrap().push(name);
                    std::thread::sleep(Duration::from_millis(20));
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(*log.lock().unwrap(), vec!["fill", "click", "snapshot"]);
        assert!(order.state.lock().unwrap().queues.is_empty());
    }

    #[test]
    fn a_cancelled_waiting_call_gives_up_its_place() {
        let order = Arc::new(TabOrder::default());
        let mut first = order.enqueue("click", &json!({ "tab": 1 }));
        let mut second = order.enqueue("click", &json!({ "tab": 1 }));
        let mut third = order.enqueue("snapshot", &json!({ "tab": 1 }));
        assert!(first.wait(|| false));
        let cancelled = AtomicBool::new(true);
        assert!(!second.wait(|| cancelled.load(Ordering::SeqCst)));
        drop(first);
        assert!(third.wait(|| false), "the cancelled call no longer holds the line");
    }

    #[test]
    fn user_waits_let_the_next_call_go_and_dialog_and_tabless_calls_never_wait() {
        let order = Arc::new(TabOrder::default());
        let mut handoff = order.enqueue("handoff", &json!({ "tab": 1, "message": "sign in" }));
        assert!(handoff.wait(|| false));
        assert!(order.enqueue("snapshot", &json!({ "tab": 1 })).wait(|| false), "handoff doesn't hold the tab");
        let _held = {
            let mut held = order.enqueue("eval", &json!({ "tab": 1 }));
            assert!(held.wait(|| false));
            held
        };
        assert!(order.enqueue("dialog", &json!({ "tab": 1 })).place.is_none());
        assert!(order.enqueue("navigate", &json!({ "url": "https://example.com" })).place.is_none());
        let labelled = order.enqueue("click", &json!({ "tab": "work-mail" }));
        assert_eq!(labelled.place.as_ref().map(|p| &p.0), Some(&Scope::Tabs(vec![TabKey::Chosen("work-mail".into())])));
    }

    #[test]
    fn tabs_close_by_tabs_waits_for_all_named_tabs_and_leaves_others_parallel() {
        let order = Arc::new(TabOrder::default());
        let mut fill = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut second = order.enqueue("click", &json!({ "tab": 2 }));
        let mut close = order.enqueue("tabs", &json!({ "action": "close", "tabs": ["1", "002", 1, null] }));
        let mut after_one = order.enqueue("snapshot", &json!({ "tab": 1 }));
        let mut after_two = order.enqueue("snapshot", &json!({ "tab": 2 }));
        let mut unrelated = order.enqueue("click", &json!({ "tab": 3 }));

        assert!(fill.wait(|| false));
        assert!(second.wait(|| false));
        assert!(unrelated.wait(|| false), "an unrelated tab doesn't wait for tabs close");
        drop(unrelated);

        assert!(!is_ready(&order, &close));
        assert!(!is_ready(&order, &after_one));
        assert!(!is_ready(&order, &after_two));

        drop(fill);
        assert!(!is_ready(&order, &close), "close still waits for tab 2");
        assert!(!is_ready(&order, &after_one), "later call on tab 1 still waits behind the close");

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let close_thread = std::thread::spawn(move || {
            assert!(close.wait(|| false));
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });

        drop(second);
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("close runs once every named tab finishes");
        assert!(!is_ready(&order, &after_one), "close holds tab 1 until it finishes");
        assert!(!is_ready(&order, &after_two), "close holds tab 2 until it finishes");

        release_tx.send(()).unwrap();
        close_thread.join().unwrap();
        assert!(after_one.wait(|| false));
        assert!(after_two.wait(|| false));
        drop((after_one, after_two));

        let combined = order.enqueue("tabs", &json!({ "action": "close", "tab": 3, "tabs": [1, "2"] }));
        assert_eq!(
            combined.place.as_ref().map(|p| &p.0),
            Some(&Scope::Tabs(vec![TabKey::Id(1), TabKey::Id(2), TabKey::Id(3)]))
        );
        drop(combined);
        assert!(order.enqueue("tabs", &json!({ "action": "close", "tabs": [] })).place.is_none());
        assert!(order.enqueue("tabs", &json!({ "action": "close", "idleMinutes": 0 })).place.is_none());

        let state = order.state.lock().unwrap();
        assert!(state.queues.is_empty() && state.barriers.is_empty());
    }

    #[test]
    fn chosen_ids_normalize_like_relay_and_order_against_numeric_aliases() {
        let order = Arc::new(TabOrder::default());
        let mut fill = order.enqueue("fill", &json!({ "tab": "work-mail" }));
        let mut close = order.enqueue("tabs", &json!({ "action": "close", "tabs": [" work-mail ", "work-mail"] }));
        let mut after = order.enqueue("snapshot", &json!({ "tab": "  work-mail" }));
        let mut other_chosen = order.enqueue("click", &json!({ "tab": "calendar" }));

        assert_eq!(close.place.as_ref().map(|p| &p.0), Some(&Scope::Tabs(vec![TabKey::Chosen("work-mail".into())])));
        assert!(fill.wait(|| false));
        assert!(other_chosen.wait(|| false), "distinct chosen ids stay parallel");
        drop(other_chosen);
        assert!(!is_ready(&order, &close), "padded chosen id shares the same lane");
        assert!(!is_ready(&order, &after));

        drop(fill);
        assert!(close.wait(|| false));
        assert!(!is_ready(&order, &after));
        drop(close);
        assert!(after.wait(|| false));
        drop(after);

        for invalid in [json!("   "), json!(" 7 "), json!(-1), json!("Work-Mail")] {
            assert!(order.enqueue("click", &json!({ "tab": invalid })).place.is_none());
        }

        // Numeric and chosen ids may refer to the same physical tab, so they order conservatively in both directions.
        let mut numeric_fill = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut chosen_close = order.enqueue("tabs", &json!({ "action": "close", "tabs": ["work-mail"] }));
        assert!(numeric_fill.wait(|| false));
        assert!(!is_ready(&order, &chosen_close), "chosen close waits behind earlier numeric call");
        drop(numeric_fill);
        assert!(chosen_close.wait(|| false));
        drop(chosen_close);

        let mut chosen_fill = order.enqueue("fill", &json!({ "tab": "work-mail" }));
        let mut numeric_close = order.enqueue("tabs", &json!({ "action": "close", "tabs": [1] }));
        assert!(chosen_fill.wait(|| false));
        assert!(!is_ready(&order, &numeric_close), "numeric close waits behind earlier chosen call");
        drop(chosen_fill);
        assert!(numeric_close.wait(|| false));
        drop(numeric_close);

        let state = order.state.lock().unwrap();
        assert!(state.queues.is_empty() && state.barriers.is_empty());
    }

    #[test]
    fn cancellation_wins_when_earlier_ticket_releases_concurrently() {
        let order = Arc::new(TabOrder::default());
        assert!(!order.enqueue("navigate", &json!({ "url": "https://example.com" })).wait(|| true));

        let mut first = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut ready_close = order.enqueue("tabs", &json!({ "action": "close", "tab": 1 }));
        let mut after_ready = order.enqueue("snapshot", &json!({ "tab": 1 }));
        assert!(first.wait(|| false));
        drop(first);
        assert!(is_ready(&order, &ready_close));
        assert!(!ready_close.wait(|| true), "already-ready close must not dispatch once cancelled");
        assert!(after_ready.wait(|| false));
        drop(after_ready);

        let mut held = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut close = order.enqueue("tabs", &json!({ "action": "close", "tabs": [1] }));
        let mut after = order.enqueue("snapshot", &json!({ "tab": 1 }));
        assert!(held.wait(|| false));

        let cancelled = Arc::new(AtomicBool::new(false));
        let close_cancelled = cancelled.clone();
        let (checked_tx, checked_rx) = mpsc::channel();
        let close_thread = std::thread::spawn(move || {
            close.wait(|| {
                let is_cancelled = close_cancelled.load(Ordering::SeqCst);
                let _ = checked_tx.send(());
                is_cancelled
            })
        });

        checked_rx.recv_timeout(Duration::from_secs(5)).expect("close entered wait");
        {
            // Wait until `close` releases `state` inside `wait_timeout`, then cancel before releasing `held`.
            let _guard = order.state.lock().unwrap();
            cancelled.store(true, Ordering::SeqCst);
        }
        drop(held);
        assert!(!close_thread.join().unwrap(), "close cancelled concurrently with release must not dispatch");
        assert!(after.wait(|| false), "cancelled close releases its place for later calls");
        drop(after);

        let state = order.state.lock().unwrap();
        assert!(state.queues.is_empty() && state.barriers.is_empty());
    }

    #[test]
    fn tabs_close_with_reversed_tabs_does_not_deadlock_and_cancel_releases_all_tabs() {
        let order = Arc::new(TabOrder::default());
        let mut first = order.enqueue("tabs", &json!({ "action": "close", "tabs": [1, 2] }));
        let mut second = order.enqueue("tabs", &json!({ "action": "close", "tabs": [2, 1] }));
        assert!(is_ready(&order, &first));
        assert!(!is_ready(&order, &second));

        let log = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        let second_log = log.clone();
        let second_thread = std::thread::spawn(move || {
            assert!(second.wait(|| false));
            second_log.lock().unwrap().push("second");
            done_tx.send(()).unwrap();
        });

        assert!(first.wait(|| false));
        log.lock().unwrap().push("first");
        drop(first);

        done_rx.recv_timeout(Duration::from_secs(5)).expect("second close proceeds without deadlock");
        second_thread.join().unwrap();
        assert_eq!(*log.lock().unwrap(), vec!["first", "second"]);

        let mut held = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut cancelled_close = order.enqueue("tabs", &json!({ "action": "close", "tabs": [1, 2] }));
        let mut after_two = order.enqueue("click", &json!({ "tab": 2 }));
        assert!(held.wait(|| false));
        assert!(!is_ready(&order, &after_two));
        assert!(!cancelled_close.wait(|| true));
        assert!(after_two.wait(|| false), "cancelling a multi-tab close frees tab 2 while tab 1 stays held");
        drop((held, after_two));

        let state = order.state.lock().unwrap();
        assert!(state.queues.is_empty() && state.barriers.is_empty());
    }

    #[test]
    fn tabs_close_by_group_waits_as_barrier_without_blocking_on_user_waits_or_dialog() {
        let order = Arc::new(TabOrder::default());
        let mut handoff = order.enqueue("handoff", &json!({ "tab": 1, "message": "sign in" }));
        let mut demonstrate = order.enqueue("demonstrate", &json!({ "tab": 2, "message": "show me" }));
        assert!(handoff.wait(|| false));
        assert!(demonstrate.wait(|| false));
        assert!(
            order.enqueue("tabs", &json!({ "action": "close", "group": "order" })).wait(|| false),
            "active handoff or demonstrate doesn't stall tabs close by group"
        );
        drop((handoff, demonstrate));

        let mut fill = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut click = order.enqueue("click", &json!({ "tab": 2 }));
        let mut close = order.enqueue("tabs", &json!({ "action": " close ", "group": "order", "idleMinutes": 0 }));
        let mut after = order.enqueue("snapshot", &json!({ "tab": 3 }));

        assert!(fill.wait(|| false));
        assert!(click.wait(|| false));
        assert!(!is_ready(&order, &close));
        assert!(!is_ready(&order, &after));
        assert!(order.enqueue("dialog", &json!({ "tab": 1 })).place.is_none());
        assert!(order.enqueue("tabs", &json!({ "action": "list", "group": "order" })).place.is_none());
        assert!(order.enqueue("tabs", &json!({ "action": "new", "group": "order" })).place.is_none());
        assert!(order.enqueue("tabs", &json!({ "action": "close", "group": "   " })).place.is_none());

        drop(fill);
        assert!(!is_ready(&order, &close), "group close still waits for tab 2");

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let close_thread = std::thread::spawn(move || {
            assert!(close.wait(|| false));
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });

        drop(click);
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("group close runs after earlier tab calls");
        assert!(!is_ready(&order, &after), "later tab call waits behind the group close");

        release_tx.send(()).unwrap();
        close_thread.join().unwrap();
        assert!(after.wait(|| false));
        drop(after);

        let mut held = order.enqueue("fill", &json!({ "tab": 1 }));
        let mut cancelled_close = order.enqueue("tabs", &json!({ "action": "close", "group": "order" }));
        let mut after_other = order.enqueue("click", &json!({ "tab": 3 }));
        assert!(held.wait(|| false));
        assert!(!is_ready(&order, &after_other));
        assert!(!cancelled_close.wait(|| true));
        assert!(after_other.wait(|| false), "cancelling a group close lets later calls on other tabs proceed");
        drop((held, after_other));

        let state = order.state.lock().unwrap();
        assert!(state.queues.is_empty() && state.barriers.is_empty());
    }

    #[test]
    fn handoff_cancel_runs_past_start_and_holds_later_fill() {
        let order = Arc::new(TabOrder::default());
        let mut start = order.enqueue("handoff", &json!({ "tab": 1, "message": "Sign in" }));
        let mut cancel = order.enqueue("handoff", &json!({ "tab": 1, "action": "cancel" }));
        let mut fill = order.enqueue("fill", &json!({ "tab": 1 }));

        assert!(start.wait(|| false));
        // `start` is Mode::Start so `cancel` runs immediately even while `start`'s ticket stays alive.
        assert!(is_ready(&order, &cancel));
        assert!(cancel.wait(|| false));
        // `cancel` is Mode::Hold so a subsequent `fill` waits until `cancel` finishes.
        assert!(!is_ready(&order, &fill));

        drop(cancel);
        assert!(fill.wait(|| false));
        drop((fill, start));
        assert!(order.state.lock().unwrap().queues.is_empty());
    }
}
