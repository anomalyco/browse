//! Capture tools: screenshots (labels, element clips, full page, diff), PDF export (Labs), network capture with
//! redaction, opt-in page console capture and screen recording (CDP screencast → MJPEG Matroska, optionally transcoded
//! with ffmpeg).
//! Downloads aren't offered: Chrome refuses Page/Browser.setDownloadBehavior through chrome.debugger, and the browser
//! may run on another machine than the relay. Everything runs over raw CDP through `ToolContext::browser`; nothing
//! enables the Runtime or Console domains unless the agent starts a console capture.

use std::sync::Arc;

use browse_core::{Tool, ToolOutput};
use serde::Serialize;
use serde_json::Value;

pub(crate) use browse_core::files;
pub(crate) use browse_core::time::{iso_time, now_iso};
pub(crate) use browse_core::{UserError, bail_user};

mod console;
mod labels;
pub mod mkv;
mod network;
mod page;
mod pdf;
pub mod pixeldiff;
pub mod redaction;
mod recording;
mod screencast;
mod screenshot;
mod state;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod unit_tests;

pub fn tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(screenshot::ScreenshotTool),
        Arc::new(screenshot::ScreenshotDiffTool),
        Arc::new(pdf::PdfTool),
        Arc::new(network::NetworkTool),
        Arc::new(console::ConsoleTool),
        Arc::new(recording::RecordingTool),
    ]
}



/// Runs a tool body, turning `UserError`s and CDP errors into error results the agent sees.
pub(crate) async fn respond(result: anyhow::Result<ToolOutput>) -> anyhow::Result<ToolOutput> {
    match result {
        Ok(output) => Ok(output),
        Err(error) => Ok(ToolOutput::error(format!("{error:#}"))),
    }
}

pub(crate) fn json_output(value: &impl Serialize) -> anyhow::Result<ToolOutput> {
    Ok(ToolOutput::text(serde_json::to_string(value)?))
}

pub(crate) fn arg_str<'a>(args: &'a Value, name: &str) -> anyhow::Result<Option<&'a str>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => bail_user!("{name} must be a string"),
    }
}

pub(crate) fn arg_bool(args: &Value, name: &str) -> anyhow::Result<Option<bool>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => bail_user!("{name} must be a boolean"),
    }
}

pub(crate) fn arg_f64(args: &Value, name: &str) -> anyhow::Result<Option<f64>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => Ok(number.as_f64()),
        Some(_) => bail_user!("{name} must be a number"),
    }
}

/// An integer argument within `min..=max`.
pub(crate) fn arg_int(args: &Value, name: &str, min: i64, max: i64) -> anyhow::Result<Option<i64>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if (min..=max).contains(&value) => Ok(Some(value)),
            _ => bail_user!("{name} must be an integer from {min} to {max}"),
        },
        Some(_) => bail_user!("{name} must be an integer from {min} to {max}"),
    }
}

pub(crate) fn arg_action<'a>(args: &'a Value, actions: &[&str]) -> anyhow::Result<&'a str> {
    match arg_str(args, "action")? {
        Some(action) if actions.contains(&action) => Ok(action),
        _ => bail_user!("action must be one of: {}", actions.join(", ")),
    }
}

/// The tab a call targets (`tab` is required).
pub(crate) fn target_tab(args: &Value) -> anyhow::Result<browse_core::TabId> {
    browse_core::require_tab(args).map_err(|error| anyhow::Error::new(UserError(error.to_string())))
}

pub(crate) fn tab_schema() -> Value {
    browse_core::tab_schema()
}


