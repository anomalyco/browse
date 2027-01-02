//! The Labs feature `pageInResults`: `navigate` and the input tools return `page`, the outline with refs of a new
//! document or else only the lines that changed since the last outline, so the agent needn't call `snapshot` after
//! them; and an error about the target (no match, several matches, covered, hidden, stale) ends with the page's
//! outline, in `execute` too. These reads never replace the diff/delta baseline, never give an existing ref to
//! another element, show no field values or frame content, and skip read-only, lent and handed-off tabs.

use std::future::Future;
use std::time::Duration;

use browse_core::{Content, TabId, ToolContext, ToolOutput};
use serde_json::{Value, json};

use crate::snapshot::{self, PageRead, RenderedEntry};
use crate::target;
use crate::tools::open;

/// The Labs feature this belongs to (`browse_relay::settings::LABS`).
pub(crate) const LAB: &str = browse_core::features_gen::LAB_PAGE_IN_RESULTS;

/// The tools whose results carry `page`.
const TOOLS: &[&str] = &["navigate", "click", "fill", "type", "press", "select", "hover", "drag", "upload"];

/// How long the read may take after an action, and after a navigation (or for a failed call's outline).
const ACTION_BUDGET: Duration = Duration::from_millis(300);
const NAVIGATION_BUDGET: Duration = Duration::from_secs(1);

/// The most characters of outline a result carries.
pub const MAX_CHARS: usize = 3_000;

/// What separates a failed call's message from the page's outline.
pub const MISS_HEADING: &str = "\n\nThe page now (use these refs; no need to call snapshot):\n";

tokio::task_local! {
    static IN_SCRIPT: String;
}

/// Runs a tool call made by an `execute` script: its results carry no `page` (the script reads what it needs), only
/// a target error gets the outline, for the script's own error. Also exposes the running sub-tool name to the host.
pub async fn in_script<F: Future>(tool: &str, call: F) -> F::Output {
    IN_SCRIPT.scope(tool.to_string(), call).await
}

/// Calls `f` with the name of the sub-tool an `execute` script is currently running on this task, if any.
pub fn with_script_tool<R>(f: impl FnOnce(&str) -> R) -> Option<R> {
    IN_SCRIPT.try_with(|name| f(name)).ok()
}

fn running_in_script() -> bool {
    IN_SCRIPT.try_with(|_| ()).is_ok()
}

/// A failed call's message and the outline that ends it, when it has one.
pub fn split(message: &str) -> Option<(&str, &str)> {
    message.find(MISS_HEADING).map(|at| (&message[..at], &message[at..]))
}

/// A failed call's message without any appended recovery snapshot (page outline or stale-ref snapshot), for logging.
pub fn strip_error_snapshot(message: &str) -> &str {
    let end = [MISS_HEADING, crate::stale::HEADING]
        .into_iter()
        .filter_map(|heading| message.find(heading))
        .min()
        .unwrap_or(message.len());
    &message[..end]
}

/// Adds `page` to a successful result of `navigate` or an input tool, when the lab is on for its tab.
pub(crate) async fn with_page(ctx: &ToolContext, name: &str, args: &Value, mut output: ToolOutput) -> ToolOutput {
    if !TOOLS.contains(&name) || output.is_error || running_in_script() {
        return output;
    }
    let Some(Content::Text { text }) = output.content.first() else { return output };
    let Ok(Value::Object(mut result)) = serde_json::from_str::<Value>(text) else { return output };
    // A navigation still loading, a dialog that pauses the page or a crashed tab: there is nothing to read yet.
    if ["pending", "dialog", "crashed"].iter().any(|key| result.contains_key(*key)) {
        return output;
    }
    let Some(tab) = result.get("tab").and_then(Value::as_i64).or_else(|| args.get("tab").and_then(|t| ctx.browser.resolve_tab(t).ok())) else {
        return output;
    };
    if !eligible(ctx, tab).await {
        return output;
    }
    let navigated = name == "navigate" || result.get("navigated") == Some(&json!(true));
    let budget = if navigated { NAVIGATION_BUDGET } else { ACTION_BUDGET };
    let page = match read(ctx, tab, PageRead::Changes, budget).await {
        Read::Text(text) if text.trim().is_empty() => return output,
        Read::Text(text) => cut(&text),
        Read::Slow => format!("not read: the page took longer than {} ms; call snapshot to see it", budget.as_millis()),
        Read::Failed => return output,
    };
    result.insert("page".into(), json!(page));
    let value = Value::Object(result);
    output.content[0] = Content::Text { text: serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()) };
    output
}

/// The outline to end a failed call's message with: None while the lab is off, for errors that aren't about the
/// target, or when the page can't be read in time.
pub(crate) async fn on_miss(ctx: &ToolContext, args: &Value, error: &anyhow::Error) -> Option<String> {
    if !target::is_target_miss(error) {
        return None;
    }
    let tab = ctx.browser.resolve_tab(args.get("tab")?).ok()?;
    if !eligible(ctx, tab).await {
        return None;
    }
    match read(ctx, tab, PageRead::Full, NAVIGATION_BUDGET).await {
        Read::Text(text) => Some(format!("{MISS_HEADING}{}", cut(&text))),
        Read::Slow | Read::Failed => None,
    }
}

/// Whether the lab is on for the tab and the tab is the agent's own to read: not read-only, not lent by the user,
/// and no handoff waiting on the user in it.
async fn eligible(ctx: &ToolContext, tab: TabId) -> bool {
    if !ctx.browser.lab_enabled(tab, LAB).await || ctx.browser.read_only(tab).await || ctx.browser.check_input(tab, "page").await.is_err() {
        return false;
    }
    ctx.browser.tabs().await.is_ok_and(|tabs| !tabs.iter().any(|t| t.tab == tab && t.lent))
}

enum Read {
    Text(String),
    Slow,
    Failed,
}

async fn read(ctx: &ToolContext, tab: TabId, mode: PageRead, budget: Duration) -> Read {
    let mut options = snapshot::Options::from_args(&json!({ "timeout": budget.as_millis() as u64, "frames": false }));
    options.page = mode;
    let read = tokio::time::timeout(budget + Duration::from_millis(200), async {
        let c = open(ctx, &json!({ "tab": tab })).await?;
        let text = snapshot::snapshot(&c.page, &c.tab_state, &options).await;
        c.page.release().await;
        text
    })
    .await;
    match read {
        Err(_) => Read::Slow,
        Ok(Ok(text)) => Read::Text(text),
        Ok(Err(error)) if error.to_string().contains("timed out") => Read::Slow,
        Ok(Err(_)) => Read::Failed,
    }
}

/// A page read's text: the whole outline without an earlier one to compare with, else only the changed lines (empty
/// when nothing changed). Notes and frame content are left out of the comparison, and field values out of both.
pub(crate) fn render(notes: &[String], lines: &[String], previous: Option<Vec<RenderedEntry>>, current: &[RenderedEntry]) -> String {
    let Some(previous) = previous else {
        let all: Vec<&str> = notes.iter().chain(lines).map(String::as_str).collect();
        return if all.is_empty() { "(the page has nothing to show)".into() } else { all.join("\n") };
    };
    let compared = |entry: &RenderedEntry| entry.frame_key.is_none() && !entry.prefix.trim_start().starts_with("- ...");
    let previous: Vec<RenderedEntry> = previous
        .into_iter()
        .filter(compared)
        .map(|entry| RenderedEntry { details: entry.details.as_deref().map(without_values).filter(|d| !d.is_empty()), ..entry })
        .collect();
    let current: Vec<RenderedEntry> = current.iter().filter(|e| compared(e)).cloned().collect();
    snapshot::diff_lines(&previous, &current).0.join("\n")
}

/// Whether an earlier outline shows the page the way a page read does (the same options, frames aside), so the read
/// can show only what changed.
pub(crate) fn same_view(earlier: &str, read: &str) -> bool {
    let view = |signature: &str| {
        let mut value: Value = serde_json::from_str(signature).unwrap_or(Value::Null);
        if let Some(map) = value.as_object_mut() {
            map.remove("frames");
        }
        value
    };
    view(earlier) == view(read)
}

/// A line's details without field values (`value="..."`, `selected="..."`).
pub(crate) fn without_values(details: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut rest = details;
    while !rest.is_empty() {
        rest = rest.trim_start();
        let quoted = ["value=\"", "selected=\""].iter().find(|p| rest.starts_with(**p));
        let end = match quoted {
            Some(prefix) => {
                // The closing quote is the first one not escaped with a backslash.
                let body = &rest[prefix.len()..];
                let mut escaped = false;
                let close = body.char_indices().find(|&(_, c)| {
                    let done = c == '"' && !escaped;
                    escaped = c == '\\' && !escaped;
                    done
                });
                let end = close.map(|(i, _)| prefix.len() + i + 1).unwrap_or(rest.len());
                rest = &rest[end..];
                continue;
            }
            None => rest.find(' ').unwrap_or(rest.len()),
        };
        if end > 0 {
            kept.push(rest[..end].to_string());
        }
        rest = &rest[end..];
    }
    kept.join(" ")
}

/// The outline cut to [MAX_CHARS] at a line break, saying so.
fn cut(text: &str) -> String {
    if text.chars().count() <= MAX_CHARS {
        return text.to_string();
    }
    let mut out = String::new();
    for line in text.lines() {
        if out.chars().count() + line.chars().count() + 1 > MAX_CHARS {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if out.is_empty() {
        out = text.chars().take(MAX_CHARS).collect::<String>() + "\n";
    }
    out + &format!("- ... cut at {MAX_CHARS} characters; call snapshot for the rest")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(prefix: &str, details: Option<&str>) -> RenderedEntry {
        RenderedEntry { prefix: prefix.into(), details: details.map(str::to_string), ..Default::default() }
    }

    #[test]
    fn field_values_are_left_out() {
        assert_eq!(without_values(r#"readonly value="a \"b\" c" disabled"#), "readonly disabled");
        assert_eq!(without_values(r#"selected="One" 3 options"#), "3 options");
        assert_eq!(without_values("checked"), "checked");
        assert_eq!(without_values(r#"value="x""#), "");
    }

    #[test]
    fn a_new_document_gets_the_outline_and_a_known_one_only_what_changed() {
        let lines = vec!["- button \"Go\" [ref=e1]".to_string()];
        assert_eq!(render(&[], &lines, None, &[]), lines[0]);
        assert_eq!(render(&[], &[], None, &[]), "(the page has nothing to show)");
        let before = vec![entry("- heading \"Hi\"", None), entry("- textbox \"Code\"", Some(r#"readonly value="secret""#))];
        let same = vec![entry("- heading \"Hi\"", None), entry("- textbox \"Code\"", Some("readonly"))];
        assert_eq!(render(&[], &[], Some(before.clone()), &same), "");
        let more = vec![entry("- heading \"Hi\"", None), entry("- textbox \"Code\"", Some("readonly")), entry("- dialog \"Saved\"", None)];
        let changes = render(&[], &[], Some(before), &more);
        assert!(changes.contains("+ dialog \"Saved\"") && !changes.contains("secret"), "{changes}");
    }

    #[test]
    fn a_view_ignores_frames_only() {
        assert!(same_view(r#"{"compact":true,"frames":true}"#, r#"{"compact":true,"frames":false}"#));
        assert!(!same_view(r#"{"compact":false,"frames":false}"#, r#"{"compact":true,"frames":false}"#));
    }

    #[test]
    fn long_outlines_are_cut_at_a_line() {
        let text = (0..400).map(|i| format!("- button \"Item {i}\" [ref=e{i}]")).collect::<Vec<_>>().join("\n");
        let cut = cut(&text);
        assert!(cut.chars().count() <= MAX_CHARS + 80, "{}", cut.len());
        assert!(cut.ends_with("call snapshot for the rest"));
        assert!(cut.lines().rev().nth(1).unwrap().ends_with(']'));
        assert_eq!(super::cut("short"), "short");
    }

    #[test]
    fn a_miss_outline_splits_off() {
        let message = format!("No element matches selector \"#go\"{MISS_HEADING}- button \"Go\" [ref=e1]");
        let (head, page) = split(&message).unwrap();
        assert_eq!(head, "No element matches selector \"#go\"");
        assert!(page.ends_with("[ref=e1]"));
        assert!(split("plain error").is_none());
    }

    #[test]
    fn strip_error_snapshot_removes_outline_and_stale_snapshots() {
        assert_eq!(strip_error_snapshot("plain error"), "plain error");
        let with_outline = format!("No match{MISS_HEADING}- textbox \"Secret\" [ref=e1]");
        assert_eq!(strip_error_snapshot(&with_outline), "No match");
        let with_stale = format!("Ref e1 is stale{}- button \"Pay\" [ref=e2]", crate::stale::HEADING);
        assert_eq!(strip_error_snapshot(&with_stale), "Ref e1 is stale");
        let both = format!("Err{}- a{MISS_HEADING}- b", crate::stale::HEADING);
        assert_eq!(strip_error_snapshot(&both), "Err");
    }
}
