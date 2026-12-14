//! Tab network-quiet signal (`TabDriver::network_quiet`) fed by observe-only `browser.webRequest` events.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use browse_core::NetQuiet;

/// Requests in flight longer than this no longer keep the tab busy.
pub(crate) const STALE: Duration = Duration::from_secs(1);

/// Firefox `webRequest.ResourceType` values that don't hold first meaningful content.
const IGNORED: &[&str] = &[
    "image",
    "imageset",
    "stylesheet",
    "font",
    "media",
    "csp_report",
    "ping",
    "beacon",
    "websocket",
];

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
    pub(crate) fn started(&mut self, id: &str, resource_type: &str, now: Instant) {
        if id.is_empty() || IGNORED.contains(&resource_type) {
            return;
        }
        self.inflight.insert(id.to_string(), now);
        self.last = now;
    }

    pub(crate) fn finished(&mut self, id: &str, now: Instant) -> bool {
        if self.inflight.remove(id).is_none() {
            return false;
        }
        self.last = now;
        true
    }

    pub(crate) fn committed(&mut self, now: Instant) {
        self.last = now;
    }

    pub(crate) fn status(&mut self, now: Instant, quiet: Duration) -> (NetQuiet, Instant) {
        self.inflight.retain(|_, started| now.saturating_duration_since(*started) < STALE * 30);
        let young: Vec<Instant> = self
            .inflight
            .values()
            .copied()
            .filter(|started| now.saturating_duration_since(*started) < STALE)
            .collect();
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