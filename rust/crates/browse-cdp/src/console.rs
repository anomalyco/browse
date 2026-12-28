//! CDP console capture (`Runtime.enable` + `Log.enable` + child target tracking + isolated world filter).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use browse_core::{CloseReason, ConsoleEntry, ConsoleEvent, DriverResult, Subscription};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::network::{self, NetworkDomain};
use crate::wire::{Cdp, CdpEvent, map_cdp_error};

#[derive(Default)]
struct Tracker {
    isolated: HashSet<(Option<String>, i64)>,
    children: HashMap<String, String>,
    child_enables: HashMap<String, tokio::task::JoinHandle<()>>,
    stopped: bool,
}

impl Tracker {
    fn record_child(&mut self, session: String, kind: String) -> Option<String> {
        if !matches!(kind.as_str(), "iframe" | "worker" | "shared_worker" | "service_worker") {
            return None;
        }
        self.children.insert(session.clone(), kind).is_none().then_some(session)
    }

    fn observe(&mut self, event: &CdpEvent) -> Option<String> {
        let params = &event.params;
        match event.method.as_str() {
            "Runtime.executionContextCreated" => {
                let context = params.get("context")?;
                let id = context.get("id").and_then(Value::as_i64)?;
                if context.pointer("/auxData/isDefault") == Some(&Value::Bool(false)) {
                    self.isolated.insert((event.session_id.clone(), id));
                }
            }
            "Runtime.executionContextDestroyed" => {
                let id = params.get("executionContextId").and_then(Value::as_i64)?;
                self.isolated.remove(&(event.session_id.clone(), id));
            }
            "Runtime.executionContextsCleared" => {
                self.isolated.retain(|(session, _)| *session != event.session_id);
            }
            "Target.attachedToTarget" => {
                let session = params.get("sessionId").and_then(Value::as_str)?.to_string();
                let kind = params
                    .pointer("/targetInfo/type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                return self.record_child(session, kind);
            }
            "Target.detachedFromTarget" => {
                let session = params.get("sessionId").and_then(Value::as_str)?.to_string();
                self.children.remove(&session);
                if let Some(handle) = self.child_enables.remove(&session) {
                    handle.abort();
                }
                self.isolated
                    .retain(|(other, _)| other.as_deref() != Some(session.as_str()));
            }
            _ => {}
        }
        None
    }

    fn isolated(&self, event: &CdpEvent) -> bool {
        let context = match event.method.as_str() {
            "Runtime.consoleAPICalled" => event.params.get("executionContextId"),
            "Runtime.exceptionThrown" => event.params.pointer("/exceptionDetails/executionContextId"),
            _ => None,
        };
        context
            .and_then(Value::as_i64)
            .is_some_and(|id| self.isolated.contains(&(event.session_id.clone(), id)))
    }
}

/// Starts console capture, serialized with prior console startup/teardown via `lifecycle`. The root
/// `Target.setAutoAttach` update is coordinated with `network_domain` so a queued start or retry reads the live
/// `waitForDebuggerOnStart` flag instead of overwriting a concurrent network capture with `false`.
pub(crate) async fn start(
    cdp: Arc<dyn Cdp>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    network_domain: Arc<Mutex<NetworkDomain>>,
) -> DriverResult<Subscription<ConsoleEvent>> {
    let permit = lifecycle.clone().lock_owned().await;
    let mut events = cdp.events();
    let mut tracker = Tracker::default();
    let mut startup = StartGuard { cdp: cdp.clone(), permit: Some(permit), children: Vec::new(), armed: true };
    if let Err(err) = enable(cdp.as_ref(), None).await {
        startup.armed = false;
        return Err(err);
    }
    network::sync_auto_attach(cdp.as_ref(), &network_domain).await;
    // Seed already-attached children for direct CDP transports that do not replay `Target.attachedToTarget`;
    // `Tracker::record_child` keeps only supported target kinds and deduplicates any relay replay drained below.
    let mut children: Vec<String> = network_domain
        .lock()
        .unwrap()
        .attached_sessions()
        .into_iter()
        .filter_map(|(session, kind)| tracker.record_child(session, kind))
        .collect();
    children.extend(drain_replays(&mut events, &mut tracker, &network_domain));
    while let Some(child) = children.pop() {
        if !tracker.children.contains_key(&child) {
            continue;
        }
        startup.children.push(child.clone());
        let _ = enable(cdp.as_ref(), Some(&child)).await;
        children.extend(drain_replays(&mut events, &mut tracker, &network_domain));
    }
    let tracker = Arc::new(Mutex::new(tracker));
    let (tx, rx) = mpsc::unbounded_channel::<ConsoleEvent>();
    let task_tracker = tracker.clone();
    let task_cdp = cdp.clone();
    let task = tokio::spawn(async move {
        let reason = loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break CloseReason::Closed,
            };
            if let Some(reason) = close_reason(&event) {
                break reason;
            }
            let (spawned_child, isolated, target) = {
                let mut tracker = task_tracker.lock().unwrap();
                if tracker.stopped {
                    return;
                }
                let spawned_child = if let Some(child) = tracker.observe(&event) {
                    let cdp = task_cdp.clone();
                    let done_tracker = task_tracker.clone();
                    let task_child = child.clone();
                    let handle = tokio::spawn(async move {
                        let _ = enable(cdp.as_ref(), Some(&task_child)).await;
                        done_tracker.lock().unwrap().child_enables.remove(&task_child);
                    });
                    if let Some(prev) = tracker.child_enables.insert(child, handle) {
                        prev.abort();
                    }
                    true
                } else {
                    false
                };
                let target = event
                    .session_id
                    .as_ref()
                    .and_then(|session| tracker.children.get(session).cloned());
                (spawned_child, tracker.isolated(&event), target)
            };
            if spawned_child || isolated {
                continue;
            }
            if let Some(mut entry) = message_for(&event.method, &event.params) {
                entry.target = target;
                if tx.send(ConsoleEvent::Entry(entry)).is_err() {
                    return;
                }
            }
        };
        let _ = tx.send(ConsoleEvent::Closed(reason));
    });
    let cleanup = Box::new(move || {
        let permit = lifecycle.clone().try_lock_owned().ok();
        let (children, child_tasks) = {
            let mut tracker = tracker.lock().unwrap();
            tracker.stopped = true;
            let mut sessions: HashSet<String> = tracker.children.keys().cloned().collect();
            let mut tasks = Vec::with_capacity(tracker.child_enables.len());
            for (session, handle) in tracker.child_enables.drain() {
                handle.abort();
                sessions.insert(session);
                tasks.push(handle);
            }
            let mut children: Vec<String> = sessions.into_iter().collect();
            children.sort();
            (children, tasks)
        };
        Box::pin(async move {
            let permit = match permit {
                Some(permit) => permit,
                None => lifecycle.lock_owned().await,
            };
            for task in child_tasks {
                let _ = task.await;
            }
            disable_all(cdp.as_ref(), children).await;
            drop(permit);
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    });
    startup.armed = false;
    Ok(Subscription::new(rx, Some(task.abort_handle()), Some(cleanup)))
}

struct StartGuard {
    cdp: Arc<dyn Cdp>,
    permit: Option<tokio::sync::OwnedMutexGuard<()>>,
    children: Vec<String>,
    armed: bool,
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        if self.armed
            && let Some(permit) = self.permit.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let cdp = self.cdp.clone();
            let children = std::mem::take(&mut self.children);
            handle.spawn(async move {
                disable_all(cdp.as_ref(), children).await;
                drop(permit);
            });
        }
    }
}

async fn disable_all(cdp: &dyn Cdp, children: Vec<String>) {
    for session in std::iter::once(None).chain(children.into_iter().map(Some)) {
        let _ = cdp.send("Runtime.disable", json!({}), session.as_deref()).await;
        let _ = cdp.send("Log.disable", json!({}), session.as_deref()).await;
    }
}

async fn enable(cdp: &dyn Cdp, session: Option<&str>) -> DriverResult<()> {
    cdp.send("Runtime.enable", json!({}), session)
        .await
        .map_err(map_cdp_error)?;
    let _ = cdp.send("Log.enable", json!({}), session).await;
    Ok(())
}

fn drain_replays(
    events: &mut broadcast::Receiver<CdpEvent>,
    tracker: &mut Tracker,
    network_domain: &Mutex<NetworkDomain>,
) -> Vec<String> {
    let mut batch = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => batch.push(event),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    if batch.is_empty() {
        return Vec::new();
    }
    // Mirror attach/detach events seen during startup into `network_domain` so a cancelled start followed by an
    // immediate retry still sees the child even if the driver pump has not run yet; skip events before a reattach so
    // stale sessions are never resurrected.
    let last_reattach =
        batch.iter().rposition(|e| e.session_id.is_none() && e.method == crate::wire::DEBUGGER_REATTACHED);
    let mut children = Vec::new();
    let mut domain = network_domain.lock().unwrap();
    for (idx, event) in batch.iter().enumerate() {
        if last_reattach.is_none_or(|pos| idx > pos) {
            match event.method.as_str() {
                "Target.attachedToTarget" => {
                    if let Some(session) =
                        event.params.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty())
                    {
                        let kind = event.params.pointer("/targetInfo/type").and_then(Value::as_str).unwrap_or("");
                        domain.record_attached(session.to_string(), kind.to_string());
                    }
                }
                "Target.detachedFromTarget" => {
                    if let Some(session) = event.params.get("sessionId").and_then(Value::as_str) {
                        domain.record_detached(session);
                    }
                }
                _ => {}
            }
        }
        children.extend(tracker.observe(event));
    }
    children
}

fn close_reason(event: &CdpEvent) -> Option<CloseReason> {
    if event.session_id.is_some() {
        return None;
    }
    match event.method.as_str() {
        "Inspector.detached" => Some(CloseReason::Detached(
            event
                .params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("detached")
                .to_string(),
        )),
        "Inspector.targetCrashed" | "Target.targetCrashed" => Some(CloseReason::Crashed),
        crate::wire::DEBUGGER_REATTACHED => Some(CloseReason::Reattached),
        _ => None,
    }
}

fn describe(arg: &Value) -> String {
    if let Some(value) = arg.get("value") {
        return match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
    }
    for key in ["unserializableValue", "description", "type"] {
        if let Some(text) = arg.get(key).and_then(Value::as_str) {
            return text.to_string();
        }
    }
    String::new()
}

fn message_for(method: &str, params: &Value) -> Option<ConsoleEntry> {
    let url_of = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
    };
    match method {
        "Runtime.consoleAPICalled" => {
            let kind = params.get("type").and_then(Value::as_str).unwrap_or("log").to_string();
            let text = params
                .get("args")
                .and_then(Value::as_array)
                .map(|args| args.iter().map(describe).collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            let frame = params.pointer("/stackTrace/callFrames/0");
            let url = url_of(frame.and_then(|f| f.get("url")));
            let line = frame.and_then(|f| f.get("lineNumber")).and_then(Value::as_i64).map(|n| n + 1);
            Some(ConsoleEntry { kind, text, source: None, target: None, url, line })
        }
        "Runtime.exceptionThrown" => {
            let details = params.get("exceptionDetails")?;
            let prefix = details.get("text").and_then(Value::as_str).unwrap_or("Uncaught error");
            let exception = details.get("exception");
            // A thrown primitive such as a string has no description; its message is only in `value`.
            let text = match exception.and_then(|e| e.get("description")).and_then(Value::as_str) {
                Some(description) => description.to_string(),
                None => match exception.map(describe).filter(|value| !value.is_empty()) {
                    Some(value) => format!("{prefix} {value}"),
                    None => prefix.to_string(),
                },
            };
            let url = url_of(details.get("url"));
            let line = details.get("lineNumber").and_then(Value::as_i64).map(|n| n + 1);
            Some(ConsoleEntry { kind: "pageerror".into(), text, source: None, target: None, url, line })
        }
        "Log.entryAdded" => {
            let entry = params.get("entry")?;
            let level = entry.get("level").and_then(Value::as_str).unwrap_or("info");
            if level == "verbose" {
                return None;
            }
            Some(ConsoleEntry {
                kind: level.to_string(),
                text: entry.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                source: entry.get("source").and_then(Value::as_str).map(str::to_string),
                target: None,
                url: url_of(entry.get("url")),
                line: entry.get("lineNumber").and_then(Value::as_i64).map(|n| n + 1),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thrown(exception: Value, text: &str) -> String {
        let params = json!({ "exceptionDetails": { "text": text, "exception": exception } });
        message_for("Runtime.exceptionThrown", &params).unwrap().text
    }

    #[test]
    fn thrown_string_keeps_its_message() {
        assert_eq!(thrown(json!({ "type": "string", "value": "card declined" }), "Uncaught"), "Uncaught card declined");
        assert_eq!(
            thrown(json!({ "type": "string", "value": "quota exceeded" }), "Uncaught (in promise)"),
            "Uncaught (in promise) quota exceeded"
        );
    }

    #[test]
    fn thrown_error_uses_its_description() {
        let error = json!({ "type": "object", "subtype": "error", "description": "Error: real error" });
        assert_eq!(thrown(error, "Uncaught"), "Error: real error");
        assert_eq!(thrown(json!({ "type": "number", "value": 42, "description": "42" }), "Uncaught"), "42");
        assert_eq!(thrown(json!({ "type": "object", "subtype": "null", "value": null }), "Uncaught"), "Uncaught null");
        assert_eq!(thrown(json!({ "type": "undefined" }), "Uncaught"), "Uncaught undefined");
        let params = json!({ "exceptionDetails": { "text": "Uncaught" } });
        assert_eq!(message_for("Runtime.exceptionThrown", &params).unwrap().text, "Uncaught");
    }

    struct Gate {
        method: String,
        session: Option<String>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    struct GateCdp {
        events: broadcast::Sender<CdpEvent>,
        sent: Mutex<Vec<(String, Value, Option<String>)>>,
        gates: Mutex<Vec<Arc<Gate>>>,
        emit_child_on_auto_attach: bool,
    }

    impl GateCdp {
        fn new(emit_child_on_auto_attach: bool) -> Arc<Self> {
            let (events, _) = broadcast::channel(16);
            Arc::new(Self {
                events,
                sent: Mutex::new(Vec::new()),
                gates: Mutex::new(Vec::new()),
                emit_child_on_auto_attach,
            })
        }

        fn gate(&self, method: &str, session: Option<&str>) -> Arc<Gate> {
            let gate = Arc::new(Gate {
                method: method.to_string(),
                session: session.map(str::to_string),
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            });
            self.gates.lock().unwrap().push(gate.clone());
            gate
        }

        fn calls(&self) -> Vec<(String, Option<String>)> {
            self.sent.lock().unwrap().iter().map(|(m, _, s)| (m.clone(), s.clone())).collect()
        }

        fn root_auto_attach_waits(&self) -> Vec<bool> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _, s)| m == "Target.setAutoAttach" && s.is_none())
                .filter_map(|(_, p, _)| p["waitForDebuggerOnStart"].as_bool())
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl Cdp for GateCdp {
        async fn send(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value, crate::CdpError> {
            self.sent.lock().unwrap().push((method.to_string(), params, session_id.map(str::to_string)));
            if self.emit_child_on_auto_attach && method == "Target.setAutoAttach" {
                let _ = self.events.send(CdpEvent {
                    method: "Target.attachedToTarget".into(),
                    params: json!({ "sessionId": "child-1", "targetInfo": { "type": "iframe" } }),
                    session_id: None,
                });
            }
            let gate = {
                let mut gates = self.gates.lock().unwrap();
                gates
                    .iter()
                    .position(|g| g.method == method && g.session.as_deref() == session_id)
                    .map(|idx| gates.remove(idx))
            };
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            Ok(json!({}))
        }

        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            self.events.subscribe()
        }
    }

    #[tokio::test]
    async fn dropping_start_mid_await_disables_runtime_and_log() {
        use std::time::Duration;

        let cdp = GateCdp::new(false);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let domain = Arc::new(Mutex::new(NetworkDomain::default()));
        let attach = cdp.gate("Target.setAutoAttach", None);
        let mut fut = Box::pin(start(cdp.clone(), lock, domain));
        tokio::select! {
            _ = &mut fut => panic!("start resolved while Target.setAutoAttach was held"),
            _ = attach.entered.notified() => {}
        }
        drop(fut);
        tokio::time::timeout(Duration::from_secs(2), async {
            while cdp.sent.lock().unwrap().len() < 5 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cleanup did not finish");
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
            ]
        );

        let cdp = GateCdp::new(true);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let domain = Arc::new(Mutex::new(NetworkDomain::default()));
        let child_log = cdp.gate("Log.enable", Some("child-1"));
        let mut fut = Box::pin(start(cdp.clone(), lock, domain));
        tokio::select! {
            _ = &mut fut => panic!("start resolved while child Log.enable was held"),
            _ = child_log.entered.notified() => {}
        }
        drop(fut);
        tokio::time::timeout(Duration::from_secs(2), async {
            while cdp.sent.lock().unwrap().len() < 9 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("child cleanup did not finish");
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.enable".into(), Some("child-1".into())),
                ("Log.enable".into(), Some("child-1".into())),
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
                ("Runtime.disable".into(), Some("child-1".into())),
                ("Log.disable".into(), Some("child-1".into())),
            ]
        );
    }

    #[tokio::test]
    async fn retry_waits_for_cancelled_start_cleanup() {
        use std::time::Duration;

        let cdp = GateCdp::new(false);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let domain = Arc::new(Mutex::new(NetworkDomain::default()));
        let attach = cdp.gate("Target.setAutoAttach", None);
        let disable = cdp.gate("Runtime.disable", None);

        let mut fut = Box::pin(start(cdp.clone(), lock.clone(), domain.clone()));
        tokio::select! {
            _ = &mut fut => panic!("start resolved while Target.setAutoAttach was held"),
            _ = attach.entered.notified() => {}
        }
        drop(fut);

        let retry = tokio::spawn(start(cdp.clone(), lock, domain));
        tokio::time::timeout(Duration::from_secs(2), disable.entered.notified())
            .await
            .expect("cleanup did not enter Runtime.disable");
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!retry.is_finished(), "retry must wait for predecessor cleanup");
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.disable".into(), None),
            ]
        );

        disable.release.notify_one();
        let sub = tokio::time::timeout(Duration::from_secs(2), retry)
            .await
            .expect("retry did not finish after cleanup")
            .unwrap()
            .unwrap();
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
            ]
        );
        sub.stop().await;
    }

    #[tokio::test]
    async fn console_retry_reads_live_wait_for_debugger_and_serializes_with_network_start() {
        use std::time::Duration;

        use browse_core::{CaptureDriver, NetworkOptions};

        use crate::CdpTabDriver;

        // A console retry queued while capture is off must wait behind an in-flight network start and then send
        // `waitForDebuggerOnStart: true` rather than overwriting it with a stale `false`.
        let cdp = GateCdp::new(false);
        let driver = CdpTabDriver::new(cdp.clone());
        let first_attach = cdp.gate("Target.setAutoAttach", None);
        let first_disable = cdp.gate("Runtime.disable", None);

        let mut first = Box::pin(driver.console());
        tokio::select! {
            _ = &mut first => panic!("console start resolved while Target.setAutoAttach was held"),
            _ = first_attach.entered.notified() => {}
        }
        drop(first);
        tokio::time::timeout(Duration::from_secs(2), first_disable.entered.notified())
            .await
            .expect("cleanup did not enter Runtime.disable");

        let retry = tokio::spawn({
            let driver = driver.clone();
            async move { driver.console().await }
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!retry.is_finished());

        let net_enable = cdp.gate("Network.enable", None);
        let net = tokio::spawn({
            let driver = driver.clone();
            async move { driver.network(NetworkOptions { bodies: None }).await }
        });
        tokio::time::timeout(Duration::from_secs(2), net_enable.entered.notified())
            .await
            .expect("network start did not enter Network.enable");

        first_disable.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while cdp.sent.lock().unwrap().iter().filter(|(m, _, _)| m == "Log.enable").count() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("console retry did not reach Log.enable");
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!retry.is_finished(), "console retry must wait for network start before Target.setAutoAttach");
        assert_eq!(cdp.root_auto_attach_waits(), vec![false]);

        net_enable.release.notify_one();
        let net_sub = tokio::time::timeout(Duration::from_secs(2), net)
            .await
            .expect("network start did not finish")
            .unwrap()
            .unwrap();
        let console_sub = tokio::time::timeout(Duration::from_secs(2), retry)
            .await
            .expect("console retry did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(cdp.root_auto_attach_waits(), vec![false, true, true]);
        console_sub.stop().await;
        net_sub.stop().await;

        // Reverse order: network start waits until an in-flight console Target.setAutoAttach(false) completes.
        let cdp = GateCdp::new(false);
        let driver = CdpTabDriver::new(cdp.clone());
        let console_attach = cdp.gate("Target.setAutoAttach", None);
        let con = tokio::spawn({
            let driver = driver.clone();
            async move { driver.console().await }
        });
        tokio::time::timeout(Duration::from_secs(2), console_attach.entered.notified())
            .await
            .expect("console start did not enter Target.setAutoAttach");

        let net = tokio::spawn({
            let driver = driver.clone();
            async move { driver.network(NetworkOptions { bodies: None }).await }
        });
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!net.is_finished(), "network start must wait for console Target.setAutoAttach");
        assert!(cdp.sent.lock().unwrap().iter().all(|(m, _, _)| m != "Network.enable"));

        console_attach.release.notify_one();
        let console_sub = tokio::time::timeout(Duration::from_secs(2), con)
            .await
            .expect("console start did not finish")
            .unwrap()
            .unwrap();
        let net_sub = tokio::time::timeout(Duration::from_secs(2), net)
            .await
            .expect("network start did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(cdp.root_auto_attach_waits(), vec![false, true]);
        console_sub.stop().await;
        net_sub.stop().await;
    }

    #[tokio::test]
    async fn stopping_cancels_in_flight_live_child_enable_before_disable() {
        use std::time::Duration;

        let cdp = GateCdp::new(false);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let domain = Arc::new(Mutex::new(NetworkDomain::default()));
        let sub = start(cdp.clone(), lock, domain).await.unwrap();

        let worker_runtime = cdp.gate("Runtime.enable", Some("worker-1"));
        let _ = cdp.events.send(CdpEvent {
            method: "Target.attachedToTarget".into(),
            params: json!({ "sessionId": "worker-1", "targetInfo": { "type": "worker" } }),
            session_id: None,
        });
        tokio::time::timeout(Duration::from_secs(2), worker_runtime.entered.notified())
            .await
            .expect("worker Runtime.enable did not start");

        tokio::time::timeout(Duration::from_secs(2), sub.stop())
            .await
            .expect("console stop did not finish");
        worker_runtime.release.notify_one();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.enable".into(), Some("worker-1".into())),
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
                ("Runtime.disable".into(), Some("worker-1".into())),
                ("Log.disable".into(), Some("worker-1".into())),
            ]
        );
    }

    #[tokio::test]
    async fn retry_after_cancelled_worker_log_enable_seeds_live_attachment_without_replay() {
        use std::time::Duration;

        use browse_core::CaptureDriver;

        use crate::CdpTabDriver;

        let cdp = GateCdp::new(false);
        let driver = CdpTabDriver::new(cdp.clone());
        let first_attach = cdp.gate("Target.setAutoAttach", None);
        let worker_log = cdp.gate("Log.enable", Some("worker-1"));

        let mut first = Box::pin(driver.console());
        tokio::select! {
            _ = &mut first => panic!("console start resolved while Target.setAutoAttach was held"),
            _ = first_attach.entered.notified() => {}
        }
        // Emit only a single attachment event (direct CDP transports do not replay it on retry).
        let _ = cdp.events.send(CdpEvent {
            method: "Target.attachedToTarget".into(),
            params: json!({ "sessionId": "worker-1", "targetInfo": { "type": "worker" } }),
            session_id: None,
        });
        first_attach.release.notify_one();
        tokio::select! {
            _ = &mut first => panic!("console start resolved while worker Log.enable was held"),
            _ = worker_log.entered.notified() => {}
        }
        drop(first);

        let mut sub = tokio::time::timeout(Duration::from_secs(2), driver.console())
            .await
            .expect("console retry did not finish")
            .unwrap();
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.enable".into(), Some("worker-1".into())),
                ("Log.enable".into(), Some("worker-1".into())),
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
                ("Runtime.disable".into(), Some("worker-1".into())),
                ("Log.disable".into(), Some("worker-1".into())),
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.enable".into(), Some("worker-1".into())),
                ("Log.enable".into(), Some("worker-1".into())),
            ]
        );

        let _ = cdp.events.send(CdpEvent {
            method: "Runtime.consoleAPICalled".into(),
            params: json!({ "type": "log", "args": [{ "type": "string", "value": "from worker" }] }),
            session_id: Some("worker-1".into()),
        });
        let event = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .expect("worker console entry did not arrive")
            .expect("console subscription closed");
        match event {
            ConsoleEvent::Entry(entry) => {
                assert_eq!(entry.text, "from worker");
                assert_eq!(entry.target.as_deref(), Some("worker"));
            }
            other => panic!("expected console entry, got {other:?}"),
        }

        let before_stop = cdp.calls().len();
        sub.stop().await;
        assert_eq!(
            cdp.calls()[before_stop..].to_vec(),
            vec![
                ("Runtime.disable".into(), None),
                ("Log.disable".into(), None),
                ("Runtime.disable".into(), Some("worker-1".into())),
                ("Log.disable".into(), Some("worker-1".into())),
            ]
        );
    }

    #[tokio::test]
    async fn start_deduplicates_replayed_live_attachment_and_skips_unsupported_kind() {
        let cdp = GateCdp::new(true);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let domain = Arc::new(Mutex::new(NetworkDomain::default()));
        {
            let mut guard = domain.lock().unwrap();
            guard.record_attached("child-1".into(), "iframe".into());
            guard.record_attached("other-1".into(), "other".into());
        }

        let sub = start(cdp.clone(), lock, domain).await.unwrap();
        assert_eq!(
            cdp.calls(),
            vec![
                ("Runtime.enable".into(), None),
                ("Log.enable".into(), None),
                ("Target.setAutoAttach".into(), None),
                ("Runtime.enable".into(), Some("child-1".into())),
                ("Log.enable".into(), Some("child-1".into())),
            ]
        );
        sub.stop().await;
    }
}
