//! Recording what the user does in a tab while a handoff waits (cli/src/execute/demonstration.ts). The listeners
//! run in an isolated world of each frame, so the page sees no globals or patched functions; each frame's steps come
//! back through a pending evaluate that resolves as soon as a step is recorded, before a navigation can drop them.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::{Browser, CallOptions, Evaluated, FrameId, PageEvent, Realm, Returns, TabDriver, World};
use browse_page::packaged;
use serde_json::{Value, json};

use crate::browser::RelayBrowser;
use crate::relay::Relay;

fn append_step(steps: &mut Vec<Value>, next: Value) {
    if let Some(previous) = steps.last_mut() {
        if next["kind"] == "fill" && previous["kind"] == "fill" && previous["selector"] == next["selector"] {
            *previous = next;
            return;
        }
        if next["kind"] == "navigation" && previous["kind"] == "navigation" && previous["url"] == next["url"] {
            return;
        }
    }
    steps.push(next);
}

fn valid_step(step: &Value) -> bool {
    match step["kind"].as_str() {
        Some("click" | "check" | "select" | "fill") => step["selector"].is_string(),
        Some("navigation") => step["url"].is_string(),
        _ => false,
    }
}

/// Prose for a step, naming the tool calls that would repeat it.
pub fn describe_step(step: &Value) -> String {
    let selector = step["selector"].as_str().unwrap_or("");
    match step["kind"].as_str() {
        Some("navigation") => format!("navigated to {}", step["url"].as_str().unwrap_or("")),
        Some("click") => match (step["role"].as_str(), step["name"].as_str()) {
            (Some(role), Some(name)) => format!("clicked {role} {name:?} ({selector})"),
            _ => format!("clicked {selector}"),
        },
        Some("fill") if step["redacted"] == true => format!("typed a password into {selector} (ask the user to enter it)"),
        Some("fill") => format!("filled {selector} with {}", step["value"]),
        Some("check") => format!("{} {selector}", if step["checked"] == true { "checked" } else { "unchecked" }),
        Some("select") => format!("selected {} in {selector}", step["value"]),
        _ => String::new(),
    }
}

struct Recorder {
    driver: Arc<dyn TabDriver>,
    id: String,
    steps: Arc<Mutex<Vec<Value>>>,
    frames: Mutex<HashSet<FrameId>>,
    pumps: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Recorder {
    async fn install(self: &Arc<Self>, frame: FrameId) {
        let realm = Realm { frame: frame.clone(), world: World::Isolated };
        let expr = packaged::DEMONSTRATE_INSTALL.call(&[json!(self.id)]);
        let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
        let Ok(installed) = self.driver.evaluate(&realm, &expr, opts).await else {
            return;
        };
        self.frames.lock().unwrap().insert(frame);
        // A document that already has this recorder has a pump taking its steps; a second one would race it for them.
        if matches!(installed, Ok(Evaluated::Json(Value::Bool(false)))) {
            return;
        }
        let recorder = self.clone();
        let pump = tokio::spawn(async move {
            let take_opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
            loop {
                let take = packaged::DEMONSTRATE_TAKE.call(&[json!(recorder.id), json!(15000)]);
                let Ok(Ok(Evaluated::Json(value))) = recorder.driver.evaluate(&realm, &take, take_opts).await else {
                    return;
                };
                let Some(steps) = value.as_array() else { return };
                let mut recorded = recorder.steps.lock().unwrap();
                for step in steps.iter().filter(|s| valid_step(s)) {
                    append_step(&mut recorded, step.clone());
                }
            }
        });
        self.pumps.lock().unwrap().push(pump);
    }

    async fn stop(&self) {
        let frames: Vec<FrameId> = self.frames.lock().unwrap().iter().cloned().collect();
        let remove = packaged::DEMONSTRATE_REMOVE.call(&[json!(self.id)]);
        let opts = CallOptions { returns: Returns::Json, await_promise: false, user_activation: false };
        for frame in frames {
            let realm = Realm { frame, world: World::Isolated };
            let _ = self.driver.evaluate(&realm, &remove, opts).await;
        }
        let mut pumps: Vec<_> = std::mem::take(&mut *self.pumps.lock().unwrap());
        let _ = tokio::time::timeout(Duration::from_secs(2), futures_util::future::join_all(pumps.iter_mut())).await;
        for pump in pumps {
            pump.abort();
        }
    }
}

/// Asks the user to show a flow in the tab, recording their clicks, fills and navigations until they continue.
pub async fn demonstrate(relay: &Arc<Relay>, tab: i64, message: &str, timeout: Duration) -> anyhow::Result<Value> {
    let browser = RelayBrowser(relay.clone());
    let driver = browser.tab_driver(tab).await?;
    let started_url = relay.st().tabs.get(&tab).map(|t| t.url.clone()).unwrap_or_default();
    let recorder = Arc::new(Recorder {
        driver: driver.clone(),
        id: format!("demo-{}", browse_core::rand::random_hex(6)),
        steps: Arc::new(Mutex::new(Vec::new())),
        frames: Mutex::new(HashSet::new()),
        pumps: Mutex::new(Vec::new()),
    });
    let mut events = driver.events();
    let frames = driver.frames().await?;
    let main_frame = frames.first().map(|f| f.id.clone());
    for frame in &frames {
        recorder.install(frame.id.clone()).await;
    }
    let watcher = {
        let recorder = recorder.clone();
        tokio::spawn(async move {
            while let Ok(event) = events.recv().await {
                match event {
                    PageEvent::Committed { frame, url, .. } => {
                        if main_frame.as_ref() == Some(&frame) {
                            let step = json!({ "kind": "navigation", "url": url });
                            append_step(&mut recorder.steps.lock().unwrap(), step);
                        }
                        recorder.install(frame).await;
                    }
                    // A cross-site iframe gets its own session after the page loads, and only reports itself attached.
                    PageEvent::FrameAttached(frame) => recorder.install(frame.id).await,
                    _ => {}
                }
            }
        })
    };
    let message = if message.trim().is_empty() { "Demonstrate the browser flow, then click Continue" } else { message };
    let outcome = relay.run_handoff(tab, message, timeout).await;
    watcher.abort();
    recorder.stop().await;
    let outcome = outcome?;
    let steps = recorder.steps.lock().unwrap().clone();
    let ended_url = relay.st().tabs.get(&tab).map(|t| t.url.clone()).unwrap_or_else(|| started_url.clone());
    let summary: Vec<String> = steps.iter().map(describe_step).collect();
    Ok(json!({ "outcome": outcome.outcome, "startedUrl": started_url, "endedUrl": ended_url, "steps": steps, "summary": summary }))
}
