//! The handoff card in a directly driven tab (no extension to show one): drawn by browse's isolated world in a closed
//! shadow root at the end of the document, built with DOM calls and a constructable `:host` sheet (no markup) so a strict CSP or
//! Trusted Types can't stop it. A click counts only when it is the user's (trusted), lands on the card itself, and the
//! card is shown as drawn: nothing over it, nothing fading, moving or filtering it or the page.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail};
use browse_core::{CallOptions, Evaluated, FrameId, PageEvent, Realm, Returns, TabDriver, World};
use browse_page::packaged;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// How long the first card may take to appear before the handoff fails.
const SHOW_TIMEOUT: Duration = Duration::from_secs(3);
/// How long one wait for a click lasts in the page before it answers "pending".
const WAIT_MS: u64 = 15_000;

async fn main_frame(driver: &Arc<dyn TabDriver>) -> anyhow::Result<FrameId> {
    let frames = driver.frames().await?;
    frames.into_iter().next().map(|f| f.id).ok_or_else(|| anyhow!("the tab has no page"))
}

async fn evaluate(driver: &Arc<dyn TabDriver>, frame: &FrameId, expression: String, await_promise: bool) -> anyhow::Result<Value> {
    let realm = Realm { frame: frame.clone(), world: World::Isolated };
    let opts = CallOptions { returns: Returns::Json, await_promise, user_activation: false };
    match driver.evaluate(&realm, &expression, opts).await? {
        Ok(Evaluated::Json(value)) => Ok(value),
        Ok(_) => Ok(Value::Null),
        Err(error) => Err(anyhow!("{}", error.message)),
    }
}

/// After a failure (a navigation swapped the document): the next page event, or a short pause.
async fn settle(events: &mut broadcast::Receiver<PageEvent>) {
    if let Ok(Err(broadcast::error::RecvError::Closed)) = tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Shows the card until the user clicks it: "continued" or "cancelled". It is drawn again in every new document.
pub async fn run(driver: Arc<dyn TabDriver>, id: &str, message: &str, deadline: u64) -> anyhow::Result<&'static str> {
    let mut events = driver.events();
    let started = Instant::now();
    let mut shown = false;
    // Draws the card (once per handoff id per document) and returns true; false once the deadline has passed.
    let install = packaged::HANDOFF_INSTALL.call(&[json!(id), json!(message), json!(deadline)]);
    // Waits up to WAIT_MS for a click: "continue", "cancel", "pending" (no click yet), or null (no card in this document).
    let wait = packaged::HANDOFF_WAIT.call(&[json!(id), json!(WAIT_MS)]);
    loop {
        let installed = match main_frame(&driver).await {
            Ok(frame) => match evaluate(&driver, &frame, install.clone(), false).await {
                Ok(Value::Bool(true)) => Ok(frame),
                Ok(_) => Err(anyhow!("the card couldn't be drawn")),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        let frame = match installed {
            Ok(frame) => frame,
            Err(error) => {
                if !shown && started.elapsed() >= SHOW_TIMEOUT {
                    bail!("{error}");
                }
                settle(&mut events).await;
                continue;
            }
        };
        shown = true;
        loop {
            match evaluate(&driver, &frame, wait.clone(), true).await {
                Ok(Value::String(outcome)) if outcome == "continue" => return Ok("continued"),
                Ok(Value::String(outcome)) if outcome == "cancel" => return Ok("cancelled"),
                Ok(Value::String(_)) => continue,
                Ok(_) => break,
                Err(_) => {
                    settle(&mut events).await;
                    break;
                }
            }
        }
    }
}

/// Takes the card down, best effort.
pub async fn remove(driver: Arc<dyn TabDriver>, id: &str) {
    let Ok(frame) = main_frame(&driver).await else { return };
    let _ = evaluate(&driver, &frame, packaged::HANDOFF_REMOVE.call(&[json!(id)]), false).await;
}
