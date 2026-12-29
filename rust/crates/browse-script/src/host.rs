//! The async side of an execute: drives the pure-Rust `psychoscript` program directly on Tokio, runs browse calls with
//! the execute's own `ToolContext` (same browser, file roots and checks as a direct call), keeps the overall timeout
//! (paused while a handoff waits on the user), and collects logs, images and what happened to the page.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use browse_core::{Content, TabId, Tool, ToolContext};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use psychoscript::{HostError, HostFunction, HostValue, Returned};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};

use crate::engine::{self, Finished, Job};
use crate::files;

const MAX_LOGS: usize = 200;
const MAX_LOG_CHARS: usize = 2_000;
/// Caps concurrent in-flight tool calls launched by one script (e.g. `Promise.all` loops).
const MAX_INFLIGHT_TOOLS: usize = 16;
/// Caps concurrent blocking script compilations across runs so huge sources cannot saturate Tokio's blocking pool.
const MAX_CONCURRENT_COMPILES: usize = 4;
/// Caps queued async host calls (tools, queries, timers) per run outside the VM heap budget.
const MAX_PENDING_CALLS: usize = 256;
/// Caps aggregate raw JSON payload bytes held by queued host calls outside the VM heap budget.
const MAX_PENDING_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Bounds the host-side `state` mirror kept for termination-time capture (matches `lib::MAX_STATE` plus headroom).
const MAX_STATE_MIRROR_BYTES: usize = 1024 * 1024 + 65_536;
/// Bounds how many screenshots one `execute` run keeps in memory (returned results already cap at 20).
const MAX_RETAINED_IMAGES: usize = 32;
const MAX_RETAINED_IMAGE_BYTES: usize = 64 * 1024 * 1024;

static COMPILE_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_COMPILES)));

/// Cancels the dedicated VM driver thread when dropped (timeout, abort, or outer future cancellation) so Tokio
/// workers are never blocked by synchronous JS work or uninterruptible native ops (such as regex backtracking).
struct CancelDriver(Option<oneshot::Sender<()>>);

impl Drop for CancelDriver {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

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

/// Bounds queued async host calls and their aggregate payload memory outside the VM heap limit.
#[derive(Default)]
struct PendingQuota {
    inner: Mutex<(usize, usize)>,
}

impl PendingQuota {
    fn try_acquire(self: &Arc<Self>, bytes: usize) -> Result<PendingGuard, HostValue> {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let (calls, total_bytes) = &mut *guard;
        if *calls >= MAX_PENDING_CALLS {
            return Err(HostError::new(format!(
                "too many pending host calls ({MAX_PENDING_CALLS} limit); await earlier calls before starting more"
            ))
            .into());
        }
        if total_bytes.saturating_add(bytes) > MAX_PENDING_PAYLOAD_BYTES {
            return Err(HostError::new(format!(
                "pending host call payloads exceed {} MB limit; await earlier calls before queueing more",
                MAX_PENDING_PAYLOAD_BYTES / (1024 * 1024)
            ))
            .into());
        }
        *calls += 1;
        *total_bytes += bytes;
        Ok(PendingGuard { quota: self.clone(), bytes })
    }
}

struct PendingGuard {
    quota: Arc<PendingQuota>,
    bytes: usize,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut guard = self.quota.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.0 = guard.0.saturating_sub(1);
        guard.1 = guard.1.saturating_sub(self.bytes);
    }
}

/// Host-side mirror of `state` updated synchronously by reactive setters so mutations survive fatal termination
/// (`SliceExceeded`, unsettled promise deadlock, `MemoryLimitExceeded`, overall timeout).
#[derive(Default)]
struct StateMirror {
    map: Map<String, Value>,
    key_bytes: HashMap<String, usize>,
    approx_bytes: usize,
    dirty: bool,
    too_large: bool,
}

impl StateMirror {
    fn from_initial(raw: &str) -> Self {
        let mut mirror = Self::default();
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
            for (k, v) in obj {
                let entry_bytes = k.len() + v.to_string().len() + 4;
                mirror.approx_bytes = mirror.approx_bytes.saturating_add(entry_bytes);
                mirror.key_bytes.insert(k.clone(), entry_bytes);
                mirror.map.insert(k, v);
            }
        }
        mirror
    }

    fn set_key(&mut self, key: String, raw_json: &str) {
        self.dirty = true;
        if self.too_large {
            return;
        }
        let entry_bytes = key.len().saturating_add(raw_json.len()).saturating_add(4);
        let prev_bytes = self.key_bytes.get(&key).copied().unwrap_or(0);
        let next_total = self.approx_bytes.saturating_sub(prev_bytes).saturating_add(entry_bytes);
        if next_total > MAX_STATE_MIRROR_BYTES {
            self.too_large = true;
            self.map.clear();
            self.key_bytes.clear();
            self.approx_bytes = 0;
            return;
        }
        if let Ok(val) = serde_json::from_str::<Value>(raw_json) {
            self.approx_bytes = next_total;
            self.key_bytes.insert(key.clone(), entry_bytes);
            self.map.insert(key, val);
        }
    }

    fn delete_key(&mut self, key: &str) {
        self.dirty = true;
        if let Some(prev) = self.key_bytes.remove(key) {
            self.approx_bytes = self.approx_bytes.saturating_sub(prev);
        }
        self.map.remove(key);
    }

    fn to_json_if_dirty(&self) -> Option<String> {
        if !self.dirty || self.too_large {
            return None;
        }
        Some(Value::Object(self.map.clone()).to_string())
    }
}

#[derive(Default)]
struct Collected {
    logs: Vec<(String, String)>,
    dropped_logs: usize,
    warnings: Vec<String>,
    images: ImageStore,
    aftermath: Aftermath,
    state_mirror: StateMirror,
}

enum CancelSlot {
    /// `host.cancel(id)` arrived before the queued sleep future started.
    Cancelled,
    /// The sleep future is running and listening on this channel.
    Waiting(oneshot::Sender<()>),
}

/// A host call handed back from the script's thread to run in `Host::run`'s task.
type HostCall = Pin<Box<dyn Future<Output = ()> + Send>>;

struct RunHost {
    /// Host calls go back to `Host::run`'s task, so they see the caller's task-locals (the relay's own tools need
    /// them); the script itself runs on its own thread, where none are set.
    calls: mpsc::UnboundedSender<HostCall>,
    ctx: ToolContext,
    tools: Arc<HashMap<String, Arc<dyn Tool>>>,
    slots: Arc<Semaphore>,
    quota: Arc<PendingQuota>,
    budget: Arc<TimeoutBudget>,
    collected: Mutex<Collected>,
    cancels: Mutex<HashMap<u64, CancelSlot>>,
}

impl RunHost {
    /// Runs `call` in `Host::run`'s task and waits for its result. Fails once the execute has ended.
    async fn in_host_task(&self, call: impl Future<Output = Result<Value, String>> + Send + 'static) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let call: HostCall = Box::pin(async move {
            let _ = tx.send(call.await);
        });
        if self.calls.send(call).is_err() {
            return Err("execute has ended".into());
        }
        rx.await.unwrap_or_else(|_| Err("execute has ended".into()))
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
    fn absorb(&self, value: Value, count_handoff: bool) -> Value {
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
            if count_handoff {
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
            "tool" => {
                let user = is_handoff(op, &payload);
                run_async(self.ctx.clone(), self.tools.clone(), op, payload)
                    .await
                    .map(|value| self.absorb(value, user))
            }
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
            // Parse arguments and enforce quota synchronously, then drop `args` before creating the async future so
            // queued calls never retain raw HostValue vectors across awaits.
            enum Prepared {
                Sleep { ms: u64, cancel_id: Option<u64>, _guard: PendingGuard },
                Call { op: String, payload: Value, _guard: PendingGuard },
                Err(HostValue),
            }
            let prepared = match parse_call_args(&args) {
                Err(err) => Prepared::Err(err),
                Ok((op, payload, raw_bytes)) => {
                    if op == "sleep" {
                        let ms = payload["ms"].as_f64().unwrap_or(0.0).clamp(0.0, 24.0 * 3600.0 * 1000.0) as u64;
                        let cancel_id = payload["cancelId"].as_u64();
                        drop(payload);
                        match host.quota.try_acquire(0) {
                            Ok(guard) => Prepared::Sleep { ms, cancel_id, _guard: guard },
                            Err(err) => Prepared::Err(err),
                        }
                    } else {
                        match host.quota.try_acquire(raw_bytes) {
                            Ok(guard) => Prepared::Call { op, payload, _guard: guard },
                            Err(err) => Prepared::Err(err),
                        }
                    }
                }
            };
            drop(args);

            async move {
                match prepared {
                    Prepared::Err(err) => Err(err),
                    Prepared::Sleep { ms, cancel_id, _guard } => {
                        if let Some(cancel_id) = cancel_id {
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
                                    _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                                    _ = rx => {}
                                }
                                host.cancels.lock().unwrap_or_else(|p| p.into_inner()).remove(&cancel_id);
                            }
                        } else {
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        }
                        Ok(HostValue::from("null"))
                    }
                    Prepared::Call { op, payload, _guard } => {
                        let task_host = host.clone();
                        let result = host
                            .in_host_task(async move {
                                let host = task_host;
                                let user = is_handoff(&op, &payload);
                                let _handoff = user.then(|| host.budget.enter_handoff());
                                let _permit = if op == "tool" && !user {
                                    host.slots.clone().acquire_owned().await.ok()
                                } else {
                                    None
                                };
                                run_async(host.ctx.clone(), host.tools.clone(), &op, payload)
                                    .await
                                    .map(|value| host.absorb(value, user))
                            })
                            .await;
                        match result {
                            Ok(value) => Ok(HostValue::from(value.to_string())),
                            Err(message) => Err(HostError::new(message).into()),
                        }
                    }
                }
            }
        });

        let h_sync = self.clone();
        let sync_fn = HostFunction::new(move |args, _call| {
            let host = h_sync.clone();
            let parsed = parse_call_args(&args).and_then(|(op, payload, raw_bytes)| {
                let guard = host.quota.try_acquire(raw_bytes)?;
                Ok((op, payload, guard))
            });
            drop(args);
            Returned::Block(Box::pin(async move {
                let (op, payload, _guard) = parsed?;
                let task_host = host.clone();
                match host.in_host_task(async move { task_host.run_sync(&op, payload).await }).await {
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

        let reactive_fn = HostFunction::direct(|ctx, args| {
            ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
        });

        let h_state_set = self.clone();
        let state_set_fn = HostFunction::new(move |args, _call| {
            if let Some(key) = args.first().and_then(HostValue::as_str) {
                let mut col = h_state_set.collected.lock().unwrap_or_else(|p| p.into_inner());
                match args.get(1).and_then(HostValue::as_str) {
                    Some(raw_json) => col.state_mirror.set_key(key.to_string(), raw_json),
                    None => col.state_mirror.delete_key(key),
                }
            }
            HostValue::Undefined
        });

        let h_state_del = self.clone();
        let state_del_fn = HostFunction::new(move |args, _call| {
            if let Some(key) = args.first().and_then(HostValue::as_str) {
                h_state_del
                    .collected
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .state_mirror
                    .delete_key(key);
            }
            HostValue::Undefined
        });

        HostValue::object([
            ("async", HostValue::from(async_fn)),
            ("sync", HostValue::from(sync_fn)),
            ("cancel", HostValue::from(cancel_fn)),
            ("log", HostValue::from(log_fn)),
            ("reactive", HostValue::from(reactive_fn)),
            ("stateSet", HostValue::from(state_set_fn)),
            ("stateDelete", HostValue::from(state_del_fn)),
        ])
    }
}

fn parse_call_args(args: &[HostValue]) -> Result<(String, Value, usize), HostValue> {
    let op = args.first().and_then(HostValue::as_str).unwrap_or_default().to_string();
    let raw = args.get(1).and_then(HostValue::as_str).unwrap_or("null");
    let raw_bytes = raw.len();
    if raw_bytes > MAX_PENDING_PAYLOAD_BYTES {
        return Err(HostError::new(format!(
            "host call payload exceeds {} MB limit",
            MAX_PENDING_PAYLOAD_BYTES / (1024 * 1024)
        ))
        .into());
    }
    let payload: Value = serde_json::from_str(raw)
        .map_err(|e| HostValue::from(HostError::named("TypeError", e.to_string())))?;
    Ok((op, payload, raw_bytes))
}

async fn compile_bounded(
    code: String,
    budget: &TimeoutBudget,
) -> Option<Result<(psychoscript::Compiled, (u32, u32)), psychoscript::Diagnostic>> {
    let permit = match budget.deadline() {
        Some(until) => tokio::time::timeout_at(until, COMPILE_SLOTS.clone().acquire_owned())
            .await
            .ok()?
            .ok()?,
        None => COMPILE_SLOTS.clone().acquire_owned().await.ok()?,
    };
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        engine::compile(&code)
    });
    match budget.deadline() {
        Some(until) => match tokio::time::timeout_at(until, handle).await {
            Ok(Ok(res)) => Some(res),
            Ok(Err(_)) => None,
            Err(_) => None,
        },
        None => handle.await.ok(),
    }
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
        // Start overall wall-clock budget before compilation so compilation is accounted against `timeoutMs`.
        let budget = TimeoutBudget::new(timeout_ms);
        let start_url = self.current_url(job.tab).await;

        let compiled_result = compile_bounded(job.code.clone(), &budget).await;
        let (compiled, program_lines) = match compiled_result {
            None => {
                let mut aftermath =
                    Aftermath { start_url, end_url: self.current_url(job_tab).await, ..Default::default() };
                if job_tab.is_none() {
                    aftermath.start_url = None;
                }
                return Outcome {
                    finished: Some(Finished { report: None, stopped: None, state: None }),
                    timed_out: Some(timeout_ms),
                    logs: Vec::new(),
                    dropped_logs: 0,
                    warnings: Vec::new(),
                    images: ImageStore::default(),
                    aftermath,
                };
            }
            Some(Err(diag)) => {
                let mut aftermath =
                    Aftermath { start_url, end_url: self.current_url(job_tab).await, ..Default::default() };
                if job_tab.is_none() {
                    aftermath.start_url = None;
                }
                return Outcome {
                    finished: Some(engine::compile_error_finished(&diag, initial_state, job_tab)),
                    timed_out: None,
                    logs: Vec::new(),
                    dropped_logs: 0,
                    warnings: Vec::new(),
                    images: ImageStore::default(),
                    aftermath,
                };
            }
            Some(Ok(compiled)) => compiled,
        };

        if budget.is_expired() {
            let mut aftermath =
                Aftermath { start_url, end_url: self.current_url(job_tab).await, ..Default::default() };
            if job_tab.is_none() {
                aftermath.start_url = None;
            }
            return Outcome {
                finished: Some(Finished { report: None, stopped: None, state: None }),
                timed_out: Some(timeout_ms),
                logs: Vec::new(),
                dropped_logs: 0,
                warnings: Vec::new(),
                images: ImageStore::default(),
                aftermath,
            };
        }

        let (calls_tx, mut calls_rx) = mpsc::unbounded_channel::<HostCall>();
        let run_host = Arc::new(RunHost {
            calls: calls_tx,
            ctx: self.ctx.clone(),
            tools: self.tools.clone(),
            slots: Arc::new(Semaphore::new(MAX_INFLIGHT_TOOLS)),
            quota: Arc::new(PendingQuota::default()),
            budget: budget.clone(),
            collected: Mutex::new(Collected {
                state_mirror: StateMirror::from_initial(&initial_state),
                ..Default::default()
            }),
            cancels: Mutex::new(HashMap::new()),
        });
        let host_for_rt = run_host.clone();
        let rt = engine::runtime_for(move || host_for_rt.to_host_value(), program_lines);
        let options = engine::program_options(&job);
        let program = rt.program(&compiled, &options);

        let rt_handle = tokio::runtime::Handle::current();
        let (done_tx, mut done_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let mut cancel_driver = CancelDriver(Some(cancel_tx));

        let spawn_res = std::thread::Builder::new().name("browse-script-vm".into()).spawn(move || {
            let res = rt_handle.block_on(async move {
                let mut prog = Box::pin(program.run_async());
                tokio::select! {
                    biased;
                    _ = cancel_rx => None,
                    res = &mut prog => Some(res),
                }
            });
            let _ = done_tx.send(res);
        });
        if let Err(err) = spawn_res {
            let mut aftermath =
                Aftermath { start_url, end_url: self.current_url(job_tab).await, ..Default::default() };
            if job_tab.is_none() {
                aftermath.start_url = None;
            }
            return Outcome {
                finished: Some(Finished {
                    report: None,
                    stopped: Some(format!("failed to start script thread: {err}")),
                    state: None,
                }),
                timed_out: None,
                logs: Vec::new(),
                dropped_logs: 0,
                warnings: Vec::new(),
                images: ImageStore::default(),
                aftermath,
            };
        }

        // The script's host calls run here, in the caller's task; whatever is still running when the script ends, times
        // out or is cancelled is dropped with this set.
        let mut running = FuturesUnordered::<HostCall>::new();
        let run_result = loop {
            let deadline = budget.deadline();
            tokio::select! {
                biased;
                res = &mut done_rx => {
                    cancel_driver.0 = None;
                    break res.ok().flatten();
                }
                _ = async {
                    match deadline {
                        Some(until) => tokio::time::sleep_until(until).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if budget.is_expired() {
                        drop(cancel_driver);
                        break None;
                    }
                }
                _ = budget.notify.notified() => {}
                Some(call) = calls_rx.recv() => running.push(call),
                Some(()) = running.next(), if !running.is_empty() => {}
            }
        };

        drop(running);
        drop(calls_rx);
        let mut col = std::mem::take(&mut *run_host.collected.lock().unwrap_or_else(|p| p.into_inner()));
        let (finished, timed_out) = match run_result {
            None => (
                Some(Finished { report: None, stopped: None, state: col.state_mirror.to_json_if_dirty() }),
                Some(timeout_ms),
            ),
            Some(Err(_interrupted)) => (
                Some(Finished {
                    report: None,
                    stopped: Some("cancelled".into()),
                    state: col.state_mirror.to_json_if_dirty(),
                }),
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
                            .and_then(|v| v.as_str().map(str::to_string));
                        engine::enrich_report_error(&mut report, &code);
                        Finished { report: Some(report), stopped: None, state }
                    }
                    Err(diag) => engine::fatal_finished(&diag, col.state_mirror.to_json_if_dirty(), job_tab),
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
    if op != "tool" {
        return false;
    }
    let Some(name) = payload["name"].as_str() else { return false };
    let args = payload.get("args").unwrap_or(&Value::Null);
    matches!(name, "handoff" | "demonstrate") && !browse_core::is_handoff_cancel(name, args)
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
            let cancels_handoff = browse_core::is_handoff_cancel(name, &args);
            if let Some(map) = args.as_object_mut() {
                // Keep explicit `null` for `handoff`'s `action` and `handoffId` so it fails instead of defaulting.
                map.retain(|k, v| !v.is_null() || (name == "handoff" && matches!(k.as_str(), "action" | "handoffId")));
                if let Some(value) = map.get_mut("tab").filter(|v| v.is_string()) {
                    let tab = if cancels_handoff {
                        ctx.browser.resolve_tab_for_cancel(value)
                    } else {
                        ctx.browser.resolve_tab(value)
                    }
                    .map_err(|e| format!("{e:#}"))?;
                    *value = json!(tab);
                }
                if let Some(Value::Array(list)) = map.get_mut("tabs") {
                    for value in list.iter_mut().filter(|v| v.is_string()) {
                        let tab = ctx.browser.resolve_tab(value).map_err(|e| format!("{e:#}"))?;
                        *value = json!(tab);
                    }
                }
            }
            // Results inside a script carry no `page`; a target error still ends with the outline (Labs).
            let output = browse_page::in_script(name, tool.call(ctx, args)).await.map_err(|e| format!("{e:#}"))?;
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
        "box" => crate::query::bounding_box(&ctx, &payload).await.map_err(|e| format!("{e:#}")),
        other => Err(format!("unknown operation {other}")),
    }
}
