//! Opening a new window in Firefox, even when the window manager won't hand focus back.
//!
//! A background `browsingContext.create` of a window makes Firefox open it, ask for focus back on the old window and
//! answer only once that focus arrives. A window manager that denies focus requests (sway's default marks the window
//! urgent instead) leaves the command unanswered forever, though the window and its tab are already there. So the new
//! window's tab is also watched for: once it has appeared and Firefox still hasn't answered, it is used anyway.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::{DriverError, DriverResult};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::transport::{BiDiError, BiDiEvent, BiDiTransport, map_error};

/// How long a new window may take to show up at all.
pub(crate) const WINDOW_WAIT: Duration = Duration::from_secs(10);
/// Once the new window's tab has shown up, how long Firefox gets to answer before that tab is used anyway.
pub(crate) const ANSWER_GRACE: Duration = Duration::from_secs(1);

/// Top-level contexts already handed out as new windows, so two windows opened at once don't take the same one.
/// Entries go when their context is destroyed.
pub(crate) type Claimed = Arc<Mutex<HashSet<String>>>;

/// Creates a window with `params` and returns its tab's context.
pub(crate) async fn create_window(transport: &Arc<dyn BiDiTransport>, claimed: &Claimed, params: Value) -> DriverResult<String> {
    let mut events = transport.events();
    let create = transport.send("browsingContext.create", params);
    tokio::pin!(create);
    let deadline = Instant::now() + WINDOW_WAIT;
    let mut seen: Vec<String> = Vec::new();
    let mut grace: Option<Instant> = None;
    loop {
        let wake = grace.map_or(deadline, |grace| grace.min(deadline));
        tokio::select! {
            answered = &mut create => {
                let context = answered
                    .map_err(map_error)?
                    .get("context")
                    .and_then(Value::as_str)
                    .ok_or_else(|| DriverError::Protocol("browsingContext.create returned no context".into()))?
                    .to_string();
                claimed.lock().unwrap().insert(context.clone());
                return Ok(context);
            }
            event = events.recv() => match event {
                Ok(event) => {
                    if let Some(context) = new_top_level(&event) {
                        seen.push(context);
                        grace.get_or_insert_with(|| Instant::now() + ANSWER_GRACE);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Err(map_error(BiDiError::Closed)),
            },
            _ = tokio::time::sleep_until(wake) => {
                if grace.take().is_some()
                    && let Some(context) = adopt(transport, claimed, &seen).await
                {
                    return Ok(context);
                }
                if Instant::now() >= deadline {
                    return Err(DriverError::Timeout(WINDOW_WAIT));
                }
            }
        }
    }
}

/// A top-level context nothing opened: what a new window's tab looks like.
fn new_top_level(event: &BiDiEvent) -> Option<String> {
    if event.method != "browsingContext.contextCreated" {
        return None;
    }
    let params = &event.params;
    if !params.get("parent").is_none_or(Value::is_null) || !params.get("originalOpener").is_none_or(Value::is_null) {
        return None;
    }
    params.get("context").and_then(Value::as_str).filter(|context| !context.is_empty()).map(str::to_string)
}

/// The first unclaimed context in `seen` that is still open and alone in its window, claimed.
async fn adopt(transport: &Arc<dyn BiDiTransport>, claimed: &Claimed, seen: &[String]) -> Option<String> {
    let tree = tokio::time::timeout(ANSWER_GRACE * 3, transport.send("browsingContext.getTree", serde_json::json!({ "maxDepth": 0 })))
        .await
        .ok()?
        .ok()?;
    let contexts = tree.get("contexts").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut claimed = claimed.lock().unwrap();
    for candidate in seen {
        if claimed.contains(candidate) {
            continue;
        }
        let Some(listed) = contexts.iter().find(|c| c.get("context").and_then(Value::as_str) == Some(candidate.as_str())) else {
            continue;
        };
        let alone = match window_of(listed) {
            Some(window) => contexts.iter().filter(|c| window_of(c) == Some(window)).count() == 1,
            None => true,
        };
        if alone {
            claimed.insert(candidate.clone());
            return Some(candidate.clone());
        }
    }
    None
}

fn window_of(context: &Value) -> Option<&str> {
    context.get("clientWindow").and_then(Value::as_str).filter(|window| !window.is_empty())
}
