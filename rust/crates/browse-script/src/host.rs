//! The async side of an execute: drives the pure-Rust `psychoscript` program directly on Tokio, runs browse calls with
//! the execute's own `ToolContext` (same browser, file roots and checks as a direct call), keeps the overall timeout
//! (paused while a handoff waits on the user), and collects logs, images and what happened to the page.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browse_core::{Content, TabId, Tool, ToolContext};
use psychoscript::{HostError, HostFunction, HostValue, Returned};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, oneshot};

use crate::engine::{self, Finished, Job};
use crate::files;

const MAX_LOGS: usize = 200;
const MAX_LOG_CHARS: usize = 2_000;
/// Caps concurrent in-flight tool calls launched by one script (e.g. `Promise.all` loops).
const MAX_INFLIGHT_TOOLS: usize = 16;
/// Bounds how many screenshots one `execute` run keeps in memory (returned results already cap at 20).
const MAX_RETAINED_IMAGES: usize = 32;
const MAX_RETAINED_IMAGE_BYTES: usize = 64 * 1024 * 1024;

pub struct Image {
    pub mime_type: String,
    pub data: String,
}

/// Sliding-window buffer of images produced during one execute run, evicting the oldest once count or bytes exceed cap.
#[derive(Default)]
pub struct ImageStore {
    base: usize,
    items: VecDeque<Image>,
    bytes: usize,
}

impl ImageStore {
    pub fn push(&mut self, image: Image) -> usize {
        let id = self.base + self.items.len();
        self.bytes += image.data.len();
        self.items.push_back(image);
        while self.items.len() > MAX_RETAINED_IMAGES || (self.bytes > MAX_RETAINED_IMAGE_BYTES && self.items.len() > 1) {
            if let Some(removed) = self.items.pop_front() {
                self.bytes = self.bytes.saturating_sub(removed.data.len());
                self.base += 1;
            }
        }
        id
    }

    pub fn get(&self, id: usize) -> Option<&Image> {
        self.items.get(id.checked_sub(self.base)?)
    }

    pub fn was_evicted(&self, id: usize) -> bool {
        id < self.base
    }
}

#[derive(Default)]
pub struct Aftermath {
    pub start_url: Option<String>,
    pub end_url: Option<String>,
    pub navigations: Vec<String>,
    pub handoffs: u32,
    pub new_tabs: u32,
    pub dialogs: Vec<String>,
    pub challenge: Option<Value>,
}

pub struct Outcome {
    pub finished: Option<Finished>,
    /// Why the host ended the run (overall timeout), when it did.
    pub timed_out: Option<u64>,
    pub logs: Vec<(String, String)>,
    pub dropped_logs: usize,
    pub warnings: Vec<String>,
    pub images: ImageStore,
    pub aftermath: Aftermath,
}

/// Pausable wall-clock budget for overall `timeoutMs`: pauses while any `handoff` or `demonstrate` call is waiting
/// on the user, and wakes the driver select loop whenever pause state changes.
struct TimeoutBudget {
    inner: Mutex<BudgetState>,
    notify: Notify,
}

struct BudgetState {
    enabled: bool,
    remaining: Duration,
    active_since: Option<tokio::time::Instant>,
    waiting_on_user: usize,
}

impl TimeoutBudget {
    fn new(timeout_ms: u64) -> Arc<Self> {
        let enabled = timeout_ms > 0;
        Arc::new(Self {
            inner: Mutex::new(BudgetState {
                enabled,
                remaining: Duration::from_millis(timeout_ms),
                active_since: enabled.then(tokio::time::Instant::now),
                waiting_on_user: 0,
            }),
            notify: Notify::new(),
        })
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        let state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !state.enabled || state.waiting_on_user > 0 {
            return None;
        }
        state.active_since.map(|since| since + state.remaining)
    }

    fn is_expired(&self) -> bool {
        let state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !state.enabled || state.waiting_on_user > 0 {
            return false;
        }
        state.active_since.is_some_and(|since| since.elapsed() >= state.remaining)
    }

    fn enter_handoff(self: &Arc<Self>) -> HandoffGuard {
        let mut state = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if state.waiting_on_user == 0
            && let Some(since) = state.active_since.take()
        {
            state.remaining = state.remaining.saturating_sub(since.elapsed());
        }
        state.waiting_on_user += 1;
        drop(state);
        self.notify.notify_one();
        HandoffGuard(self.clone())
    }
}

struct HandoffGuard(Arc<TimeoutBudget>);

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        let mut state = self.0.inner.lock().unwrap_or_else(|p| p.into_inner());
        state.waiting_on_user = state.waiting_on_user.saturating_sub(1);
        if state.waiting_on_user == 0 && state.enabled {
            state.active_since = Some(tokio::time::Instant::now());
        }
        drop(state);
        self.0.notify.notify_one();
    }
}

#[derive(Default)]
struct Collected {
    logs: Vec<(String, String)>,
    dropped_logs: usize,
    warnings: Vec<String>,
    images: ImageStore,
    aftermath: Aftermath,
    last_state: Option<String>,
}

enum CancelSlot {
    /// `host.cancel(id)` arrived before the queued sleep future started.
    Cancelled,
    /// The sleep future is running and listening on this channel.
    Waiting(oneshot::Sender<()>),
}

struct RunHost {
    ctx: ToolContext,
    tools: Arc<HashMap<String, Arc<dyn Tool>>>,
    slots: Arc<Semaphore>,
    budget: Arc<TimeoutBudget>,
    collected: Mutex<Collected>,
    cancels: Mutex<HashMap<u64, CancelSlot>>,
}

impl RunHost {
    fn save_state(&self, state: Option<String>) {
        if let Some(json) = state {
            self.collected.lock().unwrap_or_else(|p| p.into_inner()).last_state = Some(json);
        }
    }

    fn log(&self, level: String, text: String) {
        let mut col = self.collected.lock().unwrap_or_else(|p| p.into_inner());
        if col.logs.len() >= MAX_LOGS {
            col.dropped_logs += 1;
            return;
        }
        let text = if text.chars().count() > MAX_LOG_CHARS {
            format!("{}… [cut]", text.chars().take(MAX_LOG_CHARS).collect::<String>())
        } else {
            text
        };
        col.logs.push((level, text));
    }

    /// Keeps a tool result's images (handing the engine their ids) and notes navigations, handoffs, challenges and
    /// warnings for the aftermath.
    fn absorb(&self, value: Value) -> Value {
        let Value::Object(mut map) = value else { return value };
        let mut col = self.collected.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(Value::Array(images)) = map.remove("images") {
            let mut ids = Vec::new();
            for image in images {
                let mime_type = image["mimeType"].as_str().unwrap_or("image/png").to_string();
                let data = image["data"].as_str().unwrap_or_default().to_string();
                let size = data.len() * 3 / 4;
                let id = col.images.push(Image { mime_type: mime_type.clone(), data });
                ids.push(json!({ "id": id, "mimeType": mime_type, "size": size }));
            }
            map.insert("images".into(), Value::Array(ids));
        }
        let tool = map.get("tool").and_then(Value::as_str).unwrap_or_default().to_string();
        if let Some(text) = map.get("text").and_then(Value::as_str)
            && let Ok(Value::Object(result)) = serde_json::from_str::<Value>(text)
        {
            let after = &mut col.aftermath;
            let url = result.get("url").and_then(Value::as_str).unwrap_or_default().to_string();
            let navigated = result.get("navigated").and_then(Value::as_bool).unwrap_or(false)
                || (tool == "navigate" && !url.is_empty());
            if navigated && after.navigations.len() < 25 {
                after.navigations.push(url);
            }
            if matches!(tool.as_str(), "handoff" | "demonstrate") {
                after.handoffs += 1;
            }
            if let Some(tabs) = result.get("newTabs").and_then(Value::as_array) {
                after.new_tabs += tabs.len() as u32;
            }
            if let Some(dialog) = result.get("dialog")
                && !dialog.is_null()
            {
                after.dialogs.push(
                    dialog
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| dialog.to_string()),
                );
            }
            if let Some(challenge) = result.get("challenge").filter(|c| !c.is_null()) {
                after.challenge = Some(challenge.clone());
            }
            if let Some(warning) = result.get("warning").and_then(Value::as_str) {
                let warning = format!("{tool}: {warning}");
                if !col.warnings.contains(&warning) && col.warnings.len() < 20 {
                    col.warnings.push(warning);
                }
            }
        }
        Value::Object(map)
    }

    async fn run_sync(&self, op: &str, payload: Value) -> Result<Value, String> {
        match op {
            "tool" => run_async(self.ctx.clone(), self.tools.clone(), op, payload)
                .await
                .map(|value| self.absorb(value)),
            "url" => {
                let tab = tab_argument(&self.ctx, &payload).map_err(|e| format!("{e:#}"))?;
                let page = async { browse_page::state::tab(&self.ctx, tab).await?.page(&self.ctx).await }
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Value::String(page.main_url()))
            }
            "image" => {
                let id = payload["id"].as_u64().unwrap_or(u64::MAX) as usize;
                let col = self.collected.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(image) = col.images.get(id) {
                    Ok(Value::String(image.data.clone()))
                } else if col.images.was_evicted(id) {
                    Err("image was evicted after exceeding the per-execute image buffer; save screenshots to disk or return fewer images".into())
                } else {
                    Err("no such image".into())
                }
            }
            "files" => {
                let roots = self.ctx.file_roots.clone();
                tokio::task::spawn_blocking(move || files::run(&roots, &payload))
                    .await
                    .map_err(|e| format!("file operation failed: {e}"))?
                    .map_err(|e| format!("{e:#}"))
            }
            other => Err(format!("unknown operation {other}")),
        }
    }

    fn to_host_value(self: &Arc<Self>) -> HostValue {
        let h_async = self.clone();
        let async_fn = HostFunction::new_async(move |args, _call| {
            let host = h_async.clone();
            async move {
                let (op, payload, state) = parse_call_args(&args)?;
                host.save_state(state);
                if op == "sleep" {
                    let ms = payload["ms"].as_f64().unwrap_or(0.0).clamp(0.0, 24.0 * 3600.0 * 1000.0);
                    if let Some(cancel_id) = payload["cancelId"].as_u64() {
                        let rx = {
                            let mut map = host.cancels.lock().unwrap_or_else(|p| p.into_inner());
                            if matches!(map.get(&cancel_id), Some(CancelSlot::Cancelled)) {
                                map.remove(&cancel_id);
                                None
                            } else {
                                let (tx, rx) = oneshot::channel();
                                map.insert(cancel_id, CancelSlot::Waiting(tx));
                                Some(rx)
                            }
                        };
                        if let Some(rx) = rx {
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(ms as u64)) => {}
                                _ = rx => {}
                            }
                            host.cancels.lock().unwrap_or_else(|p| p.into_inner()).remove(&cancel_id);
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
                    }
                    return Ok(HostValue::from("null"));
                }
                let user = is_handoff(&op, &payload);
                let _handoff = user.then(|| host.budget.enter_handoff());
                let _permit = if op == "tool" && !user { host.slots.clone().acquire_owned().await.ok() } else { None };
                let result = run_async(host.ctx.clone(), host.tools.clone(), &op, payload).await;
                match result {
                    Ok(value) => Ok(HostValue::from(host.absorb(value).to_string())),
                    Err(message) => Err(HostError::new(message).into()),
                }
            }
        });

        let h_sync = self.clone();
        let sync_fn = HostFunction::new(move |args, _call| {
            let host = h_sync.clone();
            let parsed = parse_call_args(&args);
            Returned::Block(Box::pin(async move {
                let (op, payload, state) = parsed?;
                host.save_state(state);
                match host.run_sync(&op, payload).await {
                    Ok(value) => Ok(HostValue::from(value.to_string())),
                    Err(message) => Err(HostError::new(message).into()),
                }
            }))
        });

        let h_cancel = self.clone();
        let cancel_fn = HostFunction::new(move |args, _call| {
            if let Some(HostValue::Number(id)) = args.first() {
                let id = *id as u64;
                let mut map = h_cancel.cancels.lock().unwrap_or_else(|p| p.into_inner());
                match map.remove(&id) {
                    Some(CancelSlot::Waiting(tx)) => {
                        let _ = tx.send(());
                    }
                    Some(CancelSlot::Cancelled) => {}
                    None => {
                        map.insert(id, CancelSlot::Cancelled);
                    }
                }
            }
            HostValue::Undefined
        });

        let h_log = self.clone();
        let log_fn = HostFunction::new(move |args, _call| {
            let level = args.first().and_then(HostValue::as_str).unwrap_or("log").to_string();
            let text = args
                .iter()
                .skip(1)
                .map(|v| v.as_str().map(str::to_string).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ");
            h_log.log(level, text);
            HostValue::Undefined
        });

        HostValue::object([
            ("async", HostValue::from(async_fn)),
            ("sync", HostValue::from(sync_fn)),
            ("cancel", HostValue::from(cancel_fn)),
            ("log", HostValue::from(log_fn)),
        ])
    }
}

fn parse_call_args(args: &[HostValue]) -> Result<(String, Value, Option<String>), HostValue> {
    let op = args.first().and_then(HostValue::as_str).unwrap_or_default().to_string();
    let raw = args.get(1).and_then(HostValue::as_str).unwrap_or("null");
    let payload: Value = serde_json::from_str(raw)
        .map_err(|e| HostValue::from(HostError::named("TypeError", e.to_string())))?;
    let state = args.get(2).and_then(HostValue::as_str).map(str::to_string);
    Ok((op, payload, state))
}

pub struct Host {
    pub ctx: ToolContext,
    pub tools: Arc<HashMap<String, Arc<dyn Tool>>>,
}

impl Host {
    pub async fn run(&self, job: Job) -> Outcome {
        let timeout_ms = job.timeout_ms;
        let job_tab = job.tab;
        let code = job.code.clone();
        let initial_state = job.state.clone();
        let start_url = self.current_url(job.tab).await;

        let (compiled, program_lines) = match engine::compile(&job.code) {
            Ok(compiled) => compiled,
            Err(diag) => {
                let mut aftermath = Aftermath { start_url, end_url: self.current_url(job_tab).await, ..Default::default() };
                if job_tab.is_none() {
                    aftermath.start_url = None;
                }
                return Outcome {
                    finished: Some(engine::compile_error_finished(&diag, initial_state)),
                    timed_out: None,
                    logs: Vec::new(),
                    dropped_logs: 0,
                    warnings: Vec::new(),
                    images: ImageStore::default(),
                    aftermath,
                };
            }
        };

        let budget = TimeoutBudget::new(timeout_ms);
        let run_host = Arc::new(RunHost {
            ctx: self.ctx.clone(),
            tools: self.tools.clone(),
            slots: Arc::new(Semaphore::new(MAX_INFLIGHT_TOOLS)),
            budget: budget.clone(),
            collected: Mutex::new(Collected::default()),
            cancels: Mutex::new(HashMap::new()),
        });
        let host_for_rt = run_host.clone();
        let rt = engine::runtime_for(move || host_for_rt.to_host_value(), program_lines);
        let options = engine::program_options(&job);
        let mut prog = Box::pin(rt.program(&compiled, &options).run_async());

        let run_result = loop {
            let deadline = budget.deadline();
            tokio::select! {
                biased;
                res = &mut prog => break Some(res),
                _ = async {
                    match deadline {
                        Some(until) => tokio::time::sleep_until(until).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if budget.is_expired() {
                        drop(prog);
                        break None;
                    }
                }
                _ = budget.notify.notified() => {}
            }
        };

        let mut col = std::mem::take(&mut *run_host.collected.lock().unwrap_or_else(|p| p.into_inner()));
        let (finished, timed_out) = match run_result {
            None => (
                Some(Finished { report: None, stopped: None, state: col.last_state.take() }),
                Some(timeout_ms),
            ),
            Some(Err(_interrupted)) => (
                Some(Finished { report: None, stopped: Some("cancelled".into()), state: col.last_state.take() }),
                None,
            ),
            Some(Ok(ps_outcome)) => {
                for warning in &ps_outcome.warnings {
                    let text = engine::format_warning(warning);
                    if !col.warnings.contains(&text) {
                        col.warnings.push(text);
                    }
                }
                let finished = match ps_outcome.json() {
                    Ok(mut report) => {
                        let state = report
                            .as_object_mut()
                            .and_then(|map| map.remove("state"))
                            .and_then(|v| v.as_str().map(str::to_string))
                            .or_else(|| col.last_state.take());
                        engine::enrich_report_error(&mut report, &code);
                        Finished { report: Some(report), stopped: None, state }
                    }
                    Err(diag) => engine::fatal_finished(&diag, col.last_state.take()),
                };
                (Some(finished), None)
            }
        };

        let ended_on = match finished.as_ref().and_then(|f| f.report.as_ref()) {
            Some(report) => report["tab"].as_i64(),
            None => job_tab,
        };
        col.aftermath.start_url = if job_tab.is_none() { None } else { start_url };
        col.aftermath.end_url = self.current_url(ended_on).await;

        Outcome {
            finished,
            timed_out,
            logs: col.logs,
            dropped_logs: col.dropped_logs,
            warnings: col.warnings,
            images: col.images,
            aftermath: col.aftermath,
        }
    }

    /// The URL of the tab `page` stands for, without attaching anything.
    async fn current_url(&self, tab: Option<TabId>) -> Option<String> {
        let tab = tab?;
        Some(self.ctx.browser.tabs().await.ok()?.into_iter().find(|t| t.tab == tab)?.url)
    }
}

fn is_handoff(op: &str, payload: &Value) -> bool {
    op == "tool" && matches!(payload["name"].as_str(), Some("handoff" | "demonstrate"))
}

/// The tab a tool payload names, a chosen id like `work-mail` included.
pub(crate) fn tab_argument(ctx: &ToolContext, payload: &Value) -> anyhow::Result<TabId> {
    match payload.get("tab") {
        None | Some(Value::Null) => anyhow::bail!(browse_core::MISSING_TAB),
        Some(value) => ctx.browser.resolve_tab(value),
    }
}

async fn run_async(ctx: ToolContext, tools: Arc<HashMap<String, Arc<dyn Tool>>>, op: &str, payload: Value) -> Result<Value, String> {
    match op {
        "tool" => {
            let name = payload["name"].as_str().unwrap_or_default();
            let Some(tool) = tools.get(name).cloned() else { return Err(format!("browse has no tool named {name}")) };
            let mut args = payload.get("args").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
            if let Some(map) = args.as_object_mut() {
                map.retain(|_, v| !v.is_null());
                if let Some(value) = map.get_mut("tab").filter(|v| v.is_string()) {
                    let tab = ctx.browser.resolve_tab(value).map_err(|e| format!("{e:#}"))?;
                    *value = json!(tab);
                }
                if let Some(Value::Array(list)) = map.get_mut("tabs") {
                    for value in list.iter_mut().filter(|v| v.is_string()) {
                        let tab = ctx.browser.resolve_tab(value).map_err(|e| format!("{e:#}"))?;
                        *value = json!(tab);
                    }
                }
            }
            let output = tool.call(ctx, args).await.map_err(|e| format!("{e:#}"))?;
            let text = output.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
            if output.is_error {
                return Err(if text.is_empty() { format!("{name} failed") } else { text });
            }
            // A result cut to fit the agent's context (eval over its cap) would reach the script as broken JSON text
            // with a marker inside: fail the call instead, so nothing is silently saved or used half.
            if let Some(note) = output.structured_content.as_ref().and_then(|s| s.get("truncated")).and_then(Value::as_str) {
                return Err(format!("{name}: {note} (a script gets the whole result or this error; for a large value, slice it in the page and call once per part)"));
            }
            let images: Vec<Value> = output
                .content
                .iter()
                .filter_map(|c| if let Content::Image { data, mime_type } = c { Some(json!({ "mimeType": mime_type, "data": data })) } else { None })
                .collect();
            Ok(json!({ "tool": name, "text": text, "images": images }))
        }
        // `page.bringToFront()`: through the browser's guarded path, so a refusal (a read-only tab, or the relay's
        // foreground switch off) comes back here as an error the prelude reports as a warning.
        "foreground" => {
            let tab = tab_argument(&ctx, &payload).map_err(|e| format!("{e:#}"))?;
            ctx.browser.bring_to_front(tab).await.map(|_| Value::Null).map_err(|e| format!("{e:#}"))
        }
        "query" => crate::query::run(&ctx, &payload).await.map_err(|e| format!("{e:#}")),
        other => Err(format!("unknown operation {other}")),
    }
}