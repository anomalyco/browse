//! The tab's network-quiet signal (`TabDriver::network_quiet`) over the requests the driver already sees.
//!
//! Counts what a page waits on before it shows content (documents, frames, scripts, fetch/XHR and anything without a
//! destination), like the Chrome extension's `net.quiet`; images, styles, fonts and media don't hold it. A waiter
//! sleeps until the earliest moment the tab can be quiet and is woken by finished requests and commits, never by a
//! polling tick.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use browse_core::NetQuiet;

/// Requests in flight longer than this (long polls, streams, beacons) no longer keep the tab busy.
pub(crate) const STALE: Duration = Duration::from_secs(1);

/// Fetch destinations that never hold a page's first content.
const IGNORED: &[&str] = &["image", "style", "font", "audio", "video", "track", "manifest", "report"];

/// The tab's counted requests in flight and its last network activity.
pub(crate) struct NetActivity {
    inflight: HashMap<String, Instant>,
    last: Instant,
}

impl Default for NetActivity {
    fn default() -> Self {
        Self { inflight: HashMap::new(), last: Instant::now() }
    }
}

impl NetActivity {
    /// A request started (`network.beforeRequestSent`); `destination` is its fetch destination.
    pub(crate) fn started(&mut self, id: &str, destination: &str, now: Instant) {
        if id.is_empty() || IGNORED.contains(&destination) {
            return;
        }
        self.inflight.insert(id.to_string(), now);
        self.last = now;
    }

    /// A request finished or failed. Whether it was counted (only then can a waiter be quiet sooner).
    pub(crate) fn finished(&mut self, id: &str, now: Instant) -> bool {
        if self.inflight.remove(id).is_none() {
            return false;
        }
        self.last = now;
        true
    }

    /// The top-level document committed: the quiet window starts again.
    pub(crate) fn committed(&mut self, now: Instant) {
        self.last = now;
    }

    /// The tab's state at `now` for a `quiet` window, and the earliest moment it can be quiet if nothing else happens.
    pub(crate) fn status(&mut self, now: Instant, quiet: Duration) -> (NetQuiet, Instant) {
        self.inflight.retain(|_, started| now.saturating_duration_since(*started) < STALE * 30);
        let young: Vec<Instant> =
            self.inflight.values().copied().filter(|started| now.saturating_duration_since(*started) < STALE).collect();
        let since_last = now.saturating_duration_since(self.last);
        let mut next = self.last + quiet;
        if let Some(youngest) = young.iter().max() {
            next = next.max(*youngest + STALE);
        }
        let answer = NetQuiet {
            quiet: young.is_empty() && since_last >= quiet,
            inflight: u32::try_from(young.len()).unwrap_or(u32::MAX),
            since_last,
        };
        (answer, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn quiet_after_the_window_with_nothing_in_flight() {
        let t0 = Instant::now();
        let mut net = NetActivity { inflight: HashMap::new(), last: t0 };
        net.started("a", "", t0);
        net.started("img", "image", t0 + 10 * MS);
        let (answer, next) = net.status(t0 + 50 * MS, 120 * MS);
        assert_eq!((answer.quiet, answer.inflight, answer.since_last), (false, 1, 50 * MS));
        assert_eq!(next, t0 + STALE);
        assert!(net.finished("a", t0 + 100 * MS));
        assert!(!net.finished("img", t0 + 110 * MS));
        let (answer, next) = net.status(t0 + 150 * MS, 120 * MS);
        assert_eq!((answer.quiet, answer.inflight), (false, 0));
        assert_eq!(next, t0 + 220 * MS);
        let (answer, _) = net.status(t0 + 220 * MS, 120 * MS);
        assert!(answer.quiet);
        assert_eq!(answer.since_last, 120 * MS);
    }

    #[test]
    fn requests_older_than_a_second_are_ignored() {
        let t0 = Instant::now();
        let mut net = NetActivity { inflight: HashMap::new(), last: t0 };
        net.started("poll", "", t0);
        assert_eq!(net.status(t0 + 999 * MS, 120 * MS).0.inflight, 1);
        let (answer, _) = net.status(t0 + STALE, 120 * MS);
        assert!(answer.quiet && answer.inflight == 0);
    }

    #[test]
    fn a_commit_restarts_the_window() {
        let t0 = Instant::now();
        let mut net = NetActivity { inflight: HashMap::new(), last: t0 };
        net.committed(t0 + 500 * MS);
        let (answer, next) = net.status(t0 + 550 * MS, 120 * MS);
        assert!(!answer.quiet);
        assert_eq!(next, t0 + 620 * MS);
    }
}
