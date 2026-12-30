//! Coalesced, bounded frame-tree refresh for root-session events that name an unannounced frame (for example when
//! Chrome activates a prerendered page without emitting `Page.frameNavigated`).

use std::collections::{HashMap, VecDeque};

use browse_core::{CloseReason, DriverError, DriverResult, FrameId, LoadState};
use serde_json::Value;

use crate::{Cdp, DriverState, FrameEntry, Shared};

const MAX_TRACKED_UNKNOWN_FRAMES: usize = 64;
const MAX_BUFFERED_LIFECYCLE: usize = 8;
/// Successful probes that miss an unknown frame before suppressing it, allowing a premature pre-activation probe to
/// recover on a later event without looping on ghost IDs.
const MAX_ABSENT_PROBES: u8 = 2;
/// Unsuccessful (timeout, protocol error, empty tree, or superseded) probes before suppressing an unknown frame ID.
const MAX_INCONCLUSIVE_PROBES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// `Page.getFrameTree` succeeded and was applied to the current navigation revision.
    Observed,
    /// The probe timed out, failed, returned an empty tree, or was superseded by a newer navigation.
    Inconclusive,
}

#[derive(Clone, Copy, Default)]
struct ProbeCounts {
    absent: u8,
    inconclusive: u8,
}

/// Maximum `Page.getFrameTree` attempts during one reattach catch-up when concurrent navigations invalidate the fence.
const MAX_REATTACH_RECONCILE_ATTEMPTS: usize = 4;

/// Snapshot of `(reattach_generation, navigation_revision)` used to drop stale `Page.getFrameTree` replies.
pub(crate) fn tree_fence(st: &DriverState) -> (u64, u64) {
    (st.reattach_generation, st.navigation_revision)
}

/// Reconciles the root frame tree for `generation`, retrying when a concurrent root-session navigation (such as a
/// child iframe navigation) invalidates the in-flight `Page.getFrameTree` fence. Returns `Ok(false)` when a newer
/// reattach superseded `generation`, or an error (leaving `generation` pending) if closed or retries are exhausted.
pub(crate) async fn reconcile_for_reattach(shared: &Shared, cdp: &dyn Cdp, generation: u64) -> DriverResult<bool> {
    for _ in 0..MAX_REATTACH_RECONCILE_ATTEMPTS {
        if shared.reconcile_frame_tree(cdp).await? {
            return Ok(true);
        }
        let st = shared.state.lock().unwrap();
        if st.closed {
            return Err(DriverError::Closed(CloseReason::Closed));
        }
        if st.reattach_generation != generation {
            return Ok(false);
        }
    }
    Err(DriverError::Stale)
}

#[derive(Default)]
pub(crate) struct FrameRefresh {
    /// Whether a background `Page.getFrameTree` task is running for the current `reattach_generation`.
    in_flight: bool,
    /// Unknown frame IDs awaiting the next refresh (coalesced while one is in flight).
    pending: Vec<FrameId>,
    /// Recently detached or exhausted frame IDs absent from the frame tree, so late events never loop.
    absent: VecDeque<FrameId>,
    /// Bounded per-frame miss counts for IDs still eligible for retry on a subsequent event.
    attempts: VecDeque<(FrameId, ProbeCounts)>,
    /// Lifecycle states seen for unknown frames while a refresh is running, replayed once the frame is merged.
    lifecycle: HashMap<FrameId, Vec<(String, LoadState)>>,
}

impl FrameRefresh {
    /// Clears all tracking when the debugger reattaches or the transport closes. Any task spawned for an earlier
    /// `reattach_generation` checks the generation before mutating state and exits without touching the new one.
    pub(crate) fn reset(&mut self) {
        self.in_flight = false;
        self.pending.clear();
        self.absent.clear();
        self.attempts.clear();
        self.lifecycle.clear();
    }

    #[cfg(test)]
    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    #[cfg(test)]
    pub(crate) fn is_pending(&self, id: &FrameId) -> bool {
        self.pending.contains(id)
    }

    /// Remembers a frame as gone so trailing events for it do not trigger another `Page.getFrameTree`.
    pub(crate) fn mark_absent(&mut self, id: FrameId) {
        self.lifecycle.remove(&id);
        self.attempts.retain(|(k, _)| k != &id);
        if self.absent.contains(&id) {
            return;
        }
        if self.absent.len() >= MAX_TRACKED_UNKNOWN_FRAMES {
            self.absent.pop_front();
        }
        self.absent.push_back(id);
    }

    fn record_miss(&mut self, id: FrameId, outcome: ProbeOutcome) {
        if self.absent.contains(&id) {
            return;
        }
        let idx = match self.attempts.iter().position(|(k, _)| k == &id) {
            Some(idx) => idx,
            None => {
                if self.attempts.len() >= MAX_TRACKED_UNKNOWN_FRAMES {
                    self.attempts.pop_front();
                }
                self.attempts.push_back((id.clone(), ProbeCounts::default()));
                self.attempts.len() - 1
            }
        };
        let counts = &mut self.attempts[idx].1;
        let exhausted = match outcome {
            ProbeOutcome::Observed => {
                counts.absent = counts.absent.saturating_add(1);
                counts.absent >= MAX_ABSENT_PROBES
            }
            ProbeOutcome::Inconclusive => {
                counts.inconclusive = counts.inconclusive.saturating_add(1);
                counts.inconclusive >= MAX_INCONCLUSIVE_PROBES
            }
        };
        if exhausted {
            self.mark_absent(id);
        }
    }

    /// Queues `id` for a frame-tree refresh. Returns `true` when the caller should spawn the background task.
    pub(crate) fn request(&mut self, id: FrameId) -> bool {
        if self.absent.contains(&id) {
            return false;
        }
        if !self.pending.contains(&id) && self.pending.len() < MAX_TRACKED_UNKNOWN_FRAMES {
            self.pending.push(id);
        }
        if self.in_flight {
            false
        } else {
            self.in_flight = true;
            true
        }
    }

    /// Drains the queued frame IDs for one `Page.getFrameTree` call, clearing `in_flight` if none remain.
    pub(crate) fn take_batch(&mut self) -> Vec<FrameId> {
        let batch = std::mem::take(&mut self.pending);
        if batch.is_empty() {
            self.in_flight = false;
        }
        batch
    }

    /// Buffers a lifecycle state for an unknown frame while a refresh is in flight.
    pub(crate) fn record_lifecycle(&mut self, id: &FrameId, loader: String, state: LoadState) {
        if !self.in_flight || self.absent.contains(id) {
            return;
        }
        if !self.lifecycle.contains_key(id) && self.lifecycle.len() >= MAX_TRACKED_UNKNOWN_FRAMES {
            return;
        }
        let entries = self.lifecycle.entry(id.clone()).or_default();
        if !entries.iter().any(|(l, s)| l == &loader && *s == state) && entries.len() < MAX_BUFFERED_LIFECYCLE {
            entries.push((loader, state));
        }
    }

    /// Returns buffered lifecycle states matching `loader` (or carrying no loader ID) for a newly merged frame.
    pub(crate) fn take_lifecycle(&mut self, id: &FrameId, loader: &str) -> Vec<LoadState> {
        self.lifecycle
            .remove(id)
            .into_iter()
            .flatten()
            .filter(|(l, _)| l.is_empty() || l == loader)
            .map(|(_, state)| state)
            .collect()
    }

    /// Completes one refresh batch against `known`. Returns `true` if eligible unknown frames arrived meanwhile,
    /// including a same-ID event received while a failed or premature probe was in flight.
    pub(crate) fn finish_batch(
        &mut self,
        batch: Vec<FrameId>,
        known: &HashMap<FrameId, FrameEntry>,
        outcome: ProbeOutcome,
    ) -> bool {
        for id in &batch {
            if known.contains_key(id) {
                self.lifecycle.remove(id);
                self.attempts.retain(|(k, _)| k != id);
            } else {
                self.record_miss(id.clone(), outcome);
            }
        }
        self.pending.retain(|id| !known.contains_key(id) && !self.absent.contains(id));
        self.lifecycle.retain(|id, _| self.pending.contains(id));
        if self.pending.is_empty() {
            self.in_flight = false;
            false
        } else {
            true
        }
    }
}

/// Extracts a candidate frame ID from a root-session CDP event that does not announce or detach the frame itself.
pub(crate) fn unannounced_frame_id<'a>(method: &str, params: &'a Value) -> Option<&'a str> {
    if method.starts_with("Page.") {
        if matches!(method, "Page.frameAttached" | "Page.frameNavigated" | "Page.frameDetached") {
            return None;
        }
        let frame = params.get("frame");
        let parent = params.get("parentFrameId").or_else(|| frame.and_then(|f| f.get("parentId")));
        if parent.and_then(Value::as_str).is_some() {
            return None;
        }
        return params
            .get("frameId")
            .and_then(Value::as_str)
            .or_else(|| frame.and_then(|f| f.get("id")).and_then(Value::as_str))
            .filter(|id| !id.is_empty());
    }
    if method == "Runtime.executionContextCreated" {
        return params
            .get("context")
            .and_then(|c| c.get("auxData"))
            .and_then(|a| a.get("frameId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
    }
    None
}
