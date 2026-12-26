//! Per-tab call order for `browse mcp`. Clients often send several tool calls at once, and each runs on its own
//! thread; without this, calls for one tab reach the page in whatever order those threads get there (a click before
//! the fill sent ahead of it, a snapshot before the click). Calls that name a tab take a ticket in the order they
//! arrive and run one at a time in that order; calls for other tabs, and calls without a tab, stay parallel. A `tabs`
//! close that names several tabs takes a place in each of their lines; one that closes a `group` waits behind every
//! call already in line, since which tabs are in the group is only known when it runs.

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

/// Which lines a call joins.
#[derive(Debug, PartialEq, Eq)]
enum Places {
    /// These tabs' lines.
    Tabs(Vec<String>),
    /// These tabs' lines and every line that has calls in it when the call arrives.
    Every(Vec<String>),
}

/// The lines and mode for a tool call, or None when it takes no part: no tab, or `dialog`, which answers a dialog that
/// can be what keeps an earlier call from finishing.
fn mode(name: &str, arguments: &Value) -> Option<(Places, Mode)> {
    let mut keys: Vec<String> = arguments.get("tab").and_then(tab_key).into_iter().collect();
    let mut group = false;
    if name == "tabs" && arguments.get("action").and_then(Value::as_str) == Some("close") {
        if let Some(Value::Array(list)) = arguments.get("tabs") {
            keys.extend(list.iter().filter_map(tab_key));
        }
        group = arguments.get("group").and_then(Value::as_str).is_some_and(|g| !g.is_empty());
    }
    let places = match (group, keys.is_empty()) {
        (true, _) => Places::Every(keys),
        (false, true) => return None,
        (false, false) => Places::Tabs(keys),
    };
    match name {
        "dialog" => None,
        "handoff" | "demonstrate" => Some((places, Mode::Start)),
        _ => Some((places, Mode::Hold)),
    }
}

/// One key per tab as the call names it: `7` and `"7"` are the same tab; a chosen id like `work-mail` is its own key.
fn tab_key(tab: &Value) -> Option<String> {
    match tab {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if text.trim().parse::<i64>().is_ok() => Some(text.trim().parse::<i64>().ok()?.to_string()),
        Value::String(text) if !text.is_empty() => Some(format!("id:{text}")),
        _ => None,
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
    queues: HashMap<String, VecDeque<u64>>,
}

/// A call's place in its tab's queue. Dropping it lets the next call for the tab go.
pub(crate) struct Ticket {
    order: Arc<TabOrder>,
    place: Option<(Vec<String>, u64, Mode)>,
}

impl TabOrder {
    /// Takes the call's place in line. Called on the thread that reads requests, so places follow arrival order.
    pub(crate) fn enqueue(self: &Arc<Self>, name: &str, arguments: &Value) -> Ticket {
        let place = mode(name, arguments).map(|(places, mode)| {
            let mut state = self.state.lock().unwrap();
            let seq = state.next;
            state.next += 1;
            let mut keys = match places {
                Places::Tabs(keys) => keys,
                Places::Every(mut keys) => {
                    keys.extend(state.queues.keys().cloned());
                    keys
                }
            };
            keys.sort();
            keys.dedup();
            // One number in every line it joins, taken under one lock: later calls sit behind it in each line, so two
            // calls never wait on each other.
            for key in &keys {
                state.queues.entry(key.clone()).or_default().push_back(seq);
            }
            (keys, seq, mode)
        });
        Ticket { order: self.clone(), place }
    }

    /// Wakes waiting calls so a cancelled one notices.
    pub(crate) fn wake(&self) {
        self.turn.notify_all();
    }

    fn leave(&self, keys: &[String], seq: u64) {
        let mut state = self.state.lock().unwrap();
        for key in keys {
            if let Some(queue) = state.queues.get_mut(key) {
                queue.retain(|each| *each != seq);
                if queue.is_empty() {
                    state.queues.remove(key);
                }
            }
        }
        drop(state);
        self.turn.notify_all();
    }
}

impl Ticket {
    /// Blocks until every call that arrived before this one for the same tab has finished. Returns false, and gives
    /// up the place, when `cancelled` says the call was cancelled while it waited.
    pub(crate) fn wait(&mut self, cancelled: impl Fn() -> bool) -> bool {
        let Some((keys, seq, mode)) = self.place.clone() else { return true };
        let mut state = self.order.state.lock().unwrap();
        loop {
            if first_in_every(&state, &keys, seq) {
                break;
            }
            if cancelled() {
                drop(state);
                self.release();
                return false;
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

    #[cfg(test)]
    fn is_turn(&self) -> bool {
        self.place.as_ref().is_none_or(|(keys, seq, _)| first_in_every(&self.order.state.lock().unwrap(), keys, *seq))
    }

    fn release(&mut self) {
        if let Some((keys, seq, _)) = self.place.take() {
            self.order.leave(&keys, seq);
        }
    }
}

fn first_in_every(state: &State, keys: &[String], seq: u64) -> bool {
    keys.iter().all(|key| state.queues.get(key).and_then(VecDeque::front) == Some(&seq))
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
        let mut labelled = order.enqueue("click", &json!({ "tab": "work-mail" }));
        assert_eq!(labelled.place.take().map(|p| p.0), Some(vec!["id:work-mail".to_string()]));
    }

    #[test]
    fn closing_by_tabs_or_group_waits_for_the_calls_sent_before_it() {
        let order = Arc::new(TabOrder::default());
        let fill = order.enqueue("fill", &json!({ "tab": 1 }));
        let other = order.enqueue("click", &json!({ "tab": 3 }));
        let by_tabs = order.enqueue("tabs", &json!({ "action": "close", "tabs": [1, "2"] }));
        let by_group = order.enqueue("tabs", &json!({ "action": "close", "group": "order" }));
        let later = order.enqueue("snapshot", &json!({ "tab": 2 }));
        assert!(order.enqueue("snapshot", &json!({ "tab": 4 })).is_turn(), "a tab no earlier call named stays parallel");
        assert!(order.enqueue("tabs", &json!({ "action": "list", "group": "order" })).place.is_none());
        assert!(fill.is_turn() && other.is_turn());
        assert!(!by_tabs.is_turn(), "closing tab 1 waits for the fill before it");
        drop(fill);
        assert!(by_tabs.is_turn());
        assert!(!by_group.is_turn() && !later.is_turn());
        drop(by_tabs);
        assert!(!by_group.is_turn(), "closing a group waits for every call already in line");
        drop(other);
        assert!(by_group.is_turn() && !later.is_turn());
        drop(by_group);
        assert!(later.is_turn());
        drop(later);
        assert!(order.state.lock().unwrap().queues.is_empty());
    }
}
