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

/// The mode for a tool call, or None when it takes no part: no tab, or `dialog`, which answers a dialog that can be
/// what keeps an earlier call from finishing.
fn mode(name: &str, arguments: &Value) -> Option<(String, Mode)> {
    let key = tab_key(arguments.get("tab")?)?;
    match name {
        "dialog" => None,
        "handoff" | "demonstrate" => Some((key, Mode::Start)),
        _ => Some((key, Mode::Hold)),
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
    place: Option<(String, u64, Mode)>,
}

impl TabOrder {
    /// Takes the call's place in line. Called on the thread that reads requests, so places follow arrival order.
    pub(crate) fn enqueue(self: &Arc<Self>, name: &str, arguments: &Value) -> Ticket {
        let place = mode(name, arguments).map(|(key, mode)| {
            let mut state = self.state.lock().unwrap();
            let seq = state.next;
            state.next += 1;
            state.queues.entry(key.clone()).or_default().push_back(seq);
            (key, seq, mode)
        });
        Ticket { order: self.clone(), place }
    }

    /// Wakes waiting calls so a cancelled one notices.
    pub(crate) fn wake(&self) {
        self.turn.notify_all();
    }

    fn leave(&self, key: &str, seq: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(queue) = state.queues.get_mut(key) {
            queue.retain(|each| *each != seq);
            if queue.is_empty() {
                state.queues.remove(key);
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
        let Some((key, seq, mode)) = self.place.clone() else { return true };
        let mut state = self.order.state.lock().unwrap();
        loop {
            if state.queues.get(&key).and_then(VecDeque::front) == Some(&seq) {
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

    fn release(&mut self) {
        if let Some((key, seq, _)) = self.place.take() {
            self.order.leave(&key, seq);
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
        assert_eq!(labelled.place.take().map(|p| p.0).as_deref(), Some("id:work-mail"));
    }
}
