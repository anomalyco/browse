//! Snapshots (cli/src/snapshot.ts and cli/src/snapshot/**): the compact capture with persistent refs, iframe
//! content nested under its iframe line, diff and delta against the previous snapshot, find with context, and
//! Playwright's AI-mode aria snapshot.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::page::{Element, ElementOr, TabPage, is_stale, v};
use crate::settle;
use crate::state::{AriaRefs, Baseline, PageTab, RefTarget};
use crate::target;

pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const RETRY_DELAY: Duration = Duration::from_millis(25);
/// Time reserved inside the snapshot deadline for re-capturing after a `needs_settle` wait.
const RECAPTURE_RESERVE: Duration = Duration::from_millis(250);
/// Retries a capture makes after its frame is gone from the page's frames, before giving up.
const MAX_GONE_RETRIES: u32 = 8;
/// Iframe documents captured per snapshot: room for a checkout with a payment and a 3-D Secure frame.
pub const MAX_FRAMES: usize = 8;
/// Frames nested in frames.
pub const MAX_FRAME_DEPTH: usize = 3;
/// One frame gets at least this long, even when many frames share a short deadline.
const MAX_FRAME_TIMEOUT_MS: u64 = 1_000;
/// Candidates a find snapshot looks through, in the page and in each iframe: find matches before maxItems applies, so
/// it looks much further than the lines a snapshot shows.
const MAX_FIND_CANDIDATES: i64 = 20_000;
const MAX_FIND_CANDIDATES_CHILD: i64 = 5_000;
/// In the error of a command the debugger detached under, which the extension didn't send again because it may have
/// run (INTERRUPTED_COMMAND in the extension's wire.ts). A capture only reads the page, so it can go again.
#[cfg(test)]
pub(crate) const INTERRUPTED_COMMAND: &str = "was cut off when another extension's UI took the debugger";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub depth: i64,
    pub base_depth: Option<i64>,
    pub key: Option<String>,
    pub parent_keys: Option<Vec<String>>,
    pub role: String,
    pub name: String,
    /// `name` is a stand-in (the role, or "List" for a list), not the element's own, so the line shows none.
    #[serde(default)]
    pub unnamed: bool,
    pub identity_name: Option<String>,
    pub details: Option<String>,
    pub selector: Option<String>,
    pub selector_role: Option<String>,
    #[serde(default)]
    pub iframe: bool,
    #[serde(default)]
    pub root: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Capture {
    pub entries: Vec<Entry>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub needs_settle: bool,
    #[serde(default)]
    pub notes: Vec<String>,
    /// The DOM epoch (`helpers.domQuiet`) the capture ran at.
    #[serde(default)]
    pub epoch: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RenderedEntry {
    pub prefix: String,
    pub details: Option<String>,
    pub selector: Option<String>,
    pub role: Option<String>,
    pub identity_name: Option<String>,
    pub ref_id: Option<String>,
    pub frame_key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub within: Option<String>,
    pub interactive: bool,
    pub compact: bool,
    pub diff: bool,
    pub delta: bool,
    pub find: Option<String>,
    pub context: Option<i64>,
    pub depth: i64,
    pub max_items: i64,
    pub timeout_ms: u64,
    pub frames: bool,
    pub aria: bool,
    /// A read for a tool result's `page` (Labs `pageInResults`), not a snapshot call. See [PageRead].
    pub page: PageRead,
}

/// How a `page` read differs from a snapshot: it never replaces the diff/delta baseline or forgets refs (its own
/// refs merge into the registry), shows no field values, and with `Changes` returns only the lines that changed
/// since the last outline the agent saw (empty when nothing did).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PageRead {
    #[default]
    Off,
    Changes,
    Full,
}

impl Options {
    pub fn from_args(args: &Value) -> Options {
        let int = |key: &str| args.get(key).and_then(Value::as_f64).map(|n| n.floor() as i64);
        Options {
            within: args.get("within").and_then(Value::as_str).map(str::to_string),
            interactive: args.get("interactive").and_then(Value::as_bool).unwrap_or(false),
            compact: args.get("compact").and_then(Value::as_bool).unwrap_or(true),
            diff: args.get("diff").and_then(Value::as_bool).unwrap_or(false),
            delta: args.get("delta").and_then(Value::as_bool).unwrap_or(false),
            find: args.get("find").and_then(Value::as_str).map(str::to_string),
            context: int("context"),
            depth: int("depth").unwrap_or(10).clamp(1, 16),
            max_items: int("maxItems").unwrap_or(80).clamp(1, 200),
            timeout_ms: args.get("timeout").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT_MS).max(100),
            frames: args.get("frames").and_then(Value::as_bool).unwrap_or(true),
            aria: args.get("mode").and_then(Value::as_str) == Some("aria"),
            page: PageRead::Off,
        }
    }
}

#[derive(Debug, Clone)]
struct Settings {
    compact: bool,
    expand_navigation: bool,
    depth: i64,
    interactive: bool,
    max_candidates: i64,
    max_items: i64,
    root_selector: Option<String>,
    root_role: Option<String>,
    root_name: Option<String>,
    report_root_fallback: bool,
    /// Every candidate in page order instead of the first maxItems, for find to match over.
    find_all: bool,
    /// A child frame's notes are printed only when it has no lines, so a capture with lines skips the text note's walk
    /// and geometry reads.
    discard_notes: bool,
}

impl Settings {
    fn to_json(&self) -> Value {
        let mut value = json!({
            "compact": self.compact,
            "expandNavigation": self.expand_navigation,
            "depth": self.depth,
            "interactive": self.interactive,
            "maxCandidates": self.max_candidates,
            "maxItems": self.max_items,
            "rootSelector": self.root_selector,
            "rootRole": self.root_role,
            "rootName": self.root_name,
        });
        if self.report_root_fallback {
            value["reportRootFallback"] = json!(true);
        }
        if self.find_all {
            value["findAll"] = json!(true);
        }
        if self.discard_notes {
            value["discardNotes"] = json!(true);
        }
        value
    }

    /// A child document keeps the parent's presentation choices, never its root scope, and a bounded budget.
    fn child(&self, iframe_depth: i64) -> Settings {
        Settings {
            compact: self.compact,
            expand_navigation: self.expand_navigation,
            depth: (self.depth - iframe_depth - 1).max(1),
            interactive: self.interactive,
            max_candidates: if self.find_all { MAX_FIND_CANDIDATES_CHILD } else { (self.max_items * 20).max(200) },
            max_items: self.max_items,
            root_selector: None,
            root_role: None,
            root_name: None,
            report_root_fallback: false,
            find_all: self.find_all,
            discard_notes: true,
        }
    }
}

fn escape_name(name: &str) -> String {
    name.replace('\\', "\\\\").replace('"', "\\\"")
}

struct RenderedCapture {
    entries: Vec<RenderedEntry>,
    depths: Vec<i64>,
}

/// Turn a capture's entries into output lines, resolving structural parents to indentation.
fn render_capture(capture: &Capture) -> RenderedCapture {
    let by_key: HashMap<&str, usize> = capture.entries.iter().enumerate().filter_map(|(i, e)| e.key.as_deref().map(|k| (k, i))).collect();
    let mut cache: HashMap<usize, i64> = HashMap::new();
    // `floor` is (root index, the least depth below it): an entry with no listed parent sits under the root, and the
    // floor is applied before caching so its descendants indent from the raised depth, not beside it.
    fn resolved(index: usize, capture: &Capture, by_key: &HashMap<&str, usize>, cache: &mut HashMap<usize, i64>, floor: Option<(usize, i64)>, guard: usize) -> i64 {
        if let Some(depth) = cache.get(&index) {
            return *depth;
        }
        let entry = &capture.entries[index];
        let parent = entry.parent_keys.as_ref().and_then(|keys| keys.iter().find_map(|k| by_key.get(k.as_str()).copied()));
        let depth = match parent {
            Some(parent) if guard < 64 && parent != index => resolved(parent, capture, by_key, cache, floor, guard + 1) + 1,
            _ => {
                let base = entry.base_depth.unwrap_or(entry.depth);
                match floor {
                    Some((root, least)) if root != index => base.max(least),
                    _ => base,
                }
            }
        };
        cache.insert(index, depth);
        depth
    }
    // The root is rendered as an entry of its own (a modal dialog, a within table); everything else sits at least one
    // level below it, while keeping the heading depth it already has.
    let root = capture.entries.iter().position(|e| e.root);
    let floor = root.map(|r| (r, resolved(r, capture, &by_key, &mut cache, None, 0) + 1));
    let depths: Vec<i64> = (0..capture.entries.len())
        .map(|i| {
            let depth = resolved(i, capture, &by_key, &mut cache, floor, 0);
            match floor {
                Some((r, least)) if r != i => depth.max(least),
                _ => depth,
            }
        })
        .collect();
    let offset = depths.iter().copied().min().unwrap_or(0);
    let depths: Vec<i64> = depths.iter().map(|d| (d - offset).max(0)).collect();
    let entries = capture
        .entries
        .iter()
        .zip(&depths)
        .map(|(entry, depth)| RenderedEntry {
            prefix: if entry.unnamed {
                format!("{}- {}", "  ".repeat(*depth as usize), entry.role)
            } else {
                format!("{}- {} \"{}\"", "  ".repeat(*depth as usize), entry.role, escape_name(&entry.name))
            },
            details: entry.details.clone(),
            selector: entry.selector.clone(),
            role: entry.selector.as_ref().map(|_| entry.selector_role.clone().unwrap_or_else(|| entry.role.clone())),
            identity_name: entry.identity_name.clone(),
            ref_id: None,
            frame_key: None,
        })
        .collect();
    RenderedCapture { entries, depths }
}

pub fn ref_identity(entry: &RenderedEntry) -> Option<String> {
    let selector = entry.selector.as_ref()?;
    let role = entry.role.as_ref()?;
    Some(json!([selector, role, entry.identity_name, entry.frame_key]).to_string())
}

pub fn format_line(entry: &RenderedEntry, id: Option<&str>) -> String {
    let parts: Vec<String> = [id.map(|id| format!("ref={id}")), entry.details.clone()].into_iter().flatten().filter(|s| !s.is_empty()).collect();
    let suffix = parts.join(" ");
    if suffix.is_empty() { entry.prefix.clone() } else { format!("{} [{}]", entry.prefix, suffix) }
}

pub fn format_diff_line(marker: char, entry: &RenderedEntry, id: Option<&str>) -> String {
    let line = format_line(entry, id);
    let indent_len = line.len() - line.trim_start().len();
    let (indent, rest) = line.split_at(indent_len);
    match rest.strip_prefix("- ") {
        Some(body) => format!("{marker} {indent}{body}"),
        None => format!("{marker} {line}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DiffOp {
    Unchanged(RenderedEntry),
    Removed(RenderedEntry),
    Added(RenderedEntry),
}

pub fn diff_entries(previous: &[RenderedEntry], current: &[RenderedEntry]) -> Vec<DiffOp> {
    let prev: Vec<String> = previous.iter().map(|e| format_line(e, None)).collect();
    let curr: Vec<String> = current.iter().map(|e| format_line(e, None)).collect();
    let (n, m) = (prev.len(), curr.len());
    let mut lengths = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lengths[i][j] = if prev[i] == curr[j] { lengths[i + 1][j + 1] + 1 } else { lengths[i + 1][j].max(lengths[i][j + 1]) };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && prev[i] == curr[j] {
            ops.push(DiffOp::Unchanged(current[j].clone()));
            i += 1;
            j += 1;
        } else if i < n && (j >= m || lengths[i + 1][j] >= lengths[i][j + 1]) {
            ops.push(DiffOp::Removed(previous[i].clone()));
            i += 1;
        } else {
            ops.push(DiffOp::Added(current[j].clone()));
            j += 1;
        }
    }
    ops
}

/// The changed lines of a diff, and how many entries were added, removed and unchanged. A changed table row is
/// preceded by its table's header row, unmarked, when the header itself didn't change, so its values keep their
/// column names.
pub(crate) fn diff_lines(previous: &[RenderedEntry], current: &[RenderedEntry]) -> (Vec<String>, usize, usize, usize) {
    let ops = diff_entries(previous, current);
    let prefixes = |entries: &[RenderedEntry]| entries.iter().map(|e| e.prefix.clone()).collect::<Vec<_>>();
    let (prev, curr) = (prefixes(previous), prefixes(current));
    let (mut changed_prev, mut changed_curr) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    let (mut i, mut j) = (0, 0);
    for op in &ops {
        match op {
            DiffOp::Unchanged(_) => (i, j) = (i + 1, j + 1),
            DiffOp::Removed(_) => {
                changed_prev.insert(i);
                i += 1;
            }
            DiffOp::Added(_) => {
                changed_curr.insert(j);
                j += 1;
            }
        }
    }
    let mut lines = Vec::new();
    let mut headers = std::collections::HashSet::new();
    let (mut added, mut removed, mut unchanged) = (0, 0, 0);
    let (mut i, mut j) = (0, 0);
    for op in ops {
        let header = match &op {
            DiffOp::Removed(_) => table_header(&prev, i).filter(|h| !changed_prev.contains(h)).map(|h| &previous[h]),
            DiffOp::Added(_) => table_header(&curr, j).filter(|h| !changed_curr.contains(h)).map(|h| &current[h]),
            DiffOp::Unchanged(_) => None,
        };
        if let Some(header) = header
            && headers.insert(header.prefix.clone())
        {
            lines.push(format_diff_line(' ', header, None));
        }
        match op {
            DiffOp::Unchanged(_) => {
                unchanged += 1;
                (i, j) = (i + 1, j + 1);
            }
            DiffOp::Removed(entry) => {
                removed += 1;
                i += 1;
                lines.push(format_diff_line('-', &entry, None));
            }
            DiffOp::Added(entry) => {
                added += 1;
                j += 1;
                lines.push(format_diff_line('+', &entry, entry.ref_id.as_deref()));
            }
        }
    }
    (lines, added, removed, unchanged)
}

enum Query {
    Text(String),
    Regex(regex_lite::Regex, String),
}

fn parse_query(query: &str) -> Result<Query> {
    if query.len() > 2 && query.starts_with('/')
        && let Some(end) = query.rfind('/')
            && end > 0 {
                let pattern = &query[1..end];
                let flags = &query[end + 1..];
                if flags.chars().all(|c| "gimsuy".contains(c)) {
                    let mut prefix = String::new();
                    if flags.contains('i') {
                        prefix.push_str("(?i)");
                    }
                    let regex = regex_lite::Regex::new(&format!("{prefix}{pattern}")).map_err(|e| anyhow!("Invalid find pattern {query}: {e}"))?;
                    return Ok(Query::Regex(regex, query.to_string()));
                }
            }
    Ok(Query::Text(query.to_string()))
}

/// The lines matching `query` with `context` lines around them.
pub fn find_lines(lines: &[String], query: &str, context: Option<i64>) -> Result<String> {
    Ok(find_some_lines(lines, query, context, None)?.0)
}

/// The first `max_matches` (or all) lines matching `query`, with `context` lines around each and a table row's header
/// row, and which lines those are.
fn find_some_lines(lines: &[String], query: &str, context: Option<i64>, max_matches: Option<usize>) -> Result<(String, std::collections::BTreeSet<usize>)> {
    let context = context.unwrap_or(2).clamp(0, 10) as usize;
    let parsed = parse_query(query)?;
    let matches: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| match &parsed {
            Query::Text(text) => line.to_lowercase().contains(&text.to_lowercase()),
            Query::Regex(regex, _) => regex.is_match(line),
        })
        .map(|(i, _)| i)
        .collect();
    if matches.is_empty() {
        let shown = match &parsed {
            // A | in plain text is literal, so "a|b" looks for that exact text.
            Query::Text(text) if text.contains('|') && !text.contains(" | ") => format!("{} (literal text; wrap it in /.../i for a regex)", serde_json::to_string(text).unwrap()),
            Query::Text(text) => serde_json::to_string(text).unwrap(),
            Query::Regex(_, source) => source.clone(),
        };
        return Ok((format!("No snapshot lines matched {shown}."), Default::default()));
    }
    let shown = &matches[..matches.len().min(max_matches.unwrap_or(usize::MAX).max(1))];
    let mut included = std::collections::BTreeSet::new();
    for &index in shown {
        let start = index.saturating_sub(context);
        let end = (index + context).min(lines.len() - 1);
        included.extend(start..=end);
        included.extend(table_header(lines, index));
    }
    let plural = if matches.len() == 1 { "line" } else { "lines" };
    let mut output = vec![if shown.len() < matches.len() {
        format!("{} matching snapshot {plural}, the first {} shown (maxItems); narrow find or raise maxItems for the rest:", matches.len(), shown.len())
    } else {
        format!("{} matching snapshot {plural}:", matches.len())
    }];
    let mut previous: Option<usize> = None;
    for &index in &included {
        if previous.map(|p| index > p + 1).unwrap_or(true) {
            output.push("...".into());
        }
        output.push(lines[index].clone());
        previous = Some(index);
    }
    Ok((output.join("\n"), included))
}

/// For a table row line, the line of its table's first row: the header row, whose cells name the row's values.
fn table_header(lines: &[String], index: usize) -> Option<usize> {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let line = &lines[index];
    if !line.trim_start().starts_with("- row \"") {
        return None;
    }
    let depth = indent(line);
    let table = (0..index).rev().find(|&i| indent(&lines[i]) < depth)?;
    let table_line = lines[table].trim_start();
    if table_line != "- table" && !table_line.starts_with("- table ") {
        return None;
    }
    let first = table + 1;
    (first < index && indent(&lines[first]) == depth && lines[first].trim_start().starts_with("- row \"")).then_some(first)
}

struct FrameNode {
    frame: Option<String>,
    capture: Capture,
    children: HashMap<usize, FrameNode>,
    note: Option<String>,
    generation: u64,
}

impl FrameNode {
    fn note(note: String) -> FrameNode {
        FrameNode { frame: None, capture: Capture::default(), children: HashMap::new(), note: Some(note), generation: 0 }
    }

    fn count(&self) -> usize {
        1 + self.children.values().map(FrameNode::count).sum::<usize>()
    }
}

struct Budget {
    frames: usize,
    items: i64,
    skipped_budget: usize,
    skipped_deadline: usize,
    skipped_items: usize,
}

fn frame_timeout(remaining: u64, frames_left: usize) -> u64 {
    remaining.min(MAX_FRAME_TIMEOUT_MS.max(remaining / frames_left.max(1) as u64))
}

fn frame_skip_note(count: usize, reason: &str) -> String {
    format!("- ... {count} iframe {} not captured ({reason})", if count == 1 { "content" } else { "contents" })
}

fn frame_failure_note(error: &str) -> &'static str {
    if error.contains("navigated or re-rendered") || error.contains("frame is gone") || error.contains("tab is gone") {
        "the frame changed while capturing"
    } else if error.contains("timed out") || error.contains("Timeout") {
        "the frame did not answer in time"
    } else {
        "the frame could not be read"
    }
}

fn ms_left(deadline: Instant) -> u64 {
    deadline.saturating_duration_since(Instant::now()).as_millis() as u64
}

async fn with_deadline<T>(deadline: Instant, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)), future).await {
        Ok(result) => result,
        Err(_) => bail!("timed out"),
    }
}

async fn capture_frames<'a>(
    page: &'a Arc<TabPage>,
    frame: &'a str,
    entries: &'a [Entry],
    settings: &'a Settings,
    deadline: Instant,
    budget: &'a mut Budget,
    depth: usize,
) -> HashMap<usize, FrameNode> {
    let mut frames = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(selector) = entry.selector.as_ref().filter(|_| entry.iframe) else { continue };
        if depth > MAX_FRAME_DEPTH {
            frames.insert(index, FrameNode::note(format!("content not captured (frames nested deeper than {MAX_FRAME_DEPTH})")));
            continue;
        }
        if budget.frames == 0 {
            budget.skipped_budget += 1;
            continue;
        }
        if budget.items <= 0 {
            budget.skipped_items += 1;
            continue;
        }
        let remaining = ms_left(deadline);
        if remaining == 0 {
            budget.skipped_deadline += 1;
            continue;
        }
        let ahead = entries[index..].iter().filter(|e| e.iframe && e.selector.is_some()).count();
        let timeout = frame_timeout(remaining, budget.frames.min(ahead));
        let frame_deadline = deadline.min(Instant::now() + Duration::from_millis(timeout));
        budget.frames -= 1;
        let child = with_deadline(frame_deadline, async {
            let found = page.call_element_result(frame, "first", vec![v(selector)], selector.contains(" >> ")).await?;
            match found {
                ElementOr::Element(element) => page.content_frame(&element, Duration::from_millis(timeout)).await,
                ElementOr::Status(_) => bail!("gone"),
            }
        })
        .await;
        let Ok(child) = child else {
            frames.insert(index, FrameNode::note("content not captured (the iframe is gone or has no frame attached)".into()));
            continue;
        };
        let generation = page.frame(&child).map(|f| f.generation).unwrap_or(0);
        let child_settings = settings.child(entry.depth);
        let captured = with_deadline(frame_deadline, async {
            let value = page.call_value(&child, "capture", vec![v(child_settings.to_json())], false).await?;
            serde_json::from_value::<Capture>(value).map_err(|e| anyhow!("unexpected capture result: {e}"))
        })
        .await;
        match captured {
            Ok(capture) => {
                budget.items = (budget.items - capture.entries.len() as i64).max(0);
                let children = Box::pin(capture_frames(page, &child, &capture.entries, &child_settings, frame_deadline, budget, depth + 1)).await;
                frames.insert(index, FrameNode { frame: Some(child), capture, children, note: None, generation });
            }
            Err(error) => {
                frames.insert(
                    index,
                    FrameNode { frame: Some(child), capture: Capture::default(), children: HashMap::new(), note: Some(format!("content not captured ({})", frame_failure_note(&error.to_string()))), generation },
                );
            }
        }
    }
    frames
}

struct Scope {
    frame: String,
    /// True when the snapshot targets the main frame, so capture follows it if its id changes after a reattach.
    follows_main: bool,
    settings_root: Option<(String, Option<String>, Option<String>)>,
    report_fallback: bool,
    signature: Value,
    /// The frame of a ref root and its generation, so refs registered under it stay bound to that document.
    owner_generation: u64,
    /// A ref root: its id, captured from the element the ref resolves to.
    ref_root: Option<String>,
}

async fn resolve_scope(page: &Arc<TabPage>, tab_state: &PageTab, options: &Options) -> Result<Scope> {
    let main = page.main_frame();
    let main_generation = page.frame(&main).map(|f| f.generation).unwrap_or(0);
    let Some(within) = options.within.as_ref().map(|w| w.trim().to_string()).filter(|w| !w.is_empty()) else {
        return Ok(Scope { frame: main, follows_main: true, settings_root: None, report_fallback: false, signature: json!({ "kind": "page" }), owner_generation: main_generation, ref_root: None });
    };
    if target::is_compact_ref(&within) {
        let id = within.strip_prefix('@').unwrap_or(&within).to_string();
        let refs = tab_state.refs.lock().unwrap();
        if refs.tab != Some(page.tab()) || refs.document != Some(main_generation) {
            bail!("Snapshot refs are stale after a page change; call snapshot again");
        }
        let target = refs.selectors.get(&id).cloned().ok_or_else(|| anyhow!("Unknown snapshot ref: {within}; call snapshot to get current refs"))?;
        let follows_main = target.frame.is_none();
        let (frame, generation) = match &target.frame {
            Some((frame, generation)) => {
                if page.frame(frame).map(|f| f.generation) != Some(*generation) {
                    bail!("Snapshot refs are stale after an iframe navigation or detach; call snapshot again");
                }
                (frame.clone(), *generation)
            }
            None => (main, main_generation),
        };
        return Ok(Scope {
            frame,
            follows_main,
            settings_root: Some((target.selector.clone(), Some(target.role.clone()), target.name.clone())),
            report_fallback: false,
            signature: json!({ "kind": "ref", "selector": target.selector, "role": target.role, "name": target.name }),
            owner_generation: generation,
            ref_root: Some(id),
        });
    }
    if target::parse_aria_ref(&within).is_some() {
        bail!("within takes a snapshot ref like e12 or a selector; aria refs (a12) can't scope a snapshot");
    }
    let parts = target::frame_parts(&within);
    if parts.len() > 1 {
        let (frame, rest) = target::selector_frame(page, &within, Duration::from_millis(options.timeout_ms)).await?;
        let generation = page.frame(&frame).map(|f| f.generation).unwrap_or(0);
        let rest = rest.trim().to_string();
        let root = if rest.is_empty() || rest == "html" || rest == "body" { None } else { Some((target::normalize_selector(&rest), None, None)) };
        return Ok(Scope { report_fallback: root.is_some(), settings_root: root, frame, follows_main: false, signature: json!({ "kind": "selector", "selector": within }), owner_generation: generation, ref_root: None });
    }
    Ok(Scope {
        frame: main,
        follows_main: true,
        settings_root: Some((within.clone(), None, None)),
        report_fallback: true,
        signature: json!({ "kind": "selector", "selector": within }),
        owner_generation: main_generation,
        ref_root: None,
    })
}

/// Captures `scope`; a capture of the main frame follows it when its id changes (the debugger was attached again),
/// recording the frame captured in `captured_frame`. `settle`: this capture may take its own short wait when the page
/// looks unfinished (the settle's first pass).
async fn capture_main(
    page: &Arc<TabPage>,
    scope: &Scope,
    captured_frame: &std::sync::Mutex<String>,
    settings: &Settings,
    deadline: Instant,
    diff: bool,
    settle: bool,
) -> Result<Capture> {
    struct FallbackCapture { main: String, main_gen: Option<u64>, frame: String, frame_gen: Option<u64>, capture: Capture }
    let mut attempts = 0;
    let mut gone = 0;
    let mut fallback: Option<FallbackCapture> = None;
    let frame_changed = |m: &str, m_gen: Option<u64>, f: &str, f_gen: Option<u64>| {
        page.main_frame() != m
            || page.frame(m).map(|info| info.generation) != m_gen
            || page.frame(f).map(|info| info.generation) != f_gen
    };
    loop {
        let main = page.main_frame();
        let frame = if scope.follows_main { main.clone() } else { scope.frame.clone() };
        let start_generation = page.frame(&main).map(|f| f.generation);
        let start_frame_generation = page.frame(&frame).map(|f| f.generation);
        let result = with_deadline(deadline, async {
            let value = match (&scope.ref_root, &scope.settings_root) {
                (Some(id), Some((selector, role, name))) => {
                    let checked_role = role.as_deref().filter(|r| target::aria_role(r)).map(str::to_string);
                    let checked_name = if checked_role.is_some() { name.clone() } else { None };
                    let mut unrooted = settings.clone();
                    unrooted.root_selector = None;
                    unrooted.root_role = None;
                    unrooted.root_name = None;
                    let value = page
                        .call_value(&frame, "captureRef", vec![v(id), v(checked_role), v(checked_name), v(selector), v(unrooted.to_json())], selector.contains(" >> "))
                        .await?;
                    match value["refStatus"].as_str() {
                        Some(status) if status.starts_with("multiple:") => bail!("within {id} now matches several elements; call snapshot again for fresh refs"),
                        Some("hidden") => bail!("within {id}: the element is hidden"),
                        Some(_) => bail!("within {id} no longer matches an element (the page removed or re-rendered it); call snapshot again"),
                        None => value,
                    }
                }
                _ => page.call_value(&frame, "capture", vec![v(settings.to_json())], false).await?,
            };
            serde_json::from_value::<Capture>(value).map_err(|e| anyhow!("unexpected capture result: {e}"))
        })
        .await;
        let navigated = frame_changed(&main, start_generation, &frame, start_frame_generation);
        match result {
            Ok(capture) => {
                if navigated {
                    attempts += 1;
                    if !diff && attempts < 3 && Instant::now() + RETRY_DELAY < deadline {
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    bail!("Page navigated while snapshot was capturing; call snapshot again");
                }
                if capture.needs_settle && settle && !diff && attempts == 0 {
                    let wait_budget = deadline.saturating_duration_since(Instant::now()).saturating_sub(RECAPTURE_RESERVE);
                    if wait_budget >= Duration::from_millis(120) {
                        attempts += 1;
                        let max_wait = wait_budget.min(Duration::from_millis(2_500));
                        let recapture = tokio::time::timeout(wait_budget, settle::wait_needs_settle(page, &frame, capture.epoch, max_wait))
                            .await
                            .unwrap_or(false);
                        if frame_changed(&main, start_generation, &frame, start_frame_generation) {
                            if !diff && attempts < 3 && Instant::now() + RETRY_DELAY < deadline {
                                tokio::time::sleep(RETRY_DELAY).await;
                                continue;
                            }
                            bail!("Page navigated while snapshot was capturing; call snapshot again");
                        }
                        if recapture {
                            fallback = Some(FallbackCapture { main, main_gen: start_generation, frame, frame_gen: start_frame_generation, capture });
                            continue;
                        }
                    }
                }
                *captured_frame.lock().unwrap() = frame;
                return Ok(capture);
            }
            Err(error) => {
                let message = error.to_string();
                if !navigated
                    && (message == "timed out" || Instant::now() >= deadline)
                    && let Some(saved) = fallback.take()
                    && !frame_changed(&saved.main, saved.main_gen, &saved.frame, saved.frame_gen)
                {
                    *captured_frame.lock().unwrap() = saved.frame;
                    return Ok(saved.capture);
                }
                if settings.root_selector.is_some() && scope.report_fallback && (message.contains("not a valid selector") || message.contains("querySelectorAll")) {
                    // A Playwright selector rather than CSS: resolve it with the injected script and capture from it.
                    let selector = target::normalize_selector(settings.root_selector.as_deref().unwrap());
                    let mut unrooted = settings.clone();
                    unrooted.root_selector = None;
                    let value = with_deadline(deadline, page.call_value(&frame, "captureSelector", vec![v(&selector), v(unrooted.to_json())], true)).await?;
                    if value.is_null() {
                        bail!("snapshot within {selector:?} matched nothing");
                    }
                    *captured_frame.lock().unwrap() = frame;
                    return serde_json::from_value::<Capture>(value).map_err(|e| anyhow!("unexpected capture result: {e}"));
                }
                let interrupted = crate::page::is_reattached_interrupt(&error);
                if (is_stale(&error) || interrupted) && !diff && Instant::now() + RETRY_DELAY < deadline {
                    let _ = with_deadline(deadline, page.refresh_frames()).await;
                    // A frame that stays gone isn't coming back: say so instead of retrying until the deadline.
                    let next = if scope.follows_main { page.main_frame() } else { scope.frame.clone() };
                    if page.frame(&next).is_none() {
                        gone += 1;
                        if gone >= MAX_GONE_RETRIES {
                            bail!("Page navigated while snapshot was capturing; call snapshot again");
                        }
                    }
                    tokio::time::sleep(RETRY_DELAY).await;
                    continue;
                }
                if message == "timed out" {
                    bail!("Snapshot timed out after the page did not answer in time");
                }
                return Err(error);
            }
        }
    }
}

/// The compact snapshot; registers refs in the tab's state.
pub async fn snapshot(page: &Arc<TabPage>, tab_state: &PageTab, options: &Options) -> Result<String> {
    if options.aria {
        return aria_snapshot(page, tab_state, options).await;
    }
    page.ensure_no_dialog().await?;
    if options.diff && options.delta {
        bail!("snapshot accepts either diff or delta, not both");
    }
    // An invalid /regex/ fails before anything is captured.
    if let Some(query) = &options.find {
        parse_query(query)?;
    }
    let mut scope = resolve_scope(page, tab_state, options).await?;
    let max_items = options.max_items;
    // find matches over every line the page has (up to MAX_FIND_CANDIDATES), so a match past the first maxItems lines
    // is still found; maxItems then caps the matches shown. diff and delta show changes, not find's lines, so they
    // capture as usual.
    let find = options.find.as_deref().filter(|_| !options.diff && !options.delta);
    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
    let (root_selector, root_role, root_name) = match &scope.settings_root {
        Some((selector, role, name)) => (Some(selector.clone()), role.clone(), name.clone()),
        None => (None, None, None),
    };
    let settings = Settings {
        compact: options.compact,
        // find greps the rendered lines, so navigation has to be expanded for controls inside it to match.
        expand_navigation: options.find.is_some(),
        depth: options.depth,
        interactive: options.interactive,
        max_candidates: if find.is_some() { MAX_FIND_CANDIDATES } else { (max_items * 20).max(1_000) },
        max_items,
        root_selector,
        root_role,
        root_name,
        report_root_fallback: scope.report_fallback,
        find_all: find.is_some(),
        // The document asked for, a `within` frame included, keeps its notes.
        discard_notes: false,
    };
    let signature = json!({
        "compact": settings.compact,
        "depth": settings.depth,
        "interactive": settings.interactive,
        "frames": options.frames,
        "maxItems": settings.max_items,
        "scope": scope.signature,
    })
    .to_string();
    let document = page.frame(&page.main_frame()).map(|f| f.generation).unwrap_or(0);
    {
        let refs = tab_state.refs.lock().unwrap();
        if options.diff {
            match refs.baseline.as_ref() {
                None => bail!("snapshot with diff: true needs an earlier snapshot of this page to compare with; call snapshot without diff first"),
                Some(previous) if previous.tab != page.tab() => {
                    bail!("snapshot with diff: true compares with the previous snapshot, which was of another tab; call snapshot without diff on this tab first")
                }
                Some(previous) if previous.document != document => {
                    bail!("The page loaded a new document since the previous snapshot, so there is nothing to diff against; call snapshot without diff")
                }
                Some(previous) if previous.signature != signature => {
                    bail!("snapshot with diff: true must use the same snapshot options (within, interactive, depth, maxItems, frames, compact) as the previous snapshot")
                }
                _ => {}
            }
        }
    }
    let captured_frame = std::sync::Mutex::new(scope.frame.clone());
    let capture = if options.diff {
        capture_main(page, &scope, &captured_frame, &settings, deadline, true, true).await?
    } else {
        let probe = settle::PageProbe { page, frame: (!scope.follows_main).then_some(scope.frame.as_str()) };
        settle::settled(&probe, settle::legacy_env(), deadline, |first| {
            capture_main(page, &scope, &captured_frame, &settings, deadline, false, first)
        })
        .await?
    };
    scope.frame = captured_frame.into_inner().unwrap();
    let main_frame = page.main_frame();

    let main = render_capture(&capture);
    // A find snapshot caps the matches it shows, not the lines it looks through: iframes get every line too.
    let line_budget = if find.is_some() { i64::MAX } else { (max_items - main.entries.len() as i64).max(0) };
    let mut budget = Budget { frames: MAX_FRAMES, items: line_budget, skipped_budget: 0, skipped_deadline: 0, skipped_items: 0 };
    let frame_nodes = if options.frames && capture.entries.iter().any(|e| e.iframe) {
        capture_frames(page, &scope.frame, &capture.entries, &settings, deadline, &mut budget, 1).await
    } else {
        HashMap::new()
    };

    let is_pdf = capture.entries.len() <= 2
        && scope.frame == main_frame
        && matches!(tokio::time::timeout(Duration::from_secs(1), page.call_value(&main_frame, "frameInfo", vec![], false)).await, Ok(Ok(info)) if info["contentType"] == "application/pdf");
    let page_read = options.page != PageRead::Off;
    // The registry lock never lives across an await.
    let (rendered, lines, found, compatible_previous, use_diff, remember, merge) = {
        let mut refs_guard = tab_state.refs.lock().unwrap();
        let refs = &mut *refs_guard;
        let mut entries: Vec<RenderedEntry> = Vec::new();
        let mut frame_objects: HashMap<String, (String, u64)> = HashMap::new();
        let mut remaining = line_budget;
        // What a truncated capture says it stopped after.
        let (main_limit, child_limit) = if find.is_some() { (MAX_FIND_CANDIDATES, MAX_FIND_CANDIDATES_CHILD) } else { (max_items, max_items) };
        let mut omitted = 0usize;

        #[allow(clippy::too_many_arguments)]
        fn emit(
            node: &FrameNode,
            indent: usize,
            entries: &mut Vec<RenderedEntry>,
            frame_objects: &mut HashMap<String, (String, u64)>,
            remaining: &mut i64,
            omitted: &mut usize,
            refs: &mut crate::state::RefRegistry,
            max_items: i64,
        ) {
            let indentation = "  ".repeat(indent);
            if let Some(note) = &node.note {
                entries.push(RenderedEntry { prefix: format!("{indentation}- ... {note}"), ..Default::default() });
                return;
            }
            let Some(frame) = &node.frame else { return };
            if *remaining <= 0 {
                *omitted += node.count();
                return;
            }
            let key = refs.frame_key(frame);
            frame_objects.insert(key.clone(), (frame.clone(), node.generation));
            let child = render_capture(&node.capture);
            for (index, entry) in child.entries.iter().enumerate() {
                if *remaining <= 0 {
                    entries.push(RenderedEntry { prefix: format!("{indentation}- ... frame content truncated (maxItems reached)"), ..Default::default() });
                    for (nested_index, nested) in &node.children {
                        if *nested_index >= index {
                            *omitted += nested.count();
                        }
                    }
                    break;
                }
                entries.push(RenderedEntry { prefix: format!("{indentation}{}", entry.prefix), frame_key: Some(key.clone()), ..entry.clone() });
                *remaining -= 1;
                if let Some(nested) = node.children.get(&index) {
                    emit(nested, indent + child.depths[index] as usize + 1, entries, frame_objects, remaining, omitted, refs, max_items);
                }
            }
            // A frame with no lines of its own would read as empty; its text note says it isn't (#708).
            if node.capture.entries.is_empty() {
                for note in &node.capture.notes {
                    entries.push(RenderedEntry { prefix: format!("{indentation}- ... {note}"), ..Default::default() });
                }
            }
            if node.capture.truncated && *remaining > 0 {
                entries.push(RenderedEntry { prefix: format!("{indentation}- ... frame content truncated after {max_items} items"), ..Default::default() });
            }
        }

        // A snapshot scoped inside an iframe keeps that frame's key, so its refs match the ones of a full snapshot.
        let root_key = (scope.frame != main_frame).then(|| {
            let key = refs.frame_key(&scope.frame);
            frame_objects.insert(key.clone(), (scope.frame.clone(), scope.owner_generation));
            key
        });
        for (index, entry) in main.entries.iter().enumerate() {
            entries.push(RenderedEntry { frame_key: root_key.clone(), ..entry.clone() });
            if let Some(node) = frame_nodes.get(&index) {
                emit(node, main.depths[index] as usize + 1, &mut entries, &mut frame_objects, &mut remaining, &mut omitted, refs, child_limit);
            }
        }
        if capture.truncated {
            entries.push(RenderedEntry { prefix: format!("- ... truncated after {main_limit} items"), ..Default::default() });
        }
        if budget.skipped_items > 0 {
            entries.push(RenderedEntry { prefix: frame_skip_note(budget.skipped_items, "maxItems reached"), ..Default::default() });
        }
        if budget.skipped_budget > 0 {
            entries.push(RenderedEntry { prefix: frame_skip_note(budget.skipped_budget, &format!("{MAX_FRAMES} iframes at most per snapshot")), ..Default::default() });
        }
        if budget.skipped_deadline > 0 {
            entries.push(RenderedEntry { prefix: frame_skip_note(budget.skipped_deadline, "snapshot deadline reached"), ..Default::default() });
        }
        if omitted > 0 {
            entries.push(RenderedEntry { prefix: frame_skip_note(omitted, "maxItems reached"), ..Default::default() });
        }

        if page_read {
            for entry in &mut entries {
                entry.details = entry.details.take().map(|d| crate::outline::without_values(&d)).filter(|d| !d.is_empty());
            }
        }
        // Refs carry over from the latest snapshot of this tab even if its options differed; diffing uses the
        // separate baseline, which find snapshots do not replace.
        let latest_previous = refs.latest.as_ref().filter(|p| p.tab == page.tab() && p.document == document).cloned();
        let baseline_previous = refs.baseline.as_ref().filter(|p| p.tab == page.tab() && p.document == document).cloned();
        let compatible_previous = baseline_previous.clone().filter(|p| p.signature == signature);
        let mut next_ref = refs.next_ref.max(1);
        // The latest snapshot first, then the baseline, then the refs known since the last complete snapshot: a find,
        // within or maxItems snapshot shows only part of the page, and an element it left out keeps the ref it had.
        let mut reusable: HashMap<String, VecDeque<String>> = HashMap::new();
        let mut seen_ids = std::collections::HashSet::new();
        let earlier = [&latest_previous, &baseline_previous].into_iter().flatten().flat_map(|p| &p.entries);
        let earlier = earlier.filter_map(|entry| Some((entry.ref_id.clone()?, ref_identity(entry)?)));
        for (id, key) in earlier.chain(refs.known_refs(page.tab(), document).iter().cloned()) {
            if seen_ids.insert(id.clone()) {
                reusable.entry(key).or_default().push_back(id);
            }
        }
        // Each line's ref as a full snapshot would give it, so find matches the line as it renders (ref=e5 included).
        let mut fresh: Vec<Option<u64>> = Vec::with_capacity(entries.len());
        let rendered: Vec<RenderedEntry> = entries
            .into_iter()
            .map(|entry| match ref_identity(&entry) {
                None => {
                    fresh.push(None);
                    entry
                }
                Some(key) => {
                    let reused = reusable.get_mut(&key).and_then(VecDeque::pop_front);
                    fresh.push(reused.is_none().then_some(next_ref));
                    let id = reused.unwrap_or_else(|| {
                        let id = format!("e{next_ref}");
                        next_ref += 1;
                        id
                    });
                    RenderedEntry { ref_id: Some(id), ..entry }
                }
            })
            .collect();
        let lines: Vec<String> = rendered.iter().map(|e| format_line(e, e.ref_id.as_deref())).collect();
        // A find snapshot keeps only the lines it shows: the refs it gave lines it doesn't show are never handed out.
        let (rendered, lines, fresh, found) = match find {
            Some(query) => {
                let (found, shown) = find_some_lines(&lines, query, options.context, Some(max_items.max(1) as usize))?;
                fn pick<T>(list: Vec<T>, shown: &std::collections::BTreeSet<usize>) -> Vec<T> {
                    list.into_iter().enumerate().filter(|(i, _)| shown.contains(i)).map(|(_, item)| item).collect()
                }
                (pick(rendered, &shown), pick(lines, &shown), pick(fresh, &shown), Some(found))
            }
            None => (rendered, lines, fresh, None),
        };
        refs.next_ref = match find {
            Some(_) => fresh.iter().flatten().max().map_or(refs.next_ref.max(1), |&n| n + 1),
            None => next_ref,
        };
        let root_owner = if scope.frame == main_frame { None } else { Some((scope.frame.clone(), scope.owner_generation)) };
        let mut remember: HashMap<String, Vec<Value>> = HashMap::new();
        // A find or within snapshot shows part of the page: refs from an earlier snapshot of the same document stay
        // usable, and stay bound to the elements they meant (the page merges this snapshot's refs into those it remembers).
        let partial = find.is_some() || scope.signature["kind"] != "page" || page_read;
        let merge = partial && refs.tab == Some(page.tab()) && refs.document == Some(document);
        if !merge {
            refs.selectors.clear();
        }
        for entry in &rendered {
            let (Some(id), Some(selector), Some(role)) = (&entry.ref_id, &entry.selector, &entry.role) else { continue };
            let owner = match &entry.frame_key {
                Some(key) => frame_objects.get(key).cloned(),
                None => root_owner.clone(),
            };
            // As target::resolve_ref checks it: role and name only for roles getByRole knows.
            let checked_role = target::aria_role(role).then(|| role.clone());
            let checked_name = if checked_role.is_some() { entry.identity_name.clone() } else { None };
            let frame = owner.as_ref().map(|(frame, _)| frame.clone()).unwrap_or_else(|| main_frame.clone());
            remember.entry(frame).or_default().push(json!({ "id": id, "role": checked_role, "name": checked_name, "selector": selector }));
            refs.selectors.insert(id.clone(), RefTarget { selector: selector.clone(), role: role.clone(), name: entry.identity_name.clone(), frame: owner });
        }
        refs.tab = Some(page.tab());
        refs.document = Some(document);
        let use_diff = options.diff || (options.delta && compatible_previous.is_some());
        // Every snapshot feeds ref reuse; only non-find snapshots become the diff/delta baseline. A page read
        // becomes the last outline shown instead, leaving the baseline (and aria refs) as they were.
        // A complete snapshot is what the document's refs are now; a partial or cut-short one only adds to them.
        let cut_short = capture.truncated || omitted > 0 || budget.skipped_items + budget.skipped_budget + budget.skipped_deadline > 0;
        refs.remember_known(page.tab(), document, &rendered, !partial && !cut_short);
        let latest = Baseline { tab: page.tab(), document, signature, entries: rendered.clone() };
        refs.latest = Some(latest.clone());
        let compatible_previous = if page_read {
            let shown = refs
                .page_last
                .as_ref()
                .or(refs.baseline.as_ref())
                .filter(|p| p.tab == page.tab() && p.document == document && crate::outline::same_view(&p.signature, &latest.signature))
                .cloned();
            refs.page_last = Some(latest);
            shown.filter(|_| options.page == PageRead::Changes)
        } else {
            refs.aria = None;
            if !settings.expand_navigation {
                refs.baseline = Some(latest);
                refs.page_last = None;
            }
            compatible_previous
        };
        (rendered, lines, found, compatible_previous, use_diff, remember, merge)
    };
    for (frame, list) in remember {
        let injected = list.iter().any(|r| r["selector"].as_str().map(|s| s.contains(" >> ")).unwrap_or(false));
        let _ = tokio::time::timeout(Duration::from_secs(2), page.call_value(&frame, "rememberRefs", vec![v(list), v(merge)], injected)).await;
    }

    if page_read {
        return Ok(crate::outline::render(&capture.notes, &lines, compatible_previous.map(|p| p.entries), &rendered));
    }
    if !use_diff {
        let mut notes = capture.notes.clone();
        if is_pdf {
            notes.push("- ... this tab shows the browser's PDF viewer: the document's text is not in the page and can't be snapshotted. Use a screenshot to read it, or fetch the PDF and extract its text another way.".into());
        }
        let found = match (found, &options.find) {
            (Some(found), _) => Some(found),
            (None, Some(query)) => Some(find_lines(&lines, query, options.context)?),
            (None, None) => None,
        };
        let found = match found {
            Some(found) if capture.truncated && found.starts_with("No snapshot lines matched") => {
                format!("{found} The page has more than the snapshot could look through; narrow it with within.")
            }
            Some(found) => found,
            None => lines.join("\n"),
        };
        return Ok(if notes.is_empty() { found } else { format!("{}\n{}", notes.join("\n"), found) });
    }
    let previous_entries = compatible_previous.map(|p| p.entries).unwrap_or_default();
    let mut lines: Vec<String> = capture.notes.clone();
    let (changes, added, removed, unchanged) = diff_lines(&previous_entries, &rendered);
    lines.extend(changes);
    let plural = |n: usize, one: &str, many: &str| if n == 1 { one.to_string() } else { many.to_string() };
    lines.push(format!("{added} {}, {removed} {}, {unchanged} unchanged", plural(added, "addition", "additions"), plural(removed, "removal", "removals")));
    Ok(lines.join("\n"))
}

/// Playwright's AI-mode aria snapshot with refs, iframe documents merged under their iframe nodes. Refs are shown
/// as `a<n>` (`f<frame>a<n>` inside iframes) so they never collide with compact snapshot refs.
async fn aria_snapshot(page: &Arc<TabPage>, tab_state: &PageTab, options: &Options) -> Result<String> {
    page.ensure_no_dialog().await?;
    if options.diff || options.delta {
        bail!("diff and delta work with the compact snapshot only; leave mode unset");
    }
    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms);
    let main = page.main_frame();
    let (frame, root) = match &options.within {
        Some(within) if !within.trim().is_empty() => {
            if target::is_compact_ref(within) {
                bail!("within takes a selector in aria mode");
            }
            let (frame, rest) = target::selector_frame(page, within, Duration::from_millis(options.timeout_ms)).await?;
            let rest = target::normalize_selector(rest.trim());
            if rest.is_empty() {
                (frame, None)
            } else {
                match page.call_element_result(&frame, "pickRoot", vec![v(&rest)], true).await? {
                    ElementOr::Element(element) => (frame, Some(element)),
                    ElementOr::Status(_) => bail!("snapshot within {within:?} matched nothing"),
                }
            }
        }
        _ => (main.clone(), None),
    };
    let depth = Some(options.depth);
    let mut frames = AriaFrames { budget: MAX_FRAMES, ..Default::default() };
    let json = match aria_frame(page, &frame, root, depth, deadline, &mut frames, 1).await {
        Ok(json) => json,
        Err(error) if error.to_string() == "timed out" => bail!(
            "Aria snapshot timed out after {} ms: the page did not finish building its accessibility tree in time. Narrow it with within or depth, use the compact snapshot (leave mode unset), or pass a longer timeout.",
            options.timeout_ms
        ),
        Err(error) => return Err(error),
    };
    let render_deadline = deadline.max(Instant::now() + Duration::from_secs(5));
    let yaml = with_deadline(render_deadline, page.call_value(&frame, "renderAria", vec![v(&json)], true))
        .await
        .map_err(|e| if e.to_string() == "timed out" { anyhow!("Aria snapshot timed out while rendering; narrow it with within or depth") } else { e })?;
    let yaml = yaml.as_str().unwrap_or_default().to_string();
    let mut rewritten = rewrite_aria_refs(&label_iframes(&yaml, &frames.labels));
    if frames.skipped_limit > 0 {
        rewritten.push('\n');
        rewritten.push_str(&frame_skip_note(frames.skipped_limit, &format!("{MAX_FRAMES} iframes at most per snapshot")));
    }
    if frames.skipped_deadline > 0 {
        rewritten.push('\n');
        rewritten.push_str(&frame_skip_note(frames.skipped_deadline, "snapshot deadline reached"));
    }
    {
        let mut refs = tab_state.refs.lock().unwrap();
        refs.aria = Some(AriaRefs { tab: page.tab(), main_generation: page.frame(&main).map(|f| f.generation).unwrap_or(0), ids: aria_ref_ids(&rewritten) });
    }
    let lines: Vec<String> = rewritten.lines().map(str::to_string).collect();
    let text = match &options.find {
        Some(query) => find_lines(&lines, query, options.context)?,
        None => rewritten,
    };
    Ok(cap_aria(text))
}

/// The most characters an aria snapshot returns.
const MAX_ARIA_CHARS: usize = 100_000;

fn cap_aria(text: String) -> String {
    let total = text.chars().count();
    if total <= MAX_ARIA_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_ARIA_CHARS).collect();
    let cut = cut.rsplit_once('\n').map(|(head, _)| head.to_string()).unwrap_or(cut);
    format!("{cut}\n- ... truncated: the aria snapshot is {total} characters; narrow it with within, depth or find, or use the compact snapshot")
}

#[derive(Default)]
struct AriaFrames {
    budget: usize,
    skipped_limit: usize,
    skipped_deadline: usize,
    /// Playwright iframe refs to their label and, when the content is missing, why.
    labels: HashMap<String, (String, String, Option<String>)>,
}

fn aria_frame<'a>(
    page: &'a Arc<TabPage>,
    frame: &'a str,
    root: Option<Element>,
    depth: Option<i64>,
    deadline: Instant,
    frames: &'a mut AriaFrames,
    level: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
    Box::pin(async move {
        let args = vec![root.map(crate::page::Arg::Element).unwrap_or(crate::page::Arg::Value(Value::Null)), v(json!({ "depth": depth }))];
        let snapshot = with_deadline(deadline, page.call_value(frame, "ariaSnapshot", args, true)).await?;
        let mut json = snapshot["json"].clone();
        let depths = snapshot["iframeDepths"].as_object().cloned().unwrap_or_default();
        let iframe_refs: Vec<String> = snapshot["iframeRefs"].as_array().map(|a| a.iter().filter_map(|r| r.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let shown: Vec<&String> = iframe_refs.iter().filter(|r| depths.contains_key(*r)).collect();
        let mut children: HashMap<String, Value> = HashMap::new();
        for (index, reference) in shown.iter().enumerate() {
            let reference = (*reference).clone();
            // The iframe element and its label; cheap, so it gets a short floor past the deadline.
            let label_deadline = deadline.max(Instant::now() + Duration::from_millis(300));
            let element = with_deadline(label_deadline, async {
                match page.call_element_result(frame, "ariaRef", vec![v(&reference)], true).await? {
                    ElementOr::Element(element) => Ok(element),
                    ElementOr::Status(_) => bail!("gone"),
                }
            })
            .await
            .ok();
            let info = match &element {
                Some(element) => with_deadline(label_deadline, page.call_element(element, "iframeInfo", vec![], true)).await.unwrap_or(Value::Null),
                None => Value::Null,
            };
            let name = info["name"].as_str().unwrap_or("frame").to_string();
            let src = info["src"].as_str().unwrap_or_default().to_string();
            let note = |frames: &mut AriaFrames, note: Option<String>| {
                frames.labels.insert(reference.clone(), (name.clone(), src.clone(), note));
            };
            let Some(element) = element else {
                note(frames, Some("content not captured (the iframe is gone or has no frame attached)".into()));
                continue;
            };
            if level > MAX_FRAME_DEPTH {
                note(frames, Some(format!("content not captured (frames nested deeper than {MAX_FRAME_DEPTH})")));
                continue;
            }
            if frames.budget == 0 {
                frames.skipped_limit += 1;
                note(frames, None);
                continue;
            }
            let remaining = ms_left(deadline);
            if remaining == 0 {
                frames.skipped_deadline += 1;
                note(frames, None);
                continue;
            }
            let timeout = frame_timeout(remaining, frames.budget.min(shown.len() - index));
            let frame_deadline = deadline.min(Instant::now() + Duration::from_millis(timeout));
            frames.budget -= 1;
            let child_depth = depth.map(|d| d - depths[&reference].as_i64().unwrap_or(0) - 1);
            let child_frame = match page.content_frame(&element, Duration::from_millis(timeout)).await {
                Ok(child) => child,
                Err(_) => {
                    note(frames, Some("content not captured (the iframe is gone or has no frame attached)".into()));
                    continue;
                }
            };
            match aria_frame(page, &child_frame, None, child_depth, frame_deadline, frames, level + 1).await {
                Ok(value) => {
                    note(frames, None);
                    children.insert(reference.clone(), value);
                }
                Err(error) => note(frames, Some(format!("content not captured ({})", frame_failure_note(&error.to_string())))),
            }
        }
        merge_iframes(&mut json, &children);
        Ok(json)
    })
}

/// Gives Playwright's anonymous `- iframe [ref=e5]` lines their label (`- iframe "Checkout" [src=pay.example]`)
/// and a note under frames whose content is missing.
fn label_iframes(yaml: &str, labels: &HashMap<String, (String, String, Option<String>)>) -> String {
    static PATTERN: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| regex_lite::Regex::new(r#"^(\s*)- iframe(?: "(?:[^"\\]|\\.)*")?((?: \[[^\]]*\])*) \[ref=((?:f\d+)?e\d+)\](:?)$"#).unwrap());
    let mut out = Vec::new();
    for line in yaml.lines() {
        let Some(caps) = pattern.captures(line) else {
            out.push(line.to_string());
            continue;
        };
        let Some((name, src, note)) = labels.get(&caps[3]) else {
            out.push(line.to_string());
            continue;
        };
        let indent = &caps[1];
        let src = if src.is_empty() { String::new() } else { format!(" [src={src}]") };
        let colon = if note.is_some() { ":" } else { &caps[4] };
        out.push(format!("{indent}- iframe {}{src}{} [ref={}]{colon}", serde_json::to_string(name).unwrap_or_default(), &caps[2], &caps[3]));
        if let Some(note) = note {
            out.push(format!("{indent}  - ... {note}"));
        }
    }
    out.join("\n")
}

fn merge_iframes(node: &mut Value, children: &HashMap<String, Value>) {
    match node {
        Value::Array(items) => items.iter_mut().for_each(|item| merge_iframes(item, children)),
        Value::Object(object) => {
            if object.get("role").and_then(Value::as_str) == Some("iframe") {
                if let Some(reference) = object.get("ref").and_then(Value::as_str)
                    && let Some(child) = children.get(reference)
                        && child.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                            object.insert("children".into(), child.clone());
                        }
                return;
            }
            if let Some(items) = object.get_mut("children") {
                merge_iframes(items, children);
            }
        }
        _ => {}
    }
}

fn aria_ref_ids(yaml: &str) -> std::collections::HashSet<String> {
    static PATTERN: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| regex_lite::Regex::new(r"\[ref=((?:f\d+)?a\d+)\]").unwrap());
    pattern.captures_iter(yaml).map(|c| c[1].to_string()).collect()
}

pub fn rewrite_aria_refs(yaml: &str) -> String {
    static PATTERN: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| regex_lite::Regex::new(r"\[ref=(f\d+)?e(\d+)\]").unwrap());
    pattern.replace_all(yaml, "[ref=${1}a${2}]").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(prefix: &str) -> RenderedEntry {
        RenderedEntry { prefix: prefix.into(), ..Default::default() }
    }

    #[test]
    fn renders_structural_parents_as_indentation() {
        let capture: Capture = serde_json::from_value(json!({
            "entries": [
                { "depth": 0, "baseDepth": 0, "key": "s1", "role": "list", "name": "Items", "details": "2 items", "priority": 2 },
                { "depth": 1, "baseDepth": 0, "parentKeys": ["s1"], "role": "link", "name": "One \"1\"", "identityName": "One", "selector": "#a", "priority": 1 },
                { "depth": 3, "baseDepth": 2, "role": "button", "name": "Go", "selector": "#b", "selectorRole": "label", "priority": 1 }
            ],
            "truncated": false
        }))
        .unwrap();
        let rendered = render_capture(&capture);
        assert_eq!(rendered.entries[0].prefix, "- list \"Items\"");
        let unnamed: Capture = serde_json::from_value(json!({ "entries": [{ "depth": 0, "role": "link", "name": "link", "unnamed": true, "priority": 1 }] })).unwrap();
        assert_eq!(render_capture(&unnamed).entries[0].prefix, "- link");
        assert_eq!(rendered.entries[1].prefix, "  - link \"One \\\"1\\\"\"");
        assert_eq!(rendered.entries[1].role.as_deref(), Some("link"));
        assert_eq!(rendered.entries[2].prefix, "    - button \"Go\"");
        assert_eq!(rendered.entries[2].role.as_deref(), Some("label"));
        assert_eq!(format_line(&rendered.entries[0], None), "- list \"Items\" [2 items]");
        assert_eq!(format_line(&rendered.entries[1], Some("e3")), "  - link \"One \\\"1\\\"\" [ref=e3]");
    }

    /// A `within` root's children have no listed parent; their own children still indent one level below them.
    #[test]
    fn children_of_a_within_root_keep_their_nesting() {
        let table: Capture = serde_json::from_value(json!({
            "entries": [
                { "depth": 0, "baseDepth": 0, "key": "s1", "root": true, "role": "table", "name": "table", "unnamed": true, "priority": 2 },
                { "depth": 0, "baseDepth": 0, "role": "row", "name": "Team | Wins", "priority": 1 },
                { "depth": 0, "baseDepth": 0, "key": "s2", "role": "group", "name": "Scores", "priority": 2 },
                { "depth": 1, "baseDepth": 0, "parentKeys": ["s2"], "role": "row", "name": "Islanders | 25", "priority": 1 }
            ],
            "truncated": false
        }))
        .unwrap();
        let prefixes: Vec<String> = render_capture(&table).entries.into_iter().map(|e| e.prefix).collect();
        assert_eq!(prefixes, vec!["- table", "  - row \"Team | Wins\"", "  - group \"Scores\"", "    - row \"Islanders | 25\""]);

        let dialog: Capture = serde_json::from_value(json!({
            "entries": [
                { "depth": 0, "baseDepth": 0, "key": "s1", "root": true, "role": "dialog", "name": "Pick", "priority": 2 },
                { "depth": 0, "baseDepth": 0, "key": "s2", "role": "list", "name": "Options", "priority": 2 },
                { "depth": 1, "baseDepth": 0, "parentKeys": ["s2"], "key": "s3", "role": "listitem", "name": "One", "priority": 1 },
                { "depth": 2, "baseDepth": 0, "parentKeys": ["s3", "s2"], "role": "button", "name": "Choose", "selector": "#c", "priority": 1 }
            ],
            "truncated": false
        }))
        .unwrap();
        let prefixes: Vec<String> = render_capture(&dialog).entries.into_iter().map(|e| e.prefix).collect();
        assert_eq!(prefixes, vec!["- dialog \"Pick\"", "  - list \"Options\"", "    - listitem \"One\"", "      - button \"Choose\""]);
    }

    #[test]
    fn diff_marks_additions_and_removals() {
        let previous = vec![entry("- a"), entry("- b"), entry("- c")];
        let current = vec![entry("- a"), entry("- c"), entry("  - d")];
        let ops = diff_entries(&previous, &current);
        assert_eq!(ops.iter().filter(|o| matches!(o, DiffOp::Unchanged(_))).count(), 2);
        assert!(ops.contains(&DiffOp::Removed(entry("- b"))));
        assert!(ops.contains(&DiffOp::Added(entry("  - d"))));
        assert_eq!(format_diff_line('+', &entry("  - d"), Some("e4")), "+   d [ref=e4]");
    }

    #[test]
    fn table_rows_in_find_and_diff_bring_their_header_row() {
        let table = |wins: &str| {
            vec![
                entry("- heading \"Teams\""),
                entry("- table"),
                entry("  - row \"Team | Wins\""),
                entry("  - row \"Islanders | 25\""),
                entry(&format!("  - row \"Rangers | {wins}\"")),
            ]
        };
        let lines: Vec<String> = table("36").iter().map(|e| format_line(e, None)).collect();
        let found = find_lines(&lines, "Rangers", Some(0)).unwrap();
        assert_eq!(found, "1 matching snapshot line:\n...\n  - row \"Team | Wins\"\n...\n  - row \"Rangers | 36\"");
        assert_eq!(find_lines(&lines, "Teams", Some(0)).unwrap(), "1 matching snapshot line:\n...\n- heading \"Teams\"");

        let (changes, added, removed, unchanged) = diff_lines(&table("36"), &table("37"));
        assert_eq!(changes, vec!["    row \"Team | Wins\"", "-   row \"Rangers | 36\"", "+   row \"Rangers | 37\""]);
        assert_eq!((added, removed, unchanged), (1, 1, 4));
        // A header row that changed itself is shown once, as a change.
        let mut renamed = table("36");
        renamed[2] = entry("  - row \"Club | Wins\"");
        let (changes, ..) = diff_lines(&table("36"), &renamed);
        assert_eq!(changes, vec!["-   row \"Team | Wins\"", "+   row \"Club | Wins\""]);
    }

    #[test]
    fn find_shows_context_and_gaps() {
        let lines: Vec<String> = (0..10).map(|i| format!("- line {i}")).collect();
        let found = find_lines(&lines, "line 5", Some(1)).unwrap();
        assert_eq!(found, "1 matching snapshot line:\n...\n- line 4\n- line 5\n- line 6");
        assert!(find_lines(&lines, "/LINE [12]$/i", Some(0)).unwrap().starts_with("2 matching snapshot lines:"));
        assert_eq!(find_lines(&lines, "nope", None).unwrap(), "No snapshot lines matched \"nope\".");
    }

    #[test]
    fn find_shows_the_first_max_items_matches_with_all_their_context() {
        let lines: Vec<String> = (0..12).map(|i| format!("{}- {} \"Item {i}\" [ref=e{i}]", "  ".repeat(i % 2), if i % 4 == 3 { "button" } else { "text" })).collect();
        // The matches come first: context never takes a match's place, however small maxItems is.
        let (found, shown) = find_some_lines(&lines, "/button/", Some(2), Some(1)).unwrap();
        assert_eq!(shown.into_iter().collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        assert!(found.starts_with("3 matching snapshot lines, the first 1 shown (maxItems);"), "{found}");
        assert!(found.contains("  - button \"Item 3\" [ref=e3]"), "{found}");
        let (found, _) = find_some_lines(&lines, "/button/", Some(0), Some(3)).unwrap();
        assert_eq!(found, "3 matching snapshot lines:\n...\n  - button \"Item 3\" [ref=e3]\n...\n  - button \"Item 7\" [ref=e7]\n...\n  - button \"Item 11\" [ref=e11]");
        // Matched on the line as it renders: indentation and refs included.
        assert!(find_lines(&lines, "/^  - button/", Some(0)).unwrap().starts_with("3 matching snapshot lines:"));
        assert_eq!(find_lines(&lines, "ref=e1]", Some(0)).unwrap(), "1 matching snapshot line:\n...\n  - text \"Item 1\" [ref=e1]");
    }

    /// The regex engine runs in linear time: a pattern that backtracks exponentially in JavaScript finishes at once.
    #[test]
    fn a_backtracking_pattern_matches_in_linear_time() {
        let lines = vec![format!("- button \"{}!\"", "a".repeat(5_000)), "- text \"aaa\"".to_string()];
        let started = std::time::Instant::now();
        assert_eq!(find_lines(&lines, "/(a+)+$/", Some(0)).unwrap(), "No snapshot lines matched /(a+)+$/.");
        assert!(find_lines(&lines, "/(a+)+\"$/", Some(0)).unwrap().starts_with("1 matching snapshot line:"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn plain_find_text_with_a_bar_suggests_a_regex() {
        let lines: Vec<String> = ["- table", "  - row \"Team | Wins\""].iter().map(|s| s.to_string()).collect();
        assert_eq!(find_lines(&lines, "Color|Red|Price", None).unwrap(), "No snapshot lines matched \"Color|Red|Price\" (literal text; wrap it in /.../i for a regex).");
        assert!(find_lines(&lines, "Team | Wins", None).unwrap().starts_with("1 matching snapshot line:"));
        assert_eq!(find_lines(&lines, "Team | Losses", None).unwrap(), "No snapshot lines matched \"Team | Losses\".");
    }

    #[test]
    fn find_asks_the_page_and_child_frames_for_every_candidate() {
        let settings = Settings {
            compact: true,
            expand_navigation: true,
            depth: 10,
            interactive: false,
            max_candidates: MAX_FIND_CANDIDATES,
            max_items: 20,
            root_selector: None,
            root_role: None,
            root_name: None,
            report_root_fallback: false,
            find_all: true,
            discard_notes: false,
        };
        let json = settings.to_json();
        assert_eq!((json["findAll"].as_bool(), json.get("findPattern")), (Some(true), None));
        let child = settings.child(1).to_json();
        assert_eq!((child["findAll"].as_bool(), child["maxCandidates"].as_i64()), (Some(true), Some(MAX_FIND_CANDIDATES_CHILD)));
        assert_eq!((json.get("discardNotes"), child["discardNotes"].as_bool()), (None, Some(true)));
        let plain = Settings { find_all: false, ..settings };
        assert!(plain.to_json().get("findAll").is_none());
    }

    #[test]
    fn aria_refs_are_renamed() {
        assert_eq!(rewrite_aria_refs("- button \"x\" [ref=e5]\n- iframe [ref=f1e2]"), "- button \"x\" [ref=a5]\n- iframe [ref=f1a2]");
    }

    #[test]
    fn aria_iframes_get_labels_and_notes() {
        let mut labels = HashMap::new();
        labels.insert("e5".to_string(), ("Checkout".to_string(), "pay.example".to_string(), None));
        labels.insert("e7".to_string(), ("frame".to_string(), String::new(), Some("content not captured (snapshot deadline reached)".to_string())));
        let yaml = "- main:\n  - iframe [ref=e5]:\n    - button \"Pay\" [ref=f1e2]\n  - iframe [ref=e7]";
        let labelled = label_iframes(yaml, &labels);
        assert_eq!(
            labelled,
            "- main:\n  - iframe \"Checkout\" [src=pay.example] [ref=e5]:\n    - button \"Pay\" [ref=f1e2]\n  - iframe \"frame\" [ref=e7]:\n    - ... content not captured (snapshot deadline reached)"
        );
        assert_eq!(aria_ref_ids(&rewrite_aria_refs(&labelled)), ["a5", "f1a2", "a7"].iter().map(|s| s.to_string()).collect());
    }

    #[test]
    fn aria_output_is_capped() {
        let long = "- text: x\n".repeat(20_000);
        let capped = cap_aria(long);
        assert!(capped.chars().count() < MAX_ARIA_CHARS + 200);
        assert!(capped.ends_with("or use the compact snapshot"));
    }

    #[test]
    fn frame_timeouts_share_the_deadline() {
        assert_eq!(frame_timeout(8_000, 4), 2_000);
        assert_eq!(frame_timeout(2_000, 8), 1_000);
        assert_eq!(frame_timeout(500, 8), 500);
    }

    struct FakeSnapshotTab {
        events: tokio::sync::broadcast::Sender<browse_core::PageEvent>,
        captures: std::sync::atomic::AtomicU32,
        dom_calls: std::sync::atomic::AtomicU32,
        current_doc: std::sync::atomic::AtomicU64,
        target_frame: &'static str,
        hang_second_capture: bool,
        wake_on_second_dom_quiet: bool,
        navigate_on_first_dom_quiet: bool,
        navigate_before_second_capture: bool,
        unsupported_network_quiet: bool,
    }

    impl FakeSnapshotTab {
        fn base() -> Self {
            Self {
                events: tokio::sync::broadcast::channel(16).0, captures: 0.into(), dom_calls: 0.into(), current_doc: 2.into(),
                target_frame: "top", hang_second_capture: false, wake_on_second_dom_quiet: false,
                navigate_on_first_dom_quiet: false, navigate_before_second_capture: false, unsupported_network_quiet: false,
            }
        }
        fn commit_frame_doc(&self, frame: &str, doc: u64) {
            self.current_doc.store(doc, std::sync::atomic::Ordering::SeqCst);
            let _ = self.events.send(browse_core::PageEvent::Committed {
                frame: browse_core::FrameId::from(frame), url: format!("https://example.test/{frame}/doc-{doc}"),
                name: String::new(), document: browse_core::DocumentId(doc), navigation: None,
            });
        }
        fn commit_doc(&self, doc: u64) {
            self.commit_frame_doc(self.target_frame, doc);
        }

        async fn attach_doc2(self) -> (Arc<Self>, Arc<TabPage>) {
            let target = self.target_frame;
            let tab = Arc::new(self);
            let page = TabPage::attach(1, tab.clone()).await.unwrap();
            tab.commit_frame_doc("top", 2);
            if target != "top" {
                tab.commit_frame_doc(target, 2);
            }
            assert!(page.wait_until(Duration::from_millis(200), Duration::from_millis(5), |p| p.frame(target).map(|f| f.generation) == Some(2)).await);
            (tab, page)
        }
    }

    #[async_trait::async_trait]
    impl browse_core::CaptureDriver for FakeSnapshotTab {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { Err(browse_core::DriverError::Unsupported("console")) }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { Err(browse_core::DriverError::Unsupported("network")) }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { Ok(None) }
    }

    #[async_trait::async_trait]
    impl browse_core::TabDriver for FakeSnapshotTab {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.events.subscribe() }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            let mut list = vec![browse_core::Frame { id: "top".into(), parent: None, url: "https://example.test/".into(), name: String::new(), document: browse_core::DocumentId(1) }];
            if self.target_frame != "top" {
                list.push(browse_core::Frame { id: self.target_frame.into(), parent: Some("top".into()), url: "https://example.test/child".into(), name: String::new(), document: browse_core::DocumentId(1) });
            }
            Ok(list)
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { Err(browse_core::DriverError::Unsupported("navigate")) }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> { Err(browse_core::DriverError::Unsupported("reload")) }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> { Ok(false) }
        async fn evaluate(&self, realm: &browse_core::Realm, _: &str, _: browse_core::CallOptions) -> browse_core::Eval {
            let doc = self.current_doc.load(std::sync::atomic::Ordering::SeqCst);
            Ok(Ok(browse_core::Evaluated::Node(browse_core::RemoteRef::new(realm.frame.clone(), realm.world, browse_core::DocumentId(doc), format!("helpers-{doc}")))))
        }
        async fn call(&self, _: &browse_core::Receiver, function: &str, _: &[browse_core::Arg], _: browse_core::CallOptions) -> browse_core::Eval {
            if function.contains("domQuiet") {
                let n = self.dom_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.navigate_on_first_dom_quiet && n == 0 {
                    self.commit_doc(3);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    return Err(browse_core::DriverError::Protocol("execution context destroyed".into()));
                }
                let epoch = if self.wake_on_second_dom_quiet && n >= 1 { 2 } else { 1 };
                return Ok(Ok(browse_core::Evaluated::Json(json!({ "epoch": epoch, "hidden": true, "scripts": true }))));
            }
            if function.contains("capture") {
                let n = self.captures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n >= 1 && self.navigate_before_second_capture { self.commit_doc(3); tokio::time::sleep(Duration::from_millis(15)).await; }
                if n >= 1 && self.hang_second_capture { std::future::pending::<()>().await; }
                let doc = self.current_doc.load(std::sync::atomic::Ordering::SeqCst);
                return Ok(Ok(browse_core::Evaluated::Json(json!({
                    "entries": [{ "depth": 0, "role": "main", "name": if doc >= 3 { "NewDoc" } else { "Skeleton" }, "priority": 1 }],
                    "needsSettle": doc < 3, "epoch": 1, "truncated": false
                }))));
            }
            Ok(Ok(browse_core::Evaluated::Json(Value::Null)))
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { Err(browse_core::DriverError::Unsupported("adopt")) }
        async fn frame_element(&self, _: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { Err(browse_core::DriverError::Unsupported("frame_element")) }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { Ok(None) }
        async fn set_files(&self, _: &browse_core::RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { Err(browse_core::DriverError::Unsupported("set_files")) }
        async fn pointer(&self, _: browse_core::PointerEvent) -> browse_core::DriverResult<()> { Ok(()) }
        async fn key(&self, _: browse_core::KeyEvent) -> browse_core::DriverResult<()> { Ok(()) }
        async fn insert_text(&self, _: &str) -> browse_core::DriverResult<()> { Ok(()) }
        async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[browse_core::PointerStep], _: browse_core::Modifiers) -> browse_core::DragDelivery { browse_core::DragDelivery::Acked(browse_core::DragOutcome::NotDraggable) }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> { Err(browse_core::DriverError::NoDialog) }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { Err(browse_core::DriverError::Unsupported("viewport")) }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { Err(browse_core::DriverError::Unsupported("screenshot")) }
        async fn network_quiet(&self, _: Duration, _: Duration, _: browse_core::NetQuietDisarm) -> browse_core::DriverResult<browse_core::NetQuiet> {
            if self.unsupported_network_quiet { return Err(browse_core::DriverError::Unsupported("network_quiet")); }
            Ok(browse_core::NetQuiet { quiet: true, inflight: 0, since_last: Duration::ZERO })
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
    }

    async fn run_test_capture_in(page: &Arc<TabPage>, frame: &str, follows_main: bool, deadline: Instant, settle: bool) -> Result<Capture> {
        let scope = Scope { frame: frame.into(), follows_main, settings_root: None, report_fallback: false, signature: Value::Null, owner_generation: 0, ref_root: None };
        let settings = Settings { compact: true, expand_navigation: false, depth: 10, interactive: false, max_candidates: 1000, max_items: 200, root_selector: None, root_role: None, root_name: None, report_root_fallback: false, find_all: false, discard_notes: false };
        let captured_frame = std::sync::Mutex::new(frame.to_string());
        capture_main(page, &scope, &captured_frame, &settings, deadline, false, settle).await
    }

    async fn run_test_capture(page: &Arc<TabPage>, deadline: Instant, settle: bool) -> Result<Capture> {
        run_test_capture_in(page, "top", true, deadline, settle).await
    }

    #[tokio::test]
    async fn capture_main_fallback_and_generation_revalidation_on_needs_settle() {
        // Short deadline without wake retains initial capture with no redundant recapture.
        let (tab, page) = FakeSnapshotTab::base().attach_doc2().await;
        let cap = run_test_capture(&page, Instant::now() + Duration::from_millis(400), true).await.unwrap();
        assert_eq!((cap.entries[0].name.as_str(), tab.captures.load(std::sync::atomic::Ordering::SeqCst)), ("Skeleton", 1));

        // Recapture hitting deadline falls back to the valid initial capture for the same generation.
        let (tab, page) = FakeSnapshotTab { hang_second_capture: true, wake_on_second_dom_quiet: true, ..FakeSnapshotTab::base() }.attach_doc2().await;
        let cap = run_test_capture(&page, Instant::now() + Duration::from_millis(450), true).await.unwrap();
        assert_eq!((cap.entries[0].name.as_str(), tab.captures.load(std::sync::atomic::Ordering::SeqCst)), ("Skeleton", 2));

        // Navigation during wait_needs_settle and before timed-out recapture must revalidate both main and scoped iframe generations.
        for (target_frame, follows_main) in [("top", true), ("child", false)] {
            let (tab, page) = FakeSnapshotTab { target_frame, navigate_on_first_dom_quiet: true, ..FakeSnapshotTab::base() }.attach_doc2().await;
            let cap = run_test_capture_in(&page, target_frame, follows_main, Instant::now() + Duration::from_millis(1_500), true).await.unwrap();
            assert_eq!((cap.entries[0].name.as_str(), tab.captures.load(std::sync::atomic::Ordering::SeqCst)), ("NewDoc", 2));

            let (_, page) = FakeSnapshotTab { target_frame, hang_second_capture: true, wake_on_second_dom_quiet: true, navigate_before_second_capture: true, ..FakeSnapshotTab::base() }.attach_doc2().await;
            let err = run_test_capture_in(&page, target_frame, follows_main, Instant::now() + Duration::from_millis(600), true).await.unwrap_err();
            assert!(err.to_string().contains("timed out"), "{target_frame}: {err}");
        }
    }

    #[tokio::test]
    async fn unsupported_driver_and_legacy_mode_do_not_repeat_extended_hidden_wake() {
        for (label, unsupported, legacy) in [("unsupported", true, false), ("legacy", false, true)] {
            let (tab, page) = FakeSnapshotTab { unsupported_network_quiet: unsupported, ..FakeSnapshotTab::base() }.attach_doc2().await;
            for (idx, expect_long) in [(1, true), (2, false)] {
                let t = Instant::now();
                let deadline = t + Duration::from_secs(3);
                let probe = settle::PageProbe { page: &page, frame: None };
                let cap = settle::settled(&probe, legacy, deadline, |first| run_test_capture(&page, deadline, first)).await.unwrap();
                assert_eq!(cap.entries[0].name, "Skeleton");
                if expect_long { assert!(t.elapsed() >= Duration::from_millis(1_100), "{label} #{idx}: {:?}", t.elapsed()); }
                else { assert!(t.elapsed() < Duration::from_millis(700), "{label} #{idx}: {:?}", t.elapsed()); }
            }
            tab.commit_doc(4);
            assert!(page.wait_until(Duration::from_millis(200), Duration::from_millis(5), |p| p.frame("top").map(|f| f.generation) == Some(4)).await);
            assert_eq!(*page.hidden_wake_attempted.lock().unwrap(), Some(2));
        }
    }
}
