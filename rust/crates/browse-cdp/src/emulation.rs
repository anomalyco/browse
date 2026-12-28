//! Emulation overrides that Chrome keeps per target. A cross-site iframe runs as its own target with its own session,
//! so an override sent to the tab alone never reaches it: the tab's user agent, touch, geolocation and offline
//! overrides are sent to every attached child session too, and to each child that attaches later.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use browse_core::Emulation;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use crate::Shared;
use crate::file_chooser::file_chooser_session_gone;
use crate::network::enable_params;
use crate::wire::{Cdp, CdpError};

const RESUME_BACKOFF_MS: [u64; 3] = [50, 150, 400];

/// Last known state of one override on a child session. Marked `Unknown` before awaiting a send so a failed or
/// cancelled RPC is always reconciled on the next sync, even for an identical value or a reset to the default.
enum Slot<T> {
    Known(T),
    Unknown,
}

impl<T: Default> Default for Slot<T> {
    fn default() -> Self {
        Self::Known(T::default())
    }
}

impl<T: PartialEq> Slot<T> {
    fn matches(&self, desired: &T) -> bool {
        matches!(self, Self::Known(current) if current == desired)
    }
}

#[derive(Default)]
struct SessionSync {
    user_agent: Slot<Option<Value>>,
    geolocation: Slot<Option<Value>>,
    touch: Slot<Option<Value>>,
    offline: Slot<bool>,
}

/// The overrides currently in force on the tab that child targets need too.
#[derive(Default, Clone)]
struct Overrides {
    user_agent: Option<Value>,
    geolocation: Option<Value>,
    touch: Option<Value>,
    offline: bool,
}

/// Desired child emulation overrides plus per-session sync locks so a slow iframe never stalls its siblings.
#[derive(Default)]
pub(crate) struct ChildEmulation {
    desired: Overrides,
    sessions: HashMap<String, Arc<AsyncMutex<SessionSync>>>,
}

fn network_conditions(offline: bool) -> Value {
    json!({ "offline": offline, "latency": 0, "downloadThroughput": -1, "uploadThroughput": -1 })
}

fn auto_attach_params(wait_for_debugger: bool) -> Value {
    json!({ "autoAttach": true, "waitForDebuggerOnStart": wait_for_debugger, "flatten": true })
}

fn session_gone(error: &CdpError) -> bool {
    const GONE: &[&str] = &["Session with given id not found", "Debugger is not attached", "Inspected target navigated or closed"];
    file_chooser_session_gone(error)
        || matches!(error, CdpError::Unattachable(_))
        || matches!(error, CdpError::Protocol(m) if GONE.iter().any(|needle| m.contains(needle)))
}

async fn send_slot(
    cdp: &dyn Cdp,
    session: &str,
    slot: &mut Slot<Option<Value>>,
    desired: &Option<Value>,
    (method, params): (&'static str, Value),
) -> Result<(), CdpError> {
    *slot = Slot::Unknown;
    cdp.send(method, params, Some(session)).await?;
    *slot = Slot::Known(desired.clone());
    Ok(())
}

impl ChildEmulation {
    /// Whether any override is in force, so new child targets should wait for them before running.
    pub(crate) fn active(&self) -> bool {
        let d = &self.desired;
        d.user_agent.is_some() || d.geolocation.is_some() || d.touch.is_some() || d.offline
    }

    /// Records `change`, returning `true` when it applies to child target sessions.
    pub(crate) fn record(&mut self, change: &Emulation) -> bool {
        match change {
            Emulation::Viewport(_) | Emulation::Media(_) => return false,
            Emulation::UserAgent(agent) => {
                let set = agent.as_deref().is_some_and(|a| !a.trim().is_empty());
                self.desired.user_agent = set.then(|| crate::ua::user_agent_override_params(agent.as_deref()));
            }
            Emulation::Geolocation(geo) => {
                self.desired.geolocation =
                    geo.as_ref().map(|g| json!({ "latitude": g.latitude, "longitude": g.longitude, "accuracy": g.accuracy }));
            }
            Emulation::Touch(max_points) => {
                self.desired.touch = max_points.map(|n| json!({ "enabled": true, "maxTouchPoints": n }));
            }
            Emulation::Offline(offline) => self.desired.offline = *offline,
        }
        true
    }

    pub(crate) fn remove_session(&mut self, session: &str) {
        self.sessions.remove(session);
    }

    fn session_lock(&mut self, session: &str) -> Arc<AsyncMutex<SessionSync>> {
        self.sessions.entry(session.to_string()).or_default().clone()
    }

    fn is_current(&self, session: &str, lock: &Arc<AsyncMutex<SessionSync>>) -> bool {
        self.sessions.get(session).is_some_and(|current| Arc::ptr_eq(current, lock))
    }
}

impl Shared {
    /// Brings every attached child session in line with an emulation change the tab just took, and makes children
    /// that attach later start paused while any override is in force.
    pub(crate) async fn emulate_children(self: &Arc<Self>, change: &Emulation) {
        let (sessions, toggled) = {
            let mut st = self.state.lock().unwrap();
            if !st.emulation.record(change) {
                return;
            }
            let active = st.emulation.active();
            let mut guard = self.network_domain.lock().unwrap();
            let toggled = guard.emulating != active && !guard.capture;
            guard.emulating = active;
            (st.sessions.keys().cloned().collect::<Vec<_>>(), toggled)
        };
        if toggled {
            let wait = self.wait_for_debugger_on_start();
            let _ = self.cdp.send("Target.setAutoAttach", auto_attach_params(wait), None).await;
        }
        let mut tasks = JoinSet::new();
        for session in sessions {
            let shared = Arc::clone(self);
            tasks.spawn(async move {
                if toggled {
                    let wait = shared.wait_for_debugger_on_start();
                    let _ = shared.cdp.send("Target.setAutoAttach", auto_attach_params(wait), Some(&session)).await;
                }
                shared.sync_child_emulation(&session).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    /// Converges one child session to the latest desired emulation overrides under that session's own lock.
    pub(crate) async fn sync_child_emulation(&self, session: &str) {
        let lock = {
            let mut st = self.state.lock().unwrap();
            if st.closed || !st.sessions.contains_key(session) {
                return;
            }
            st.emulation.session_lock(session)
        };
        let mut sync = lock.lock().await;
        let mut failed = 0u8;
        loop {
            let desired = {
                let st = self.state.lock().unwrap();
                if st.closed || !st.emulation.is_current(session, &lock) {
                    return;
                }
                st.emulation.desired.clone()
            };
            let (bit, res) = if failed & 1 == 0 && !sync.user_agent.matches(&desired.user_agent) {
                let params = desired.user_agent.clone().unwrap_or_else(|| crate::ua::user_agent_override_params(None));
                (1, send_slot(self.cdp.as_ref(), session, &mut sync.user_agent, &desired.user_agent, ("Emulation.setUserAgentOverride", params)).await)
            } else if failed & 2 == 0 && !sync.geolocation.matches(&desired.geolocation) {
                let cmd = match &desired.geolocation {
                    Some(params) => ("Emulation.setGeolocationOverride", params.clone()),
                    None => ("Emulation.clearGeolocationOverride", json!({})),
                };
                (2, send_slot(self.cdp.as_ref(), session, &mut sync.geolocation, &desired.geolocation, cmd).await)
            } else if failed & 4 == 0 && !sync.touch.matches(&desired.touch) {
                let params = desired.touch.clone().unwrap_or_else(|| json!({ "enabled": false, "maxTouchPoints": 1 }));
                (4, send_slot(self.cdp.as_ref(), session, &mut sync.touch, &desired.touch, ("Emulation.setTouchEmulationEnabled", params)).await)
            } else if failed & 8 == 0 && !sync.offline.matches(&desired.offline) {
                (8, self.sync_child_offline(session, &mut sync.offline, desired.offline).await)
            } else {
                return;
            };
            if let Err(err) = res {
                if session_gone(&err) {
                    return;
                }
                failed |= bit;
            }
        }
    }

    async fn sync_child_offline(&self, session: &str, slot: &mut Slot<bool>, offline: bool) -> Result<(), CdpError> {
        *slot = Slot::Unknown;
        if offline {
            let enable = self.cdp.send("Network.enable", enable_params(), Some(session)).await;
            if enable.as_ref().is_err_and(session_gone) {
                return enable.map(|_| ());
            }
            self.cdp.send("Network.emulateNetworkConditions", network_conditions(true), Some(session)).await?;
            enable?;
        } else {
            let reset = self.cdp.send("Network.emulateNetworkConditions", network_conditions(false), Some(session)).await;
            if reset.as_ref().is_err_and(session_gone) {
                return reset.map(|_| ());
            }
            let disable = !self.network_domain.lock().unwrap().capture;
            if disable {
                self.cdp.send("Network.disable", json!({}), Some(session)).await?;
            }
            reset?;
        }
        *slot = Slot::Known(offline);
        Ok(())
    }

    /// Resumes a paused child target, retrying transient failures so a hiccup never leaves it frozen.
    pub(crate) async fn resume_if_waiting(&self, session: &str, tracked: bool) {
        let generation = self.state.lock().unwrap().reattach_generation;
        let alive = || {
            let st = self.state.lock().unwrap();
            !st.closed && st.reattach_generation == generation && (!tracked || st.sessions.contains_key(session))
        };
        for attempt in 0..=RESUME_BACKOFF_MS.len() {
            if !alive() {
                return;
            }
            match self.cdp.send("Runtime.runIfWaitingForDebugger", json!({}), Some(session)).await {
                Ok(_) => return,
                Err(err) if session_gone(&err) => return,
                Err(_) => {
                    let Some(&delay_ms) = RESUME_BACKOFF_MS.get(attempt) else { return };
                    if !alive() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use browse_core::{FrameId, TabDriver};
    use tokio::sync::{Notify, broadcast};

    use super::*;
    use crate::{CdpEvent, CdpTabDriver};

    type Gate = (Arc<Notify>, Arc<Notify>);
    type CallKey = (String, String);
    type ReplyQueue = VecDeque<Result<Value, CdpError>>;

    struct FakeCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Option<String>, Value)>>,
        gates: Mutex<HashMap<CallKey, VecDeque<Gate>>>,
        replies: Mutex<HashMap<CallKey, ReplyQueue>>,
    }

    impl FakeCdp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(64).0,
                sent: Mutex::new(Vec::new()),
                gates: Mutex::new(HashMap::new()),
                replies: Mutex::new(HashMap::new()),
            })
        }

        fn gate(&self, session: &str, method: &str) -> Gate {
            let gate = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            self.gates.lock().unwrap().entry((session.into(), method.into())).or_default().push_back(gate.clone());
            gate
        }

        fn reply(&self, session: &str, method: &str, result: Result<Value, CdpError>) {
            self.replies.lock().unwrap().entry((session.into(), method.into())).or_default().push_back(result);
        }

        fn attach(&self, session: &str, kind: &str, waiting: bool) {
            let _ = self.events.send(CdpEvent {
                method: "Target.attachedToTarget".into(),
                params: json!({
                    "sessionId": session,
                    "targetInfo": { "type": kind, "targetId": format!("frame-{session}") },
                    "waitingForDebugger": waiting,
                }),
                session_id: None,
            });
        }

        fn detach(&self, session: &str) {
            let _ = self.events.send(CdpEvent {
                method: "Target.detachedFromTarget".into(),
                params: json!({ "sessionId": session }),
                session_id: None,
            });
        }

        fn count(&self, session: &str, method: &str) -> usize {
            self.sent.lock().unwrap().iter().filter(|(m, s, _)| s.as_deref() == Some(session) && m == method).count()
        }

        fn user_agents(&self, session: &str) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, s, _)| s.as_deref() == Some(session) && m == "Emulation.setUserAgentOverride")
                .map(|(_, _, p)| p["userAgent"].as_str().unwrap_or_default().to_string())
                .collect()
        }
    }

    #[async_trait]
    impl Cdp for FakeCdp {
        async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), session.map(str::to_string), params));
            let Some(session) = session else { return Ok(json!({})) };
            let key = (session.to_string(), method.to_string());
            let gate = self.gates.lock().unwrap().get_mut(&key).and_then(VecDeque::pop_front);
            if let Some((entered, release)) = gate {
                entered.notify_one();
                release.notified().await;
            }
            let reply = self.replies.lock().unwrap().get_mut(&key).and_then(VecDeque::pop_front);
            reply.unwrap_or_else(|| Ok(json!({})))
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for condition");
    }

    #[tokio::test]
    async fn a_new_child_gets_only_the_overrides_in_force_and_offline_respects_capture() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::UserAgent(Some("TestAgent/1.0".into()))).await.unwrap();
        driver.emulate(Emulation::Touch(Some(5))).await.unwrap();
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.user_agents("s1"), ["TestAgent/1.0"]);
        assert_eq!(cdp.count("s1", "Emulation.setTouchEmulationEnabled"), 1);
        assert_eq!(cdp.count("s1", "Emulation.setGeolocationOverride"), 0);
        assert_eq!(cdp.count("s1", "Emulation.clearGeolocationOverride"), 0);
        assert_eq!(cdp.count("s1", "Network.enable"), 1);
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 1);

        driver.shared.network_domain.lock().unwrap().capture = true;
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);
        assert_eq!(cdp.count("s1", "Network.disable"), 0);

        driver.shared.network_domain.lock().unwrap().capture = false;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.disable"), 1);
    }

    #[tokio::test]
    async fn hung_child_does_not_block_sibling_attach_and_resume() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach("a", "iframe", false);
        until(|| cdp.count("a", "Target.setAutoAttach") == 1).await;

        let (entered_a, release_a) = cdp.gate("a", "Emulation.setUserAgentOverride");
        let emulate_task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await }
        });
        entered_a.notified().await;

        // While OOPIF A is stalled inside setUserAgentOverride, OOPIF B attaches, receives the override, and resumes.
        cdp.attach("b", "iframe", true);
        until(|| cdp.count("b", "Runtime.runIfWaitingForDebugger") == 1).await;
        assert_eq!(cdp.user_agents("b"), ["Agent/1"]);

        release_a.notify_one();
        emulate_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn resume_retries_transient_errors_and_stops_when_session_is_gone() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());

        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Protocol("Internal error".into())));
        cdp.attach("s1", "iframe", true);
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 3).await;

        // Non-iframe paused targets are not in `st.sessions`, so they must still resume and retry.
        cdp.reply("w1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.attach("w1", "worker", true);
        until(|| cdp.count("w1", "Runtime.runIfWaitingForDebugger") == 2).await;

        // Missing or detached session errors stop immediately without retrying.
        cdp.reply("missing", "Runtime.runIfWaitingForDebugger", Err(CdpError::Protocol("No session with given id".into())));
        driver.shared.resume_if_waiting("missing", false).await;
        assert_eq!(cdp.count("missing", "Runtime.runIfWaitingForDebugger"), 1);

        cdp.reply("detached", "Runtime.runIfWaitingForDebugger", Err(CdpError::Detached("Target closed".into())));
        driver.shared.resume_if_waiting("detached", false).await;
        assert_eq!(cdp.count("detached", "Runtime.runIfWaitingForDebugger"), 1);

        // A tracked iframe detached before a retry stops retrying and prunes its per-session sync entry.
        let (entered, release) = cdp.gate("s2", "Runtime.runIfWaitingForDebugger");
        cdp.reply("s2", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));
        cdp.attach("s2", "iframe", true);
        entered.notified().await;
        cdp.detach("s2");
        until(|| !driver.shared.state.lock().unwrap().sessions.contains_key("s2")).await;
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(cdp.count("s2", "Runtime.runIfWaitingForDebugger"), 1);
        assert!(!driver.shared.state.lock().unwrap().emulation.sessions.contains_key("s2"));
    }

    #[tokio::test]
    async fn concurrent_emulate_during_attach_converges_to_latest_override() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();

        let (entered, release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        cdp.attach("s1", "iframe", true);
        entered.notified().await;

        let update = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/2".into()))).await }
        });
        until(|| {
            driver.shared.state.lock().unwrap().emulation.desired.user_agent.as_ref().and_then(|v| v["userAgent"].as_str())
                == Some("Agent/2")
        })
        .await;

        release.notify_one();
        update.await.unwrap().unwrap();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 1).await;
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/2"]);
    }

    #[tokio::test]
    async fn failed_or_cancelled_user_agent_send_is_reconciled_on_retry_and_reset() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;

        // Failed send, then identical retry.
        cdp.reply("s1", "Emulation.setUserAgentOverride", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        driver.emulate(Emulation::UserAgent(Some("Agent/1".into()))).await.unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1"]);

        // Failed send, then reset to None.
        cdp.reply("s1", "Emulation.setUserAgentOverride", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::UserAgent(Some("Agent/2".into()))).await.unwrap();
        driver.emulate(Emulation::UserAgent(None)).await.unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", ""]);

        // Cancelled send from Known(None), then reset to None still clears the unknown remote state.
        let (entered, _release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/3".into()))).await }
        });
        entered.notified().await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), driver.emulate(Emulation::UserAgent(None))).await.unwrap().unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", "", "Agent/3", ""]);

        // Cancelled send, then identical retry resends the value.
        let (entered, _release) = cdp.gate("s1", "Emulation.setUserAgentOverride");
        let task = tokio::spawn({
            let driver = driver.clone();
            async move { driver.emulate(Emulation::UserAgent(Some("Agent/4".into()))).await }
        });
        entered.notified().await;
        task.abort();
        let _ = task.await;
        tokio::time::timeout(Duration::from_secs(2), driver.emulate(Emulation::UserAgent(Some("Agent/4".into()))))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cdp.user_agents("s1"), ["Agent/1", "Agent/1", "Agent/2", "", "Agent/3", "", "Agent/4", "Agent/4"]);
    }

    #[tokio::test]
    async fn pre_resume_frame_tree_merges_before_resume_and_does_not_overwrite_navigation() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        let id = FrameId::from("frame-s1");

        cdp.reply(
            "s1",
            "Page.getFrameTree",
            Ok(json!({ "frameTree": { "frame": { "id": "frame-s1", "loaderId": "L1", "url": "https://a.test/initial" } } })),
        );
        let (entered, release) = cdp.gate("s1", "Runtime.runIfWaitingForDebugger");
        cdp.reply("s1", "Runtime.runIfWaitingForDebugger", Err(CdpError::Timeout(10)));

        cdp.attach("s1", "iframe", true);
        entered.notified().await;
        assert_eq!(driver.shared.state.lock().unwrap().frames.get(&id).map(|e| e.frame.url.clone()).as_deref(), Some("https://a.test/initial"));

        let _ = cdp.events.send(CdpEvent {
            method: "Page.frameNavigated".into(),
            params: json!({ "frame": { "id": "frame-s1", "loaderId": "L2", "url": "https://a.test/navigated" } }),
            session_id: Some("s1".into()),
        });
        until(|| driver.shared.state.lock().unwrap().frames.get(&id).is_some_and(|e| e.loader_id == "L2")).await;

        release.notify_one();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let st = driver.shared.state.lock().unwrap();
        let entry = &st.frames[&id];
        assert_eq!(entry.frame.url, "https://a.test/navigated");
        assert_eq!(entry.loader_id, "L2");
    }

    #[tokio::test]
    async fn inactive_emulation_keeps_wait_for_debugger_false() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        assert!(!driver.shared.wait_for_debugger_on_start());

        cdp.attach("plain", "iframe", false);
        until(|| cdp.count("plain", "Target.setAutoAttach") == 1).await;
        driver.emulate(Emulation::UserAgent(None)).await.unwrap();
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert!(!driver.shared.wait_for_debugger_on_start());

        let sent = cdp.sent.lock().unwrap();
        let waits: Vec<bool> = sent
            .iter()
            .filter(|(m, _, _)| m == "Target.setAutoAttach")
            .filter_map(|(_, _, p)| p["waitForDebuggerOnStart"].as_bool())
            .collect();
        assert_eq!(waits, [false]);
    }

    #[tokio::test]
    async fn transient_network_enable_failure_still_sends_offline_before_resume() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Offline(true)).await.unwrap();

        cdp.reply("s1", "Network.enable", Err(CdpError::Timeout(10)));
        let (entered, release) = cdp.gate("s1", "Network.emulateNetworkConditions");
        cdp.attach("s1", "iframe", true);
        entered.notified().await;

        assert_eq!(cdp.count("s1", "Network.enable"), 1);
        assert_eq!(cdp.count("s1", "Runtime.runIfWaitingForDebugger"), 0);
        let offline_sent = cdp.sent.lock().unwrap().iter().any(|(m, s, p)| {
            s.as_deref() == Some("s1") && m == "Network.emulateNetworkConditions" && p["offline"].as_bool() == Some(true)
        });
        assert!(offline_sent);

        release.notify_one();
        until(|| cdp.count("s1", "Runtime.runIfWaitingForDebugger") == 1).await;

        // The slot stays Unknown after the failed enable, so the next sync reconciles it.
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.enable"), 2);
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);

        // A terminal enable error stops without sending offline conditions to the gone session.
        cdp.reply("s2", "Network.enable", Err(CdpError::Detached("Target closed".into())));
        cdp.attach("s2", "iframe", false);
        until(|| cdp.count("s2", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.count("s2", "Network.enable"), 1);
        assert_eq!(cdp.count("s2", "Network.emulateNetworkConditions"), 0);
    }

    #[tokio::test]
    async fn transient_offline_reset_failure_disables_only_without_capture_and_retries() {
        let cdp = FakeCdp::new();
        let driver = CdpTabDriver::new(cdp.clone());
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        cdp.attach("s1", "iframe", false);
        until(|| cdp.count("s1", "Target.setAutoAttach") == 1).await;
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 1);

        // With capture off, a transient reset failure still disables Network and leaves the slot Unknown for retry.
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 2);
        assert_eq!(cdp.count("s1", "Network.disable"), 1);
        let lock = driver.shared.state.lock().unwrap().emulation.sessions["s1"].clone();
        assert!(matches!(lock.lock().await.offline, Slot::Unknown));

        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 3);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
        assert!(matches!(lock.lock().await.offline, Slot::Known(false)));

        // With capture on, a transient reset failure leaves Network enabled and still retries on the next sync.
        driver.shared.network_domain.lock().unwrap().capture = true;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 4);
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Timeout(10)));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 5);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
        assert!(matches!(lock.lock().await.offline, Slot::Unknown));

        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 6);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);

        // A terminal reset error skips Network.disable even when capture is off.
        driver.shared.network_domain.lock().unwrap().capture = false;
        driver.emulate(Emulation::Offline(true)).await.unwrap();
        cdp.reply("s1", "Network.emulateNetworkConditions", Err(CdpError::Detached("Target closed".into())));
        driver.emulate(Emulation::Offline(false)).await.unwrap();
        assert_eq!(cdp.count("s1", "Network.emulateNetworkConditions"), 8);
        assert_eq!(cdp.count("s1", "Network.disable"), 2);
    }
}
