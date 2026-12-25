//! Link disconnect, reconnect inventory reconciliation, and detached-tab handoff for extension links.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use browse_core::WireError;
use serde_json::json;
use tokio::sync::oneshot;

use crate::link::{CloseCause, Link, RpcError};
use crate::protocol::CAPABILITY_TAB_RELEASE;
use crate::relay::{KnownOwner, Owner, Relay, State, Tab};
use crate::rlog;

use super::{Attach, PriorTab, remove_tab_locked};

/// How long a reconnecting browser's announced tabs may take before it counts as connected anyway.
const INVENTORY_GRACE: Duration = Duration::from_millis(1500);

pub(crate) type DetachedTab = (Tab, Option<oneshot::Sender<&'static str>>);

/// A pending reconnect or inventory attach was cancelled because its tab was closed or lost retained ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReconnectCancelled(pub i64);

impl std::fmt::Display for ReconnectCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tab {} was closed while reconnecting", self.0)
    }
}

impl std::error::Error for ReconnectCancelled {}

/// Why a reconnect or inventory tab must not be published under the publication lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublishBlock {
    Tombstoned,
    OwnershipLost { detach: bool },
}

impl PublishBlock {
    pub(super) fn apply(self, relay: &Relay, link: &Arc<Link>, tab: i64, local: i64) -> ReconnectCancelled {
        match self {
            Self::Tombstoned => {
                rlog!("extension.inventory.orphan", tabId = tab, reason = "closed while its browser was away");
                relay.ext_best_effort_on(link, tab, local, "tabs.remove", json!({}));
            }
            Self::OwnershipLost { detach: true } => {
                relay.ext_best_effort_on(link, tab, local, "debugger.detach", json!({}));
            }
            Self::OwnershipLost { detach: false } => {}
        }
        ReconnectCancelled(tab)
    }
}

/// True when a lost-tab reconnect no longer has retained ownership and is not waiting on a tombstone close.
pub(super) fn reconnect_gone(st: &State, link_key: &str, tab: i64, target_id: &str) -> bool {
    !st.tabs.reconnect_owner(link_key, target_id).is_some_and(|k| k.tab == tab)
        && !st.tabs.is_tombstoned(link_key, target_id)
}

/// Which reconnect/inventory ownership rule [`check_reconnect_publish`] enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconnectCheck {
    Inventory { reclaimed: bool },
    Reconnect,
}

/// Rechecks tombstones and retained ownership under the publication lock before publishing a tab.
pub(super) fn check_reconnect_publish(
    st: &State,
    link_key: &str,
    tab: i64,
    target_id: &str,
    check: Option<ReconnectCheck>,
    already_attached: bool,
) -> Option<PublishBlock> {
    let detach = || !already_attached && !st.tabs.contains_key(&tab);
    if st.tabs.is_tombstoned(link_key, target_id) {
        return Some(if check.is_some() { PublishBlock::Tombstoned } else { PublishBlock::OwnershipLost { detach: detach() } });
    }
    match check? {
        ReconnectCheck::Reconnect if !st.tabs.reconnect_owner(link_key, target_id).is_some_and(|k| k.tab == tab) => {
            Some(PublishBlock::OwnershipLost { detach: detach() })
        }
        ReconnectCheck::Inventory { reclaimed: true }
            if st.tabs.reconnect_owner(link_key, target_id).is_none() && st.tabs.restorable(link_key, target_id).is_none() =>
        {
            Some(PublishBlock::OwnershipLost { detach: detach() })
        }
        ReconnectCheck::Reconnect | ReconnectCheck::Inventory { .. } => None,
    }
}

/// Whether a reconnect or inventory setup error is transient so retained ownership should be kept.
pub(super) fn is_transient_reconnect_error(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<RpcError>() {
        Some(RpcError::NotConnected(_) | RpcError::Timeout { .. }) => true,
        Some(RpcError::Closed { cause, .. }) => *cause == CloseCause::Disconnected,
        Some(RpcError::Wire { kind, .. }) => matches!(
            kind,
            WireError::ProtectedUi { .. }
                | WireError::Detached { .. }
                | WireError::NotAttached
                | WireError::AlreadyAttached { .. }
                | WireError::ForeignDebugger
                | WireError::Timeout { .. }
                | WireError::Disconnected
                | WireError::Overloaded
        ),
        None => false,
    }
}

/// Removes `link` from `st.links`, snapshots non-closing tabs for reclaim, and detaches its tab state under the
/// same lock so replacement cannot expose stale tabs; returns `None` if already gone.
pub(crate) fn detach_link_locked(st: &mut crate::relay::State, link: &Arc<Link>) -> Option<Vec<DetachedTab>> {
    let before = st.links.len();
    st.links.retain(|l| !Arc::ptr_eq(l, link));
    if st.links.len() == before { return None; }
    st.last_disconnected.insert(link.key.clone(), Instant::now());
    let ids: Vec<i64> = st.tabs.values().filter(|t| t.link_key() == link.key && !t.is_direct()).map(Tab::id).collect();
    let why = lost_reason("extension-disconnected");
    Some(ids.into_iter().filter_map(|id| {
        let removed = st.tabs.detach_to_away(id, why)?;
        let done = removed.handoff.and_then(|mut handoff| handoff.done.take());
        Some((removed.tab, done))
    }).collect())
}

impl Relay {
    /// The extension re-announced an attached tab (after pairing): set it up, restoring who owned it.
    pub fn queue_inventory(self: &Arc<Self>, link: &Arc<Link>, tab: i64, agent: bool) {
        link.announced.lock().unwrap().insert(tab);
        if agent {
            link.announced_agent.lock().unwrap().insert(tab);
        }
        link.inventory_transient.lock().unwrap().remove(&tab);
        link.inventory_pending.lock().unwrap().insert(tab);
        let relay = self.clone();
        let owner = link.clone();
        let handle = tokio::spawn(async move {
            let link = owner;
            let attach = Attach::inventory(tab, agent);
            for attempt in 0..3 {
                match relay.setup_tab_on(&link, attach.clone()).await {
                    Ok(_) => break,
                    Err(error) if error.is::<ReconnectCancelled>() => {
                        link.announced.lock().unwrap().remove(&tab);
                        link.announced_agent.lock().unwrap().remove(&tab);
                        if link.is_ready() {
                            let mut st = relay.st();
                            if st.is_current_link(&link) && !st.tabs.contains_key(&tab) {
                                st.release_seeded_tab(tab);
                            }
                        }
                        break;
                    }
                    Err(error) if attempt == 2 || matches!(error.downcast_ref::<RpcError>(), Some(RpcError::Timeout { .. })) => {
                        rlog!("extension.inventory.failed", tabId = tab, error = error.to_string());
                        let transient = is_transient_reconnect_error(&error);
                        // Coordinate with `link_ready` under `st` so a transient failure before `mark_ready` is
                        // recorded in `inventory_transient` rather than losing its reconnect owner on reconciliation.
                        let detach_local = {
                            let mut st = relay.st();
                            link.inventory_pending.lock().unwrap().remove(&tab);
                            if !link.is_ready() {
                                if transient || !link.accepts_commands() {
                                    link.inventory_transient.lock().unwrap().insert(tab);
                                }
                                None
                            } else if st.is_current_link(&link) && !st.tabs.contains_key(&tab) {
                                if !transient && link.accepts_commands() {
                                    st.tabs.retain_reconnect(|_, known| !(known.browser == link.key && known.tab == tab));
                                }
                                let local = st.local_tab_for(&link, tab);
                                if !st.tabs.has_reconnect_owner(tab) {
                                    st.release_seeded_tab(tab);
                                }
                                local
                            } else {
                                None
                            }
                        };
                        if let Some(local) = detach_local {
                            relay.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({}));
                        }
                        break;
                    }
                    Err(_) => {
                        if !relay.st().is_current_link(&link) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                    }
                }
            }
            link.inventory_pending.lock().unwrap().remove(&tab);
            relay.browsers_changed();
        });
        link.inventory.lock().unwrap().push(handle);
    }

    /// The extension finished announcing its tabs: reconcile, then the browser counts as connected.
    pub async fn link_ready(self: &Arc<Self>, link: Arc<Link>) {
        // A tab that is slow to set up (a frozen page) finishes on its own: it doesn't hold the browser back.
        let handles: Vec<_> = std::mem::take(&mut *link.inventory.lock().unwrap());
        let deadline = tokio::time::Instant::now() + INVENTORY_GRACE;
        for handle in handles {
            let _ = tokio::time::timeout_at(deadline, handle).await;
        }
        let release_orphaned = link.supports(CAPABILITY_TAB_RELEASE);
        let (slow_tabs, failed, orphaned, detached, lost, own, has_update_notice) = {
            let mut st = self.st();
            if !st.is_current_link(&link) {
                return;
            }
            let still_pending: HashSet<i64> = link.inventory_pending.lock().unwrap().clone();
            let announced: HashSet<i64> = link.announced.lock().unwrap().clone();
            let agent: HashSet<i64> = std::mem::take(&mut *link.announced_agent.lock().unwrap());
            let transient_failed: HashSet<i64> = link.inventory_transient.lock().unwrap().clone();
            let slow_tabs: Vec<i64> = still_pending.iter().copied().collect();
            let failed: Vec<(i64, Option<i64>)> = announced
                .iter()
                .copied()
                .filter(|id| !st.tabs.contains_key(id) && !still_pending.contains(id))
                .map(|tab| (tab, st.local_tab_for(&link, tab)))
                .collect();
            let missing: Vec<i64> = st
                .tabs
                .values()
                .filter(|t| t.link_key() == link.key && !t.is_direct() && !announced.contains(&t.id()))
                .map(Tab::id)
                .collect();
            let orphaned: Vec<(i64, Option<i64>)> = st
                .tabs
                .values()
                .filter(|t| t.link_key() == link.key && !t.is_direct() && agent.contains(&t.id()) && t.owner == Owner::User)
                .map(|t| (t.id(), st.local_tab_for(&link, t.id())))
                .collect();
            let mut detached = Vec::new();
            for tab in missing {
                let (removed, done) = remove_tab_locked(&mut st, tab, "inventory-missing");
                detached.push((tab, "inventory-missing", removed, done));
            }
            let orphan_reason = if release_orphaned { "released" } else { "orphaned" };
            for &(tab, _) in &orphaned {
                let (removed, done) = remove_tab_locked(&mut st, tab, orphan_reason);
                detached.push((tab, orphan_reason, removed, done));
            }
            let own: Vec<i64> = st.tabs.values().filter(|t| t.link_key() == link.key && !t.is_direct()).map(Tab::id).collect();
            let already_ready = link.is_ready();
            let lost: Vec<(String, KnownOwner)> = st
                .tabs
                .reconnect_owners()
                .filter(|(_, known)| {
                    known.browser == link.key
                        && !announced.contains(&known.tab)
                        && st.owner_key(known.tab) == Some(link.key.as_str())
                })
                .map(|(target, known)| (target.to_string(), known.clone()))
                .collect();
            let keep_targets: HashSet<&str> = lost.iter().map(|(target, _)| target.as_str()).collect();
            if still_pending.is_empty() {
                st.tabs.clear_tombstones_for(&link.key);
            }
            // Keep lost, still-pending, and transiently failed entries until setup_tab_on publishes them or fails
            // definitively on this link, so a rapid replacement can still recover their ownership.
            st.tabs.retain_reconnect(|target, known| {
                known.browser != link.key
                    || keep_targets.contains(target)
                    || still_pending.contains(&known.tab)
                    || transient_failed.contains(&known.tab)
            });
            let mut keep_tabs = still_pending;
            keep_tabs.extend(lost.iter().map(|(_, known)| known.tab));
            keep_tabs.extend(transient_failed);
            // Registry tabs this browser didn't announce again are gone (the browser restarted since).
            st.drop_unrestored(&link.key, &keep_tabs);
            st.last_connected = Some(Instant::now());
            let has_update_notice = st.update_notice.is_some();
            link.mark_ready();
            let lost = if already_ready { Vec::new() } else { lost };
            (slow_tabs, failed, orphaned, detached, lost, own, has_update_notice)
        };
        if !slow_tabs.is_empty() {
            rlog!("extension.inventory.slow", tabs = slow_tabs.iter().map(i64::to_string).collect::<Vec<_>>().join(","));
        }
        for (tab, reason, removed, handoff_done) in detached {
            if let Some(done) = handoff_done { let _ = done.send("closed"); }
            if let Some(removed) = removed {
                rlog!("target.detached", tabId = tab, reason = reason, owner = removed.owner.name());
            }
        }
        for (tab, local) in failed {
            rlog!("extension.inventory.dropped", tabId = tab);
            if let Some(local) = local {
                self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({}));
            }
        }
        for (tab, local) in orphaned {
            if release_orphaned {
                rlog!("extension.inventory.released", tabId = tab, reason = "agent tab browse has no record of");
                if let Some(local) = local {
                    self.ext_best_effort_on(&link, tab, local, "debugger.detach", json!({ "release": true }));
                    self.ext_best_effort_on(&link, tab, local, "pageStatus.clear", json!({}));
                    self.ext_best_effort_on(&link, tab, local, "action.setAttached", json!({ "attached": false }));
                }
            } else if let Some(local) = local {
                self.ext_best_effort_on(&link, tab, local, "tabs.remove", json!({}));
            }
        }
        // Tabs the browser didn't announce again (its debugger went with the connection): attach them again, as
        // they were.
        for (target, known) in lost {
            let relay = self.clone();
            let link = link.clone();
            tokio::spawn(async move {
                let tab = known.tab;
                // This is the tab as it was, not a new one: a keepOpen warning already reached the agent.
                let attach = Attach::reconnect(tab, PriorTab::from_known(known), target.clone());
                match relay.setup_tab_on(&link, attach).await {
                    // setup_tab_on removes target from reconnect_owners under its publish lock.
                    Ok(_) => rlog!("extension.reconnect.reattached", tabId = tab),
                    Err(error) => {
                        let dropped = !is_transient_reconnect_error(&error) && {
                            let mut st = relay.st();
                            st.is_current_link(&link)
                                && link.accepts_commands()
                                && st.tabs.reconnect_owner(&link.key, &target).is_some_and(|k| k.tab == tab)
                                && st.tabs.remove_reconnect(&link.key, &target).is_some()
                        };
                        if dropped {
                            relay.schedule_persist();
                        }
                        rlog!("extension.reconnect.lost", tabId = tab, target = target, error = error.to_string());
                    }
                }
            });
        }
        self.send_relay_settings(Some(&link));
        if self.st().is_current_link(&link) {
            if has_update_notice {
                self.send_update_notice(&link);
            }
            for tab in own {
                self.refresh_presentation(tab, true);
            }
        }
        self.schedule_persist();
        rlog!("browsers", connected = self.st().links.iter().map(|l| l.id.clone()).collect::<Vec<_>>().join(", "));
        self.browsers_changed();
    }

    /// A browser's socket closed: its tabs go, remembering who owned them so a reconnect gives them back.
    pub fn link_closed(self: &Arc<Self>, link: &Arc<Link>, reason: &str) {
        link.disconnected(reason);
        let Some(detached) = detach_link_locked(&mut self.st(), link) else { return };
        self.finish_link_closed(link, detached, reason);
    }

    pub(crate) fn finish_link_closed(self: &Arc<Self>, link: &Arc<Link>, detached: Vec<DetachedTab>, reason: &str) {
        let had_tabs = !detached.is_empty();
        for (removed, handoff_done) in detached {
            if let Some(done) = handoff_done { let _ = done.send("closed"); }
            rlog!("target.detached", tabId = removed.id(), reason = "extension-disconnected", owner = removed.owner.name());
        }
        if had_tabs { self.schedule_persist(); }
        rlog!("extension.close", browser = link.id.clone(), reason = reason);
        self.browsers_changed();
    }
}

pub(super) fn lost_reason(reason: &str) -> &'static str {
    match reason {
        "tab-closed" => "the tab was closed in the browser",
        "target-closed" => "it was closed with the tabs tool",
        "released" => "it was given back to the user",
        "attach-failed" => "browse couldn't attach to it",
        "closed-while-away" | "orphaned" => "it was closed while its browser was away",
        "inventory-missing" => "its browser no longer has it",
        "released-by-user" => "the user dismissed the browser's debugging bar",
        "taken-back-by-user" => "the user took it back with the browse toolbar button",
        "target-missing" => "Chrome no longer has it",
        "debugger-detached" => "Chrome detached browse from it",
        "idle" => "it was idle, so browse closed it",
        "browser-disconnected" => "its browser disconnected",
        "driver-disconnected" => "its browser was disconnected from browse",
        _ => "browse lost it",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{ErrorOrigin, LinkInfo, Timeouts};
    use crate::paths::Paths;
    use crate::relay::RelayConfig;
    use browse_core::ws::{OUTBOUND_CAPACITY, WRITE_TIMEOUT, WsActor, WsEvents};
    use browse_core::{TabOptions, TabState};
    use futures_util::StreamExt as _;
    use serde_json::Value;
    use tokio::io::DuplexStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::Role;

    fn test_relay(label: &str) -> (Arc<Relay>, Paths) {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-{label}-{}", browse_core::rand::random_hex(6))));
        let relay = Relay::new(RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();
        (relay, paths)
    }

    async fn attach_link(
        relay: &Arc<Relay>,
        duplex_bytes: usize,
        write_timeout: Duration,
        timeouts: Timeouts,
    ) -> (Arc<Link>, WsEvents, WebSocketStream<DuplexStream>) {
        let (server, client) = tokio::io::duplex(duplex_bytes);
        let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let client_ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let (ws, events) = WsActor::spawn(server_ws, write_timeout);
        let link = Arc::new(Link::new(
            LinkInfo {
                key: "key-1".into(),
                id: "chrome".into(),
                name: "Chrome".into(),
                generation: 1,
                version: None,
                build: None,
                origin: None,
                protocol: crate::protocol::compatibility(Some(&json!(crate::protocol::EXTENSION_PROTOCOL_VERSION))),
                capabilities: HashSet::new(),
                local: true,
            },
            ws,
            timeouts,
        ));
        relay.st().links.push(link.clone());
        (link, events, client_ws)
    }

    fn known_owner(tab: i64) -> KnownOwner {
        KnownOwner {
            tab,
            owner: Owner::Relay,
            browser: "key-1".into(),
            options: TabOptions::default(),
            opener: None,
            state: Arc::new(TabState::default()),
            created_at: String::new(),
            chosen: None,
        }
    }

    #[test]
    fn classifies_transient_vs_definitive_reconnect_errors() {
        let transient = [
            anyhow::Error::from(RpcError::Timeout { message: "timed out".into(), ms: None }),
            anyhow::Error::from(RpcError::NotConnected(crate::protocol::NOT_CONNECTED.into())),
            anyhow::Error::from(RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay }),
            anyhow::Error::from(RpcError::Closed { message: "Extension disconnected".into(), cause: CloseCause::Disconnected, interrupted: true }),
            anyhow::Error::from(RpcError::protected_ui("blocked".into(), false)),
            anyhow::Error::from(RpcError::protected_ui("blocked".into(), true)),
            anyhow::Error::from(RpcError::from_wire("Cannot access a chrome-extension:// URL of different extension", None)),
            anyhow::Error::from(RpcError::from_wire("Detached while handling command", None)),
            anyhow::Error::from(RpcError::from_wire("Debugger is not attached to the tab with id: 41.", None)),
            anyhow::Error::from(RpcError::from_wire("Another debugger is already attached", None)),
            anyhow::Error::from(RpcError::from_wire("Page.enable was cut off when another extension's UI took the debugger; browse is attached again", None)),
        ];
        for err in &transient {
            assert!(is_transient_reconnect_error(err), "expected transient: {err}");
        }

        let definitive = [
            anyhow::Error::from(RpcError::Closed { message: "Target closed: tab 1 no longer exists".into(), cause: CloseCause::TargetClosed, interrupted: true }),
            anyhow::Error::from(RpcError::Closed { message: "Target crashed: tab 1".into(), cause: CloseCause::TargetCrashed, interrupted: true }),
            anyhow::Error::from(RpcError::unattachable("stuck on error page".into(), false)),
            anyhow::Error::from(RpcError::from_wire("Cannot attach to this target", None)),
            anyhow::Error::from(RpcError::from_wire("No tab with given id 1", None)),
            anyhow::Error::from(RpcError::from_wire("Cannot access a chrome:// URL", None)),
            anyhow::Error::from(RpcError::from_wire("Node is not attached to a document", None)),
            anyhow::anyhow!("Tab 1 shows another page now"),
            anyhow::Error::from(ReconnectCancelled(1)),
        ];
        for err in &definitive {
            assert!(!is_transient_reconnect_error(err), "expected definitive: {err}");
        }
    }

    #[tokio::test]
    async fn lost_tab_keeps_ownership_on_queue_saturation_and_timeout() {
        // 1. Outbound queue saturation (SendError::Full) on a live, current link.
        let (relay, paths) = test_relay("reconnect-full");
        let (link, _events, _peer) = attach_link(&relay, 64, Duration::from_secs(10), relay.timeouts.clone()).await;
        let filler = json!({ "pad": "x".repeat(256) });
        link.send_raw(&filler);
        tokio::time::sleep(Duration::from_millis(10)).await;
        for _ in 0..=OUTBOUND_CAPACITY {
            link.send_raw(&filler);
        }
        let full_err = Err(RpcError::Wire { message: "browse extension send queue is full".into(), kind: WireError::Overloaded, origin: ErrorOrigin::Relay });
        assert_eq!(link.call("tabs.get", json!({}), None).await, full_err);

        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 40), 40);
            assert!(st.tabs.insert_reconnect("T-full".into(), known_owner(40)));
        }
        relay.link_ready(link.clone()).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(link.call("tabs.get", json!({}), None).await, full_err);
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-full").map(|k| k.tab), Some(40));
            assert!(!st.tabs.contains_key(&40));
        }
        let _ = std::fs::remove_dir_all(&paths.data);

        // 2. Timeout on Emulation.setFocusEmulationEnabled stays typed as RpcError::Timeout and keeps ownership.
        let (relay, paths) = test_relay("reconnect-timeout");
        let mut timeouts = relay.timeouts.clone();
        timeouts.debugger = Duration::from_millis(150);
        timeouts.liveness = Duration::from_secs(10);
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, timeouts).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 41), 41);
            assert!(st.tabs.insert_reconnect("T-timeout".into(), known_owner(41)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut saw_focus = false;
        loop {
            assert!(tokio::time::Instant::now() < deadline, "expected focus-emulation timeout ping");
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            match next.expect("peer open").expect("ws frame") {
                Message::Ping(_) if saw_focus => break,
                Message::Text(text) => {
                    let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
                    let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
                    let is_focus = msg.get("method").and_then(Value::as_str) == Some("debugger.sendCommand")
                        && msg.pointer("/params/method").and_then(Value::as_str) == Some("Emulation.setFocusEmulationEnabled");
                    if is_focus {
                        saw_focus = true;
                        continue;
                    }
                    link.handle_response(&json!({ "id": id, "result": {} }));
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-timeout").map(|k| k.tab), Some(41));
            assert!(!st.tabs.contains_key(&41));
        }
        let _ = std::fs::remove_dir_all(&paths.data);

        // 3. Mid-setup "Debugger is not attached to the tab" keeps ownership while a missing tab drops it.
        let (relay, paths) = test_relay("reconnect-not-attached");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 43), 43);
            assert_eq!(st.relay_tab_id("key-1", 44), 44);
            assert!(st.tabs.insert_reconnect("T-detached".into(), known_owner(43)));
            assert!(st.tabs.insert_reconnect("T-missing".into(), known_owner(44)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut replied_detached = false;
        let mut missing_id = None;
        loop {
            if replied_detached && relay.st().tabs.reconnect_owner("key-1", "T-missing").is_none() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "expected tabs 43 and 44 to settle");
            if replied_detached && let Some(id) = missing_id.take() {
                link.handle_response(&json!({ "id": id, "error": "No tab with given id 44." }));
                tokio::task::yield_now().await;
                continue;
            }
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            let is_page_enable = msg.get("method").and_then(Value::as_str) == Some("debugger.sendCommand")
                && msg.pointer("/params/method").and_then(Value::as_str) == Some("Page.enable");
            if tab_id == Some(44) {
                missing_id = Some(id);
            } else if tab_id == Some(43) && is_page_enable {
                link.handle_response(&json!({ "id": id, "error": "Debugger is not attached to the tab with id: 43." }));
                replied_detached = true;
            } else {
                link.handle_response(&json!({ "id": id, "result": {} }));
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link) && link.accepts_commands());
            assert_eq!(st.tabs.reconnect_owner("key-1", "T-detached").map(|k| k.tab), Some(43));
            assert!(st.tabs.reconnect_owner("key-1", "T-missing").is_none());
            assert!(!st.tabs.contains_key(&43));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn lost_tab_tombstoned_mid_flight_is_not_published_and_is_removed() {
        let (relay, paths) = test_relay("reconnect-tombstone");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 42), 42);
            assert!(st.tabs.insert_reconnect("T-tomb".into(), known_owner(42)));
        }
        relay.link_ready(link.clone()).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_remove = false;
        while tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let method = msg.get("method").and_then(Value::as_str);
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            if method == Some("tabs.remove") && tab_id == Some(42) {
                saw_remove = true;
                break;
            }
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            if method == Some("debugger.attach") && tab_id == Some(42) {
                let mut st = relay.st();
                assert!(st.tabs.tombstone("key-1", "T-tomb"));
            }
            let is_target_info = method == Some("debugger.sendCommand")
                && msg.pointer("/params/method").and_then(Value::as_str) == Some("Target.getTargetInfo");
            let result = if is_target_info {
                json!({ "targetInfo": { "targetId": "T-tomb", "type": "page", "url": "about:blank", "title": "" } })
            } else {
                json!({})
            };
            link.handle_response(&json!({ "id": id, "result": result }));
        }
        assert!(saw_remove, "expected tabs.remove for tombstoned tab 42");
        tokio::task::yield_now().await;
        {
            let st = relay.st();
            assert!(!st.tabs.contains_key(&42));
            assert!(!st.tabs.has_any_reconnect());
            assert!(st.tabs.is_tombstoned("key-1", "T-tomb"));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn transient_inventory_failure_before_ready_keeps_reconnect_owner() {
        let (relay, paths) = test_relay("inventory-transient-pre-ready");
        let (link, _events, mut peer) = attach_link(&relay, 4096, WRITE_TIMEOUT, relay.timeouts.clone()).await;
        {
            let mut st = relay.st();
            assert_eq!(st.relay_tab_id("key-1", 43), 43);
            assert_eq!(st.relay_tab_id("key-1", 44), 44);
            assert!(st.tabs.insert_reconnect("T-trans".into(), known_owner(43)));
            assert!(st.tabs.insert_reconnect("T-def".into(), known_owner(44)));
        }
        relay.queue_inventory(&link, 43, true);
        relay.queue_inventory(&link, 44, true);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while link.inventory_pending() && tokio::time::Instant::now() < deadline {
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer.next()).await else { continue };
            let Message::Text(text) = next.expect("peer open").expect("ws frame") else { continue };
            let msg: Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(Value::as_u64) else { continue };
            let tab_id = msg.pointer("/params/tabId").and_then(Value::as_i64);
            let error = match tab_id {
                Some(43) => "Another debugger is already attached",
                Some(44) => "No tab with given id 44",
                _ => continue,
            };
            link.handle_response(&json!({ "id": id, "error": error }));
        }
        assert!(!link.inventory_pending(), "both inventory tasks should finish before link_ready");
        assert!(!link.is_ready());

        relay.link_ready(link.clone()).await;
        {
            let st = relay.st();
            assert!(st.tabs.reconnect_owner("key-1", "T-trans").is_some(), "transient failure must retain reconnect owner");
            assert!(st.tabs.reconnect_owner("key-1", "T-def").is_none(), "definitive failure must drop reconnect owner");
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }
}
