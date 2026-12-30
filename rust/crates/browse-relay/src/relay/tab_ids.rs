//! Bidirectional mapping between `(browser_key, local_tab_id)` pairs and relay-assigned tab ids.

use std::collections::{HashMap, HashSet};

use super::panes::PANE_TAB_BASE;
use super::{DIRECT_TAB_BASE, SYNTHETIC_TAB_BASE, TabTable};

/// Bidirectional `(browser_key, local_tab_id) <-> relay_tab_id` registry, including startup-seeded persistence
/// mappings and monotonically growing direct-driver tab ids.
pub struct TabIdMap {
    to_relay: HashMap<(String, i64), i64>,
    from_relay: HashMap<i64, (String, i64)>,
    /// Relay tab ids whose `from_relay`/`to_relay` entry was pre-seeded from `tabs.json` at startup.
    seeded_mappings: HashSet<i64>,
    next_tab_id: i64,
    next_direct_id: i64,
}

impl TabIdMap {
    pub fn new() -> Self {
        Self {
            to_relay: HashMap::new(),
            from_relay: HashMap::new(),
            seeded_mappings: HashSet::new(),
            next_tab_id: SYNTHETIC_TAB_BASE,
            next_direct_id: DIRECT_TAB_BASE + (browse_core::time::now_ms() / 1000) as i64 * 8,
        }
    }

    pub fn alloc_direct(&mut self, key: &str, live_tabs: &TabTable) -> i64 {
        let mut id = self.next_direct_id.max(DIRECT_TAB_BASE);
        while self.from_relay.contains_key(&id) || live_tabs.contains_key(&id) {
            id += 1;
        }
        assert!(id < PANE_TAB_BASE, "direct tab ids ran into the pane range");
        self.next_direct_id = id + 1;
        self.from_relay.insert(id, (key.to_string(), id));
        id
    }

    pub fn release_direct(&mut self, id: i64) {
        if id >= DIRECT_TAB_BASE {
            self.from_relay.remove(&id);
        }
    }

    pub fn relay_tab_id(&mut self, key: &str, tab: i64) -> i64 {
        if let Some(id) = self.to_relay.get(&(key.to_string(), tab)) {
            return *id;
        }
        // The direct and pane ranges are never an extension tab's.
        let id = if tab >= DIRECT_TAB_BASE || self.from_relay.contains_key(&tab) { self.alloc_synthetic() } else { tab };
        self.to_relay.insert((key.to_string(), tab), id);
        self.from_relay.insert(id, (key.to_string(), tab));
        id
    }

    /// A free id in the synthetic range, wrapping around at its end.
    fn alloc_synthetic(&mut self) -> i64 {
        // With no more ids taken than probes allowed, one of the probes finds a free id whenever any is left.
        let probes = (self.from_relay.len() as i64).saturating_add(1).min(DIRECT_TAB_BASE - SYNTHETIC_TAB_BASE);
        for _ in 0..probes {
            let id = in_synthetic_range(self.next_tab_id);
            self.next_tab_id = in_synthetic_range(id + 1);
            if !self.from_relay.contains_key(&id) {
                return id;
            }
        }
        panic!("no synthetic tab ids left");
    }

    pub fn owner_key(&self, tab: i64) -> Option<&str> {
        self.from_relay.get(&tab).map(|(key, _)| key.as_str())
    }

    pub fn local_tab_id(&self, tab: i64) -> Option<i64> {
        self.from_relay.get(&tab).map(|(_, local)| *local)
    }

    pub fn lookup(&self, tab: i64) -> Option<(&str, i64)> {
        self.from_relay.get(&tab).map(|(key, local)| (key.as_str(), *local))
    }

    pub fn seed(&mut self, relay_tab: i64, browser_key: &str, local: Option<i64>) {
        if relay_tab >= DIRECT_TAB_BASE {
            return;
        }
        if relay_tab >= self.next_tab_id {
            self.next_tab_id = in_synthetic_range(relay_tab + 1);
        }
        if let Some(local) = local {
            let pair = (browser_key.to_string(), local);
            if !self.from_relay.contains_key(&relay_tab) && !self.to_relay.contains_key(&pair) {
                self.to_relay.insert(pair.clone(), relay_tab);
                self.from_relay.insert(relay_tab, pair);
                self.seeded_mappings.insert(relay_tab);
            }
        }
    }

    pub fn release_seeded(&mut self, tab: i64, live: bool) {
        if self.seeded_mappings.remove(&tab)
            && !live
            && let Some(pair) = self.from_relay.remove(&tab)
        {
            self.to_relay.remove(&pair);
        }
    }

    pub fn drop_stale_seeded(&mut self, browser_key: &str, is_retained: impl Fn(i64) -> bool) {
        let stale: Vec<i64> = self
            .seeded_mappings
            .iter()
            .copied()
            .filter(|tab| !is_retained(*tab) && self.from_relay.get(tab).is_some_and(|(key, _)| key == browser_key))
            .collect();
        for tab in stale {
            self.release_seeded(tab, false);
        }
    }
}

/// `id`, or the start of the synthetic range when `id` is outside it.
fn in_synthetic_range(id: i64) -> i64 {
    if (SYNTHETIC_TAB_BASE..DIRECT_TAB_BASE).contains(&id) { id } else { SYNTHETIC_TAB_BASE }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_ids_wrap_around_inside_their_range() {
        let mut ids = TabIdMap::new();
        ids.seed(DIRECT_TAB_BASE - 1, "a", Some(1));
        assert_eq!(ids.relay_tab_id("b", 5), 5);
        assert_eq!(ids.relay_tab_id("c", 5), SYNTHETIC_TAB_BASE, "a collision wraps");
        assert_eq!(ids.relay_tab_id("c", DIRECT_TAB_BASE + 7), SYNTHETIC_TAB_BASE + 1);

        let mut ids = TabIdMap::new();
        ids.seed(SYNTHETIC_TAB_BASE, "a", Some(1));
        ids.seed(DIRECT_TAB_BASE - 2, "a", Some(2));
        assert_eq!(ids.relay_tab_id("b", i64::MAX), DIRECT_TAB_BASE - 1);
        assert_eq!(ids.relay_tab_id("b", 1_i64 << 40), SYNTHETIC_TAB_BASE + 1, "taken ids are skipped after wrapping");

        // An allocator left past the end starts over too.
        let mut ids = TabIdMap::new();
        ids.seed(DIRECT_TAB_BASE - 1, "a", None);
        assert_eq!(ids.relay_tab_id("a", PANE_TAB_BASE), SYNTHETIC_TAB_BASE);
        ids.next_tab_id = DIRECT_TAB_BASE;
        assert_eq!(ids.relay_tab_id("a", PANE_TAB_BASE + 1), SYNTHETIC_TAB_BASE + 1);
    }

    #[test]
    fn saved_mappings_in_the_direct_range_are_ignored() {
        let mut ids = TabIdMap::new();
        for saved in [DIRECT_TAB_BASE, DIRECT_TAB_BASE + 100, PANE_TAB_BASE, i64::MAX] {
            ids.seed(saved, "a", Some(9));
            assert_eq!(ids.owner_key(saved), None);
            assert!(ids.to_relay.is_empty());
        }
        assert_eq!(ids.next_tab_id, SYNTHETIC_TAB_BASE);
        assert_eq!(ids.relay_tab_id("a", 9), 9);
        ids.seed(DIRECT_TAB_BASE + 1, "a", Some(DIRECT_TAB_BASE + 1));
        assert_eq!(ids.relay_tab_id("a", DIRECT_TAB_BASE + 1), SYNTHETIC_TAB_BASE);
    }
}
