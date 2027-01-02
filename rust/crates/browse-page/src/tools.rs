//! The page tools: typed, composable calls for agents scripting the browser from code.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use browse_core::{Browser, Delivery, DragOutcome, EvictionBudget, SideEffect, TabId, TabInfo, TabOptions, Tool, ToolContext, ToolOutput, ToolSpec};
use serde_json::{Map, Value, json};

use crate::actions::{self, PointerOptions};
use crate::aftermath::{self, AfterOptions};
use crate::human::Point;
use crate::input::{Input, Interrupted};
use crate::eval;
use crate::emulate::emulate;
use crate::schemas::*;
use crate::scrolling;
use crate::select::{select, select_by_key, select_options};
use crate::upload::upload;
use crate::webmcp::webmcp;
use crate::navigation::{self, NavResult, WaitUntil};
use crate::page::{self, Arg, DialogPolicy, TabPage, truncate, v};
use crate::snapshot;
use crate::state::{self, PageTab};
use crate::target::{self, ResolveOptions, Spec};

type Future_<'a> = Pin<Box<dyn Future<Output = Result<ToolOutput>> + Send + 'a>>;
type Handler = fn(ToolContext, Value) -> Future_<'static>;

struct PageTool {
    name: &'static str,
    description: &'static str,
    schema: fn() -> Value,
    handler: Handler,
}

/// The tools that act on the page like a person. A read-only tab refuses them before any CDP work: some of them
/// (`select`, `fill` on selects and date-like inputs, `upload`) would otherwise succeed through Runtime JavaScript,
/// which read-only tabs allow because snapshots need it.
const INPUT_TOOLS: &[&str] = &["click", "fill", "type", "press", "select", "hover", "drag", "upload"];

#[async_trait]
impl Tool for PageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.into(), description: self.description.into(), input_schema: (self.schema)(), output_schema: output_schema(self.name) }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput> {
        let args = if args.is_null() { json!({}) } else { args };
        // Every call is bounded as a whole, so a browser or relay that stops answering can't hold it past its
        // timeout (each tool's own waits finish well inside this; `type` and `press` also get time for every key).
        let limit = overall_limit(self.name, &args).saturating_add(open_grace(&*ctx.browser, self.name, &args).await);
        let (hint_ctx, tab, call_args) = (ctx.clone(), args.get("tab").cloned(), args.clone());
        match tokio::time::timeout(limit, async {
            // Input tools are refused before any CDP work. `read_only` waits for a tab that is still reconnecting
            // or being restored, so its wait is inside the same timeout as the call.
            if (INPUT_TOOLS.contains(&self.name) || self.name == "scroll")
                && let Some(tab) = args.get("tab").and_then(|t| ctx.browser.resolve_tab(t).ok())
            {
                ctx.check_input(tab, self.name, self.name == "scroll").await?;
            }
            let args = actions::frame_arg(&ctx, self.name, args).await?;
            (self.handler)(ctx, args).await
        })
        .await
        {
            Ok(Ok(output)) => Ok(crate::outline::with_page(&hint_ctx, self.name, &call_args, output).await),
            Ok(Err(error)) => {
                let fresh = match crate::stale::fresh_snapshot(&hint_ctx, &call_args, &error).await {
                    Some(fresh) => Some(fresh),
                    None => crate::outline::on_miss(&hint_ctx, &call_args, &error).await,
                };
                Ok(ToolOutput::error(page::call_error(&hint_ctx, tab.as_ref(), error).await + fresh.as_deref().unwrap_or("")))
            }
            Err(_) => Ok(ToolOutput::error(page::overall_timeout(&hint_ctx, tab.as_ref(), self.name, limit).await)),
        }
    }
}

pub fn tools() -> Vec<Arc<dyn Tool>> {
    let list: Vec<PageTool> = vec![
        PageTool { name: "navigate", description: NAVIGATE, schema: navigate_schema, handler: |c, a| Box::pin(navigate(c, a)) },
        PageTool { name: "snapshot", description: SNAPSHOT, schema: snapshot_schema, handler: |c, a| Box::pin(snapshot_tool(c, a)) },
        PageTool { name: "click", description: CLICK, schema: click_schema, handler: |c, a| Box::pin(click(c, a)) },
        PageTool { name: "fill", description: FILL, schema: fill_schema, handler: |c, a| Box::pin(fill(c, a)) },
        PageTool { name: "type", description: TYPE, schema: type_schema, handler: |c, a| Box::pin(type_tool(c, a)) },
        PageTool { name: "press", description: PRESS, schema: press_schema, handler: |c, a| Box::pin(press(c, a)) },
        PageTool { name: "select", description: SELECT, schema: select_schema, handler: |c, a| Box::pin(select(c, a)) },
        PageTool { name: "hover", description: HOVER, schema: hover_schema, handler: |c, a| Box::pin(hover(c, a)) },
        PageTool { name: "drag", description: DRAG, schema: drag_schema, handler: |c, a| Box::pin(drag(c, a)) },
        PageTool { name: "scroll", description: SCROLL, schema: scroll_schema, handler: |c, a| Box::pin(scroll(c, a)) },
        PageTool { name: "eval", description: EVAL, schema: eval_schema, handler: |c, a| Box::pin(eval(c, a)) },
        PageTool { name: "wait_for", description: WAIT_FOR, schema: wait_for_schema, handler: |c, a| Box::pin(wait_for(c, a)) },
        PageTool { name: "dialog", description: DIALOG, schema: dialog_schema, handler: |c, a| Box::pin(dialog(c, a)) },
        PageTool { name: "upload", description: UPLOAD, schema: upload_schema, handler: |c, a| Box::pin(upload(c, a)) },
        PageTool { name: "emulate", description: EMULATE, schema: emulate_schema, handler: |c, a| Box::pin(emulate(c, a)) },
        PageTool { name: "webmcp", description: WEBMCP, schema: webmcp_schema, handler: |c, a| Box::pin(webmcp(c, a)) },
    ];
    list.into_iter().map(|tool| Arc::new(tool) as Arc<dyn Tool>).collect()
}

// Shared argument handling.

/// The most a whole tool call may take: its own timeout (or default) plus room for the work around it.
fn overall_limit(name: &str, args: &Value) -> Duration {
    let default_ms = match name {
        "navigate" | "eval" | "webmcp" => 30_000,
        // Large files go to the page in many chunks.
        "upload" => 120_000,
        _ => ACTION_TIMEOUT_MS,
    };
    let mut ms = (timeout_arg(args, default_ms).as_millis() as u64).max(default_ms.min(10_000));
    if name == "wait_for" {
        ms += args.get("ms").and_then(Value::as_u64).unwrap_or(0).min(120_000);
    }
    if name == "fill" {
        // Each field gets the timeout.
        let fields = args.get("fields").and_then(Value::as_array).map(Vec::len).unwrap_or(1).max(1) as u64;
        ms = ms.saturating_mul(fields);
    }
    ms = ms.saturating_add(actions::keys_ms(name, args));
    Duration::from_millis(ms.min(600_000) + 10_000)
}

/// For a `navigate` without `tab`, which opens one: lets the browser get ready, then asks how much extra time
/// opening that tab may take.
async fn open_grace(browser: &dyn Browser, name: &str, args: &Value) -> Duration {
    if name != "navigate" || args.get("tab").is_some_and(|tab| !tab.is_null()) {
        return Duration::ZERO;
    }
    let wanted = str_arg(args, "browser").map(str::trim).filter(|wanted| !wanted.is_empty());
    // As given: normalizing it can depend on what getting ready brings (see `Browser::accepts_scheme`).
    browser.prepare_open(wanted, str_arg(args, "url")).await;
    let url = str_arg(args, "url").and_then(|url| navigation::normalize_url(url, browser).ok());
    browser.open_grace(wanted, url.as_deref())
}

pub(crate) fn timeout_arg(args: &Value, default_ms: u64) -> Duration {
    // 0 means no limit, as in Playwright: wait as long as any single call may (5 minutes).
    let ms = args.get("timeout").and_then(Value::as_u64).unwrap_or(default_ms);
    Duration::from_millis(if ms == 0 { 300_000 } else { ms.min(300_000) })
}

pub(crate) fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(crate) fn bool_arg(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) const ACTION_TIMEOUT_MS: u64 = 10_000;

pub(crate) struct Ctx {
    pub(crate) ctx: ToolContext,
    /// browse-page's part of the tab's state (refs).
    pub(crate) tab_state: Arc<PageTab>,
    pub(crate) page: Arc<TabPage>,
}

impl Ctx {
    fn with_eviction(&self, budget: &EvictionBudget) -> Self {
        Self { ctx: self.ctx.clone(), tab_state: self.tab_state.clone(), page: self.page.with_eviction(budget.clone()) }
    }
}

/// The tab a call names (`tab` is required) and its page.
pub(crate) async fn open(ctx: &ToolContext, args: &Value) -> Result<Ctx> {
    open_tab(ctx, browse_core::require_tab(args)?).await
}

/// [open] for an input tool, re-checked once the tab is attached so no JS helper runs on a read-only or handoff tab.
pub(crate) async fn open_input(ctx: &ToolContext, args: &Value, name: &str) -> Result<Ctx> {
    open_input_with_eviction(ctx, args, name, None).await
}

async fn open_input_with_eviction(ctx: &ToolContext, args: &Value, name: &str, eviction: Option<&EvictionBudget>) -> Result<Ctx> {
    let tab = browse_core::require_tab(args)?;
    let tab_state = state::tab(ctx, tab).await?;
    let page = tab_state.page_with_eviction(ctx, eviction).await?;
    ctx.check_input(page.tab(), name, name == "scroll").await?;
    Ok(Ctx { ctx: ctx.clone(), tab_state, page })
}

async fn open_tab(ctx: &ToolContext, tab: i64) -> Result<Ctx> {
    let tab_state = state::tab(ctx, tab).await?;
    let page = tab_state.page(ctx).await?;
    Ok(Ctx { ctx: ctx.clone(), tab_state, page })
}

pub(crate) async fn human_enabled(ctx: &ToolContext, page: &TabPage) -> bool {
    match crate::human::override_from_env() {
        Some(value) => value,
        None => ctx.browser.human_input(page.tab()).await,
    }
}

pub(crate) fn json_output(value: Value) -> ToolOutput {
    ToolOutput::text(serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()))
}

pub(crate) fn result(base: Map<String, Value>, extra: Map<String, Value>) -> ToolOutput {
    let mut out = base;
    out.extend(extra);
    json_output(Value::Object(out))
}

pub(crate) fn map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Runs an input action, then reports what it changed. A dialog that opens mid-action ends the action normally.
pub(crate) async fn run_action<F>(c: &Ctx, options: AfterOptions, action: F) -> Result<ToolOutput>
where
    F: for<'a, 'b> FnOnce(&'a Ctx, &'a mut Input<'b>, &'a mut Map<String, Value>) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>,
{
    c.page.ensure_no_dialog().await?;
    let before = aftermath::before(&c.ctx, &c.page).await;
    let human = human_enabled(&c.ctx, &c.page).await;
    let layouts = c.ctx.browser.lab_enabled(c.page.tab(), crate::input::LAYOUTS_LAB).await;
    let mut base = Map::new();
    let outcome = {
        let mut input = Input::new(&c.page, human).await;
        input.set_layouts(layouts);
        let outcome = action(c, &mut input, &mut base).await;
        if outcome.as_ref().err().map(|e| e.downcast_ref::<Interrupted>().is_none()).unwrap_or(false) {
            input.reset().await;
        }
        outcome
    };
    match outcome {
        Ok(()) => {}
        Err(error) if error.downcast_ref::<Interrupted>().is_some() => {}
        Err(error) => {
            c.page.release().await;
            return Err(error);
        }
    }
    let extra = aftermath::after(&c.ctx, &c.page, &before, options).await;
    c.page.release().await;
    Ok(result(base, extra))
}

fn pointer_options(args: &Value, enabled: bool) -> PointerOptions {
    PointerOptions {
        timeout: timeout_arg(args, ACTION_TIMEOUT_MS),
        force: bool_arg(args, "force"),
        position: args.get("position").and_then(|p| Some(Point { x: p.get("x")?.as_f64()?, y: p.get("y")?.as_f64()? })),
        hit_test: true,
        enabled,
    }
}

fn modifiers_arg(args: &Value) -> Vec<String> {
    args.get("modifiers").and_then(Value::as_array).map(|a| a.iter().filter_map(|m| m.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

pub(crate) fn target_label(spec: &Spec, label: &str) -> Value {
    if label.is_empty() { json!(spec.label()) } else { json!(format!("{label} ({})", spec.label())) }
}

// navigate

/// Closes a tab `navigate` just opened when the call is dropped (cancelled or out of time) before it hands the tab
/// over: nobody would learn its id. Whatever outcome the call returns instead disarms it.
struct NewTabGuard {
    browser: Arc<dyn Browser>,
    tab: Option<TabId>,
}

impl NewTabGuard {
    fn disarm(&mut self) {
        self.tab = None;
    }

    async fn abandon(&mut self) {
        if let Some(tab) = self.tab.take() {
            let _ = self.browser.abandon_new_tab(tab).await;
        }
    }
}

impl Drop for NewTabGuard {
    fn drop(&mut self) {
        if let Some(tab) = self.tab.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let browser = self.browser.clone();
            runtime.spawn(async move { browser.abandon_new_tab(tab).await });
        }
    }
}

/// navigate with `tab` goes there in that tab; without, it opens a new agent tab for the URL and says its id.
async fn navigate(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    if args.get("tab").is_some_and(|tab| !tab.is_null()) {
        let given = TabOptions::given(&args);
        if !given.is_empty() {
            bail!("{} only apply when navigate opens a tab (without tab); this tab keeps the options it was opened with", given.join(", "));
        }
        let tab = browse_core::require_tab(&args)?;
        let action = str_arg(&args, "action").unwrap_or(if args.get("url").is_some() { "goto" } else { "" });
        return match open_tab(&ctx, tab).await {
            Ok(c) => Ok(json_output(Value::Object(navigate_in(&c, &args).await?))),
            Err(error) if action == "goto" && navigation::is_detached_or_protected(&error) => {
                let url = navigation::normalize_url(str_arg(&args, "url").ok_or_else(|| anyhow!("navigate needs a url"))?, &*ctx.browser)?;
                let wait = WaitUntil::parse(str_arg(&args, "waitUntil"))?;
                let out = navigation::rescue_goto(&ctx, tab, &url, wait, str_arg(&args, "referrer"), timeout_arg(&args, 30_000)).await?;
                Ok(json_output(Value::Object(out)))
            }
            Err(error) => Err(error),
        };
    }
    let action = str_arg(&args, "action").unwrap_or("goto");
    if action != "goto" {
        bail!("navigate {action} needs the tab to act on (`tab`); without tab, navigate opens a new tab at `url`");
    }
    let url = navigation::normalize_url(str_arg(&args, "url").ok_or_else(|| anyhow!("navigate needs a url (and `tab` to navigate an open tab; without it, it opens a new one)"))?, &*ctx.browser)?;
    let options = TabOptions { initial_url: Some(url.clone()), ..TabOptions::from_args(&args)? };
    // A read-only tab refuses navigations, so it opens straight at the URL.
    let info = ctx.browser.open_tab(options.read_only.then_some(url.as_str()), &options).await?;
    let mut guard = NewTabGuard { browser: ctx.browser.clone(), tab: Some(info.tab) };
    let loaded = load_new_tab(&ctx, &args, &info, options.read_only, &mut guard).await;
    guard.disarm();
    loaded
}

/// Loads a tab `navigate` just opened and reports it.
async fn load_new_tab(ctx: &ToolContext, args: &Value, info: &TabInfo, read_only: bool, guard: &mut NewTabGuard) -> Result<ToolOutput> {
    let output = |mut out: Map<String, Value>| {
        if let Some(browser) = &info.options.browser {
            out.insert("browser".into(), json!(browser));
        }
        json_output(Value::Object(out))
    };
    // Every failure goes through the match below, which decides whether the tab stays.
    let opened = async {
        let c = open_tab(ctx, info.tab).await?;
        if !read_only {
            return navigate_in(&c, args).await;
        }
        let mut out = Map::new();
        out.insert("tab".into(), json!(info.tab));
        out.insert("url".into(), json!(c.page.main_url()));
        aftermath::read_title(&c.page, &mut out).await;
        c.page.release().await;
        Ok(out)
    }
    .await;
    match opened {
        Ok(out) => Ok(output(out)),
        Err(error) if navigation::is_protected_ui_error(&error) => {
            // Another extension's UI (e.g. a passkey prompt) detached Chrome during Page.navigate: keep the live tab
            // alive and return its id with the protected-UI guidance so the agent can hand off to the user. If the
            // tab is gone or was blanked back to about:blank (e.g. by an allowlist violation), do not return a fake
            // success on the disallowed URL.
            let Some(live) = ctx
                .browser
                .tabs()
                .await
                .ok()
                .and_then(|tabs| tabs.into_iter().find(|t| t.tab == info.tab))
            else {
                return Err(error);
            };
            if live.url.is_empty() || live.url == "about:blank" {
                guard.abandon().await;
                return Err(error);
            }
            let mut out = Map::new();
            out.insert("tab".into(), json!(info.tab));
            out.insert("url".into(), json!(live.url));
            out.insert("warning".into(), json!(navigation::observation_warning(&error)));
            Ok(output(out))
        }
        Err(error) => {
            // Nothing to keep: nobody learned the id of a tab that failed to open.
            guard.abandon().await;
            Err(error)
        }
    }
}

async fn navigate_in(c: &Ctx, args: &Value) -> Result<Map<String, Value>> {
    let action = str_arg(args, "action").unwrap_or(if args.get("url").is_some() { "goto" } else { "" });
    let wait = WaitUntil::parse(str_arg(args, "waitUntil"))?;
    let timeout = timeout_arg(args, 30_000);
    // A beforeunload dialog (or one under an auto policy) is being answered in the background: let it finish.
    if c.page.dialog().is_some() && c.page.blocking_dialog().is_none() {
        c.page.wait_until(Duration::from_secs(3), Duration::from_millis(50), |page| page.dialog().is_none()).await;
    }
    c.page.ensure_no_dialog().await?;
    let before = aftermath::before(&c.ctx, &c.page).await;
    let mut out = Map::new();
    let nav = match action {
        "goto" => {
            let url = str_arg(args, "url").ok_or_else(|| anyhow!("navigate needs a url"))?;
            let url = navigation::normalize_url(url, &*c.ctx.browser)?;
            Some(navigation::goto(&c.page, &url, wait, timeout, str_arg(args, "referrer")).await?)
        }
        "back" | "forward" => {
            let nav = navigation::history(&c.page, if action == "back" { -1 } else { 1 }, wait, timeout).await?;
            if nav.is_none() {
                out.insert("note".into(), json!(format!("There is no page to go {action} to.")));
            }
            nav
        }
        "reload" => Some(navigation::reload(&c.page, wait, timeout, bool_arg(args, "ignoreCache")).await?),
        "" => bail!("navigate needs a url, or action back, forward or reload"),
        other => bail!("action must be goto, back, forward or reload; got {other:?}"),
    };
    match &nav {
        Some(NavResult { blocked: true, pending, .. }) => {
            if let Some(pending) = pending {
                out.insert("pending".into(), json!(pending));
            }
            out.insert(
                "warning".into(),
                json!(format!("Another extension's UI blocked verifying {wait}; inspect the page before repeating it.")),
            );
        }
        Some(NavResult { pending: Some(pending), .. }) => {
            navigation::record_nav_timeout(&mut out, Some(pending), Some(c.page.main_url().as_str()), wait, timeout);
        }
        Some(NavResult { timed_out: true, .. }) => {
            navigation::record_nav_timeout(&mut out, None, None, wait, timeout);
        }
        _ => {}
    }
    let extra = aftermath::describe(&c.ctx, &c.page, &before, AfterOptions::default()).await;
    let mut extra = extra;
    // While a navigation is pending Chrome holds commands for the page until it commits; don't wait on it.
    if c.page.dialog().is_none() && !extra.contains_key("title") && !extra.contains_key("warning") && c.page.pending_navigation().is_none() {
        aftermath::read_title(&c.page, &mut extra).await;
    }
    if let Some(warning) = out.remove("warning") {
        extra.entry("warning").or_insert(warning);
    }
    out.extend(extra);
    out.insert("tab".into(), json!(c.page.tab()));
    c.page.release().await;
    Ok(out)
}

// snapshot

async fn snapshot_tool(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let options = snapshot::Options::from_args(&args);
    let output = snapshot::snapshot(&c.page, &c.tab_state, &options).await;
    c.page.release().await;
    let text = output?;
    Ok(ToolOutput::text(if text.is_empty() { "(the page has nothing to show)".to_string() } else { text }))
}

// click / hover

async fn click(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "click").await?;
    let spec = Spec::from_args(&args);
    let point = actions::point_arg(&args);
    if spec.is_none() && point.is_none() {
        bail!("click needs a ref, a selector, or x and y");
    }
    let button = str_arg(&args, "button").unwrap_or("left").to_string();
    if !matches!(button.as_str(), "left" | "right" | "middle") {
        bail!("button must be left, right or middle");
    }
    let count = args.get("clickCount").and_then(Value::as_i64).unwrap_or(if bool_arg(&args, "double") { 2 } else { 1 }).clamp(1, 3);
    let hold = actions::hold_arg(&ctx, &args, count).await?;
    let plan = actions::ClickPlan { spec, point, button, count, hold, modifiers: modifiers_arg(&args), options: pointer_options(&args, true) };
    run_action(&c, AfterOptions::default(), move |c, input, out| Box::pin(async move { actions::click(&c.page, &c.tab_state, input, out, &plan).await })).await
}

async fn hover(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "hover").await?;
    let spec = Spec::from_args(&args);
    let point = actions::point_arg(&args);
    if spec.is_none() && point.is_none() {
        bail!("hover needs a ref, a selector, or x and y");
    }
    let options = pointer_options(&args, false);
    run_action(&c, AfterOptions { expect_navigation: false, ..AfterOptions::default() }, move |c, input, out| {
        Box::pin(async move {
            let at = match (&spec, point) {
                (Some(spec), _) => {
                    let (resolved, at) = actions::locate(&c.page, &c.tab_state, input, spec, options).await?;
                    out.insert("hovered".into(), target_label(spec, &resolved.label));
                    at
                }
                (None, Some(point)) => point,
                (None, None) => unreachable!(),
            };
            input.move_to(at, 1).await?;
            Ok(())
        })
    })
    .await
}

// fill

struct Field {
    spec: Spec,
    value: Option<String>,
    checked: Option<bool>,
}

/// Maximum length for typing editable fills key-by-key instead of a single `insertText`.
const MAX_TYPED_FILL_CHARS: usize = 64;

/// Whether a short, control-free value has at least one character mapped to a real key. `Input::type_text` emits key
/// events for mapped characters and falls back to `insert_text` only for individual unmapped ones (such as `'é'`).
fn is_typable_fill_text(text: &str, layouts: bool) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_TYPED_FILL_CHARS
        && text.chars().all(|c| !c.is_control())
        && text.chars().any(|c| crate::input::char_definition_in(c, layouts).is_some())
}

fn parse_field(value: &Value) -> Result<Field> {
    let spec = Spec::from_args(value).ok_or_else(|| anyhow!("each field needs a ref or a selector"))?;
    let text = match value.get("value") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        Some(_) => bail!("value must be a string"),
    };
    let checked = value.get("checked").and_then(Value::as_bool);
    if text.is_some() == checked.is_some() {
        bail!("give each field exactly one of value or checked ({})", spec.label());
    }
    Ok(Field { spec, value: text, checked })
}

async fn fill(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "fill").await?;
    let fields: Vec<Field> = match args.get("fields").and_then(Value::as_array) {
        Some(fields) => fields.iter().map(parse_field).collect::<Result<_>>()?,
        None => vec![parse_field(&args)?],
    };
    if fields.is_empty() {
        bail!("fill needs at least one field");
    }
    let timeout = timeout_arg(&args, ACTION_TIMEOUT_MS);
    let force = bool_arg(&args, "force");
    let submit = bool_arg(&args, "submit");
    run_action(&c, AfterOptions::default(), move |c, input, out| {
        Box::pin(async move {
            let mut filled: Vec<Value> = Vec::new();
            // Armed only after initial unblocked resolution succeeds inside `fill_one`, and never covers `submit`
            // pressing Enter so a passkey prompt opened by form submission is preserved.
            let mut fill_state = FillState { budget: EvictionBudget::new(c.page.tab()), armed: false, typed: false };
            for field in &fields {
                fill_state.typed = false;
                let (mut retried, attachment) = (false, c.page.attachment());
                let mut phase = input.phase(SideEffect::Fill);
                let res = fill_one_scoped(c, &mut phase, field, timeout, force, &mut fill_state).await;
                let mut delivery = phase.finish(res);
                // Retry after an autofill interrupt only before any text or click was dispatched for this field.
                if let Delivery::NotSent(error) = &delivery && !fill_state.typed && target::retry_after_interrupt(&c.page, &c.tab_state, &field.spec, error, attachment).await {
                    retried = true;
                    let mut phase = input.phase(SideEffect::Fill);
                    let res = fill_one_scoped(c, &mut phase, field, timeout, force, &mut fill_state).await;
                    delivery = phase.finish(res);
                }
                let typed = fill_state.typed;
                let result = match delivery {
                    Delivery::Acked(done) => Ok(done),
                    Delivery::NotSent(e) => {
                        let label = field.spec.label();
                        let any_prior = !filled.is_empty() || input.dispatched();
                        let e = if retried && !typed && !any_prior { target::interrupt_error(&c.page, &label, e, attachment) } else { e };
                        Err(actions::finish_fill_error(e, &label, typed, false, any_prior))
                    }
                    Delivery::Uncertain { err, .. } => Err(actions::finish_fill_error(err, &field.spec.label(), typed, true, !filled.is_empty())),
                };
                match result {
                    Ok(done) => filled.push(done),
                    Err(error) if fields.len() > 1 && error.downcast_ref::<Interrupted>().is_none() => {
                        let done: Vec<String> = filled.iter().map(|f| f["target"].as_str().map(str::to_string).unwrap_or_else(|| f["target"].to_string())).collect();
                        let before = if done.is_empty() { "No field was filled".to_string() } else { format!("Filled {}", done.join(", ")) };
                        bail!("{before}; then {} failed: {error}", field.spec.label());
                    }
                    Err(error) => return Err(error),
                }
            }
            if submit { actions::submit_enter(input, !filled.is_empty(), browse_core::SideEffect::Fill).await?; }
            out.insert("filled".into(), json!(filled));
            if submit {
                out.insert("submitted".into(), json!(true));
            }
            Ok(())
        })
    })
    .await
}

struct FillState {
    budget: EvictionBudget,
    armed: bool,
    typed: bool,
}

async fn fill_one_scoped(c: &Ctx, input: &mut Input<'_>, field: &Field, timeout: Duration, force: bool, state: &mut FillState) -> Result<Value> {
    if state.armed {
        let scoped_c = c.with_eviction(&state.budget);
        let mut scoped_input = input.with_eviction(Some(&state.budget));
        fill_one(&scoped_c, &mut scoped_input, field, timeout, force, state).await
    } else {
        fill_one(c, input, field, timeout, force, state).await
    }
}

async fn fill_one(c: &Ctx, input: &mut Input<'_>, field: &Field, timeout: Duration, force: bool, fill_state: &mut FillState) -> Result<Value> {
    let resolved = target::resolve(&c.page, &c.tab_state, &field.spec, ResolveOptions { timeout, act: true }).await?;
    let label = target_label(&field.spec, &resolved.label);
    let kind = c.page.call_element(&resolved.element, "kind", vec![], false).await?;
    let kind = kind.as_str().unwrap_or("other").to_string();
    match kind.as_str() {
        "checkbox" | "radio" => {
            let desired = match (&field.checked, &field.value) {
                (Some(checked), _) => *checked,
                (None, Some(value)) => !matches!(value.to_ascii_lowercase().as_str(), "false" | "off" | "no" | "0" | "unchecked" | ""),
                (None, None) => bail!("{} is a {kind}; pass checked: true or false", label),
            };
            let current = c.page.call_element(&resolved.element, "isChecked", vec![], true).await?.as_bool().unwrap_or(false);
            if current != desired {
                if kind == "radio" && !desired {
                    bail!("{} is a radio button; check another option instead of unchecking it", label);
                }
                let (_, at) = actions::locate(&c.page, &c.tab_state, input, &field.spec, PointerOptions { timeout, force, position: None, hit_test: true, enabled: true }).await?;
                input.click(at, "left", 1).await?;
                let now = c.page.call_element(&resolved.element, "isChecked", vec![], true).await.ok().and_then(|v| v.as_bool());
                if now == Some(current) {
                    bail!("Clicking {} did not change its checked state", label);
                }
            }
            Ok(json!({ "target": label, "checked": desired }))
        }
        "select" | "select-multiple" => {
            let value = field.value.as_ref().ok_or_else(|| anyhow!("{} is a select; pass the option's value or label as value", label))?;
            let options = [json!({ "valueOrLabel": value })];
            let selected = if kind == "select" && input.human() {
                match select_by_key(c, input, &resolved.element, &options).await? {
                    Some(selected) => Ok(selected),
                    None => select_options(c, &resolved.element, &options, timeout).await,
                }
            } else {
                select_options(c, &resolved.element, &options, timeout).await
            };
            if selected.is_ok() || selected.as_ref().is_err_and(crate::input::may_have_run) {
                input.mark_dispatched();
            }
            Ok(json!({ "target": label, "selected": selected? }))
        }
        "file" => bail!("{} is a file input; use upload", label),
        _ => {
            if field.checked.is_some() {
                bail!("{} is not a checkbox; pass value instead of checked", label);
            }
            let deadline = Instant::now() + timeout;
            actions::wait_editable(&c.page, &resolved, deadline, force).await?;
            let (resolved, point) = actions::ensure_reachable(&c.page, &c.tab_state, input, &field.spec, deadline, force).await?;
            // Initial unblocked target resolution + reachability succeeded: any foreign extension UI that opens now
            // during field focus/typing is an autofill popup and may be evicted.
            fill_state.armed = true;
            let page = c.page.with_eviction(fill_state.budget.clone());
            let mut input = input.with_eviction(Some(&fill_state.budget));
            let label = target_label(&field.spec, &resolved.label);
            let text = field.value.clone().unwrap_or_default();
            // Always re-read kind on the fresh element after ensure_reachable so both human typing and
            // prepare_fill's DOM-mutation check see its current type (non-string / old "input" fail closed).
            let kind = page.call_element(&resolved.element, "kind", vec![], false).await?.as_str().unwrap_or_default().to_string();
            let human = input.human();
            let is_editable_kind = matches!(kind.as_str(), "text-input" | "number" | "textarea" | "contenteditable");
            let is_typed_kind = matches!(kind.as_str(), "text-input" | "textarea" | "contenteditable")
                || (kind == "number" && page.driver().native_keyboard());
            let typed_fill = human && is_typed_kind && is_typable_fill_text(&text, input.layouts());
            // Child-frame contenteditable editors are clicked inside `prepare_fill`, which also waits for frame focus.
            let frame_editor = kind == "contenteditable" && resolved.element.frame != page.main_frame();
            if human
                && is_editable_kind
                && !frame_editor
                && let Some(at) = point
                && page.call_element(&resolved.element, "isFocused", vec![], false).await.ok().and_then(|v| v.as_bool()) != Some(true)
            {
                input.click(at, "left", 1).await?;
            }
            let state = actions::prepare_fill(&page, &mut input, &resolved.element, point, &kind, &text).await?;
            match state.as_str() {
                Some("needsinput") => {
                    // Input goes to whatever has focus: make sure that is the field.
                    if page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() != Some(true) {
                        bail!("{} did not take focus (it may be disabled, hidden, covered or not editable), so nothing was typed", label);
                    }
                    fill_state.typed = true;
                    let mut phase = input.phase(SideEffect::Fill);
                    let res = if text.is_empty() {
                        phase.press(if human { "Backspace" } else { "Delete" }).await
                    } else if typed_fill {
                        phase.type_text(&text, 0.0).await
                    } else {
                        phase.insert_text(&text).await
                    };
                    phase.finish(res).into_result()?;
                }
                Some("error:notconnected") => bail!("{} was removed from the page while filling it", label),
                _ => {}
            }
            let secret = page.call_element(&resolved.element, "isSecret", vec![], true).await.ok().and_then(|v| v.as_bool()).unwrap_or(true);
            if secret {
                return Ok(json!({ "target": label, "value": format!("[hidden: {} characters]", text.chars().count()) }));
            }
            Ok(json!({ "target": label, "value": truncate(&text, 80) }))
        }
    }
}

// type / press

async fn focus_target(
    c: &Ctx,
    input: &mut Input<'_>,
    args: &Value,
    arm_budget: Option<&EvictionBudget>,
    armed: Option<&mut bool>,
) -> Result<Option<Value>> {
    let Some(spec) = Spec::from_args(args) else { return Ok(None) };
    let timeout = timeout_arg(args, ACTION_TIMEOUT_MS);
    // A person clicks into a text field before typing, unless it already has focus. A click on a button, link,
    // checkbox or select would activate it before the key does, so those only take focus.
    let resolved = target::resolve(&c.page, &c.tab_state, &spec, ResolveOptions { timeout, act: true }).await?;
    if let Some(flag) = armed {
        *flag = true;
    }
    let page = match arm_budget {
        Some(budget) => c.page.with_eviction(budget.clone()),
        None => c.page.clone(),
    };
    let mut input = input.with_eviction(arm_budget);
    if input.human() && page.call_element(&resolved.element, "isTextEntry", vec![], true).await?.as_bool() == Some(true) {
        if page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() == Some(true) {
            return Ok(Some(target_label(&spec, &resolved.label)));
        }
        let (resolved, at) = actions::locate(&page, &c.tab_state, &mut input, &spec, pointer_options(args, true)).await?;
        let was_focused = page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() == Some(true);
        input.click(at, "left", 1).await?;
        let label = target_label(&spec, &resolved.label);
        // The click lands mid-field; typing into a field that wasn't focused appends, unless a position was given.
        if !was_focused && args.get("position").is_none() {
            page.call_element(&resolved.element, "caretToEnd", vec![], true).await?;
        }
        if page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() != Some(true) {
            // The click didn't focus it (a custom widget, or the click landed on a non-focusable part): focus it.
            page.call_element(&resolved.element, "focusForTyping", vec![], true).await?;
            if page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() != Some(true) {
                bail!("{} did not take focus (it may be disabled or not focusable), so no keys were sent", label);
            }
        }
        return Ok(Some(label));
    }
    let label = target_label(&spec, &resolved.label);
    let focused = page.call_element(&resolved.element, "focusForTyping", vec![], true).await?;
    if focused.as_str() == Some("error:notconnected") {
        bail!("{} was removed from the page", label);
    }
    // Keys go to whatever has focus: make sure that is the target.
    if page.call_element(&resolved.element, "isFocused", vec![], false).await?.as_bool() != Some(true) {
        bail!("{} did not take focus (it may be disabled, hidden or not focusable), so no keys were sent", label);
    }
    Ok(Some(label))
}

async fn focus_target_with_retry(
    c: &Ctx,
    input: &mut Input<'_>,
    args: &Value,
    allow_retry: bool,
    arm_budget: Option<&EvictionBudget>,
) -> Result<Option<Value>> {
    let mut armed = false;
    let mut phase = input.phase(SideEffect::Click);
    let res = focus_target(c, &mut phase, args, arm_budget, Some(&mut armed)).await;
    let mut delivery = phase.finish(res);
    if let Delivery::NotSent(error) = &delivery && allow_retry && (arm_budget.is_none() || armed) && target::is_input_interrupt(error) {
        let mut phase = input.phase(SideEffect::Click);
        let res = if let Some(budget) = arm_budget {
            let scoped_c = c.with_eviction(budget);
            let mut scoped_input = phase.with_eviction(Some(budget));
            focus_target(&scoped_c, &mut scoped_input, args, None, None).await
        } else {
            focus_target(c, &mut phase, args, None, None).await
        };
        delivery = phase.finish(res);
    }
    let delivery = match delivery {
        Delivery::NotSent(err) if input.dispatched() => Delivery::Uncertain { err, effect: SideEffect::Click },
        other => other,
    };
    crate::input::after_dispatch(delivery)
}

async fn type_tool(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "type").await?;
    let text = str_arg(&args, "text").ok_or_else(|| anyhow!("type needs text"))?.to_string();
    let delay = args.get("delay").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 2_000.0);
    let submit = bool_arg(&args, "submit");
    run_action(&c, AfterOptions::default(), move |c, input, out| {
        Box::pin(async move {
            let budget = EvictionBudget::new(c.page.tab());
            input.set_shift_enter(actions::shift_enter_arg(&c.ctx, &args).await?);
            if Spec::from_args(&args).is_some() {
                if let Some(target) = focus_target_with_retry(c, input, &args, true, Some(&budget)).await? {
                    out.insert("target".into(), target);
                }
            } else {
                // A live non-evicting probe first, so a bare `type` on a cached page can't evict a prompt whose detach
                // event hasn't arrived yet; `call_value` refreshes a stale isolated world after on-demand recovery.
                let _ = c.page.call_value(&c.page.main_frame(), "frameInfo", vec![], false).await?;
            }
            actions::type_and_submit(&budget, input, &text, delay, bool_arg(&args, "insert"), submit).await?;
            out.insert("typed".into(), json!(text.chars().count()));
            Ok(())
        })
    })
    .await
}

async fn press(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let keys: Vec<String> = match args.get("key") {
        Some(Value::String(key)) => vec![key.clone()],
        Some(Value::Array(keys)) => keys.iter().filter_map(|k| k.as_str().map(str::to_string)).collect(),
        _ => bail!("press needs a key, like \"Enter\", \"Control+A\" or [\"Tab\", \"Tab\", \"Enter\"]"),
    };
    let tab = browse_core::require_tab(&args)?;
    ctx.check_input(tab, "press", false).await?;
    let is_escape = keys.iter().any(|k| matches!(k.as_str(), "Escape" | "Esc"));
    let count = args.get("count").and_then(Value::as_u64).unwrap_or(1).clamp(1, 100);
    // Escape / Esc is the explicit agent gesture to dismiss an unwanted extension popup; arm before opening the page
    // so initial page attachment can also evict if the popup was already open (without caching eviction in TabState).
    let budget = is_escape.then(|| EvictionBudget::new(tab));
    let keys = actions::EscapePress::new(keys, count, &args, budget.clone());
    let c = open_input_with_eviction(&ctx, &args, "press", budget.as_ref()).await?;
    run_action(&c, AfterOptions::default(), move |c, input, out| {
        Box::pin(async move {
            if let Some(target) = focus_target_with_retry(c, input, &args, is_escape, None).await? {
                out.insert("target".into(), target);
            }
            keys.press(&c.page, input, out).await
        })
    })
    .await
}

// drag

fn endpoint(value: Option<&Value>, name: &str) -> Result<(Option<Spec>, Option<Point>)> {
    let value = value.ok_or_else(|| anyhow!("drag needs {name}: a ref, a selector, or x and y"))?;
    if let Some(r) = value.as_str() {
        return Ok((Some(if target::is_compact_ref(r) || target::parse_aria_ref(r).is_some() { Spec::Ref(r.into()) } else { Spec::Selector(r.into()) }), None));
    }
    let spec = Spec::from_args(value);
    let point = actions::point_arg(value);
    if spec.is_none() && point.is_none() {
        bail!("drag {name} needs a ref, a selector, or x and y");
    }
    Ok((spec, point))
}

async fn drag(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "drag").await?;
    let (from_spec, from_point) = endpoint(args.get("from"), "from")?;
    let (to_spec, to_point) = endpoint(args.get("to"), "to")?;
    let steps = args.get("steps").and_then(Value::as_u64).unwrap_or(10).clamp(1, 100) as usize;
    let options = pointer_options(&args, true);
    run_action(&c, AfterOptions::default(), move |c, input, out| {
        Box::pin(async move {
            let (from, to) = actions::drag_ends(&c.page, &c.tab_state, input, (from_spec.as_ref(), from_point), (to_spec.as_ref(), to_point), options).await?;
            for (key, end) in [("from", &from), ("to", &to)] {
                if let Some(label) = &end.label {
                    out.insert(key.into(), label.clone());
                }
            }
            let dragged = input.drag(from.at, to.at, steps).await;
            let outcome = input.finish(dragged, browse_core::SideEffect::Drag)?;
            if outcome == DragOutcome::Dropped {
                out.insert("html5".into(), json!(true));
            }
            Ok(())
        })
    })
    .await
}

// scroll

async fn scroll(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open_input(&ctx, &args, "scroll").await?;
    let spec = Spec::from_args(&args);
    let dx = args.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
    let dy = args.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
    let to = str_arg(&args, "to").map(str::to_string);
    if let Some(edge) = &to
        && !matches!(edge.as_str(), "top" | "bottom" | "left" | "right") {
            bail!("to must be top, bottom, left or right");
        }
    let timeout = timeout_arg(&args, ACTION_TIMEOUT_MS);
    let read_only = ctx.browser.read_only(c.page.tab()).await;
    run_action(&c, AfterOptions { expect_navigation: false, ..AfterOptions::default() }, move |c, input, out| {
        Box::pin(async move {
            if read_only {
                input.set_read_only(c.ctx.browser.clone());
            }
            let main = c.page.main_frame();
            let element = match &spec {
                Some(spec) => Some(target::resolve(&c.page, &c.tab_state, spec, ResolveOptions { timeout, act: true }).await?),
                None => None,
            };
            if let Some(resolved) = &element {
                out.insert("target".into(), target_label(spec.as_ref().unwrap(), &resolved.label));
            }
            let frame = element.as_ref().map(|r| r.element.frame.clone()).unwrap_or_else(|| main.clone());
            // Report the scroll position of what was scrolled: the element when it scrolls itself, else its
            // document.
            let scrolls_itself = match &element {
                Some(_) if to.is_some() => true,
                Some(resolved) if dx != 0.0 || dy != 0.0 => {
                    let state = c.page.call_element(&resolved.element, "scrollState", vec![], false).await?;
                    state["height"].as_f64().unwrap_or(0.0) > state["clientHeight"].as_f64().unwrap_or(0.0) + 1.0
                        || state["width"].as_f64().unwrap_or(0.0) > state["clientWidth"].as_f64().unwrap_or(0.0) + 1.0
                }
                _ => false,
            };
            let read = || async {
                match &element {
                    Some(resolved) if scrolls_itself => c.page.call_element(&resolved.element, "scrollState", vec![], false).await,
                    _ => c.page.call_value(&frame, "scrollState", vec![Arg::Value(Value::Null)], false).await,
                }
            };
            let start = read().await?;
            let mut wheel_slow = false;
            if let Some(edge) = &to {
                let mut reached = false;
                if input.human() && frame == main {
                    if scrolling::at_edge(&start, edge, 0.5) {
                        reached = true;
                    } else if scrolling::edge_delta(&start, edge)
                        .is_some_and(|(rx, ry)| rx.abs().max(ry.abs()) <= scrolling::EDGE_MAX_WHEEL_PX)
                    {
                        let axis = if matches!(edge.as_str(), "left" | "right") { "x" } else { "y" };
                        let at = match &element {
                            Some(resolved) => scrolling::element_scroll_point(&c.page, &resolved.element, axis, input).await,
                            None => scrolling::find_page_scroll_point(&c.page, &main, input).await,
                        };
                        if let Some(at) = at {
                            reached = scrolling::wheel_to_edge(input, at, edge, &start, &read).await?;
                        }
                    }
                }
                if !reached {
                    let arg = element.as_ref().map(|r| Arg::Element(r.element.clone())).unwrap_or(Arg::Value(Value::Null));
                    c.page.call_value(&frame, "scrollTo", vec![arg, v(edge)], false).await?;
                }
            } else if dx != 0.0 || dy != 0.0 {
                let at = match &spec {
                    Some(spec) => {
                        let (_, at) = actions::locate(&c.page, &c.tab_state, input, spec, PointerOptions { timeout, force: false, position: None, hit_test: false, enabled: false }).await?;
                        at
                    }
                    None => scrolling::page_scroll_point(&c.page, &main, input).await?,
                };
                // The wheel scrolls the nearest ancestor with room, which may not be what `read` reports, so
                // whether it landed is judged on the whole chain of scrollers under the pointer.
                let chain = || async {
                    match &element {
                        Some(resolved) => c.page.call_element(&resolved.element, "scrollChain", vec![], false).await,
                        None => read().await,
                    }
                };
                let chain_start = chain().await?;
                let room = scrolling::has_room(&start, dx, dy);
                let goal = if element.is_none() { scrolling::goal(&start, dx, dy) } else { None };
                wheel_slow = input.wheel_timed(at, dx, dy).await?;
                let landed = input.pointer().unwrap_or(at);
                // Right after a navigation Chrome can drop wheel events it can't hit-test yet: send it again when
                // nothing moved but there was room to, reusing the landed coordinate without re-aiming while
                // preserving wheel pacing and slow-ack detection. A hidden tab gets its wheel late, so it waits
                // longer before calling it dropped.
                if room {
                    let chain_moved = scrolling::settle_scroll(&chain, &chain_start, goal, scrolling::Patience::for_wheel(&start, wheel_slow)).await?;
                    if chain_moved["x"] == chain_start["x"] && chain_moved["y"] == chain_start["y"] {
                        wheel_slow |= input.wheel_timed_at(landed, dx, dy).await?;
                    }
                }
            } else if let Some(resolved) = &element {
                actions::scroll_into_view(&c.page, input, &resolved.element).await?;
            } else {
                bail!("scroll needs deltaX/deltaY, to, or a ref/selector to scroll into view");
            }
            // A wheel that can move what `read` reports is waited for as long as the tab needs, until it lands.
            let wheeled = to.is_none() && (dx != 0.0 || dy != 0.0) && (element.is_none() || scrolls_itself) && scrolling::has_room(&start, dx, dy);
            let (goal, patience) = match wheeled {
                true => (scrolling::goal(&start, dx, dy), scrolling::Patience::for_wheel(&start, wheel_slow)),
                false => (None, scrolling::Patience::VISIBLE),
            };
            let state = scrolling::settle_scroll(&read, &start, goal, patience).await?;
            let y = state["y"].as_f64().unwrap_or(0.0);
            let height = state["height"].as_f64().unwrap_or(0.0);
            let client = state["clientHeight"].as_f64().unwrap_or(0.0);
            out.insert("scrollX".into(), state["x"].clone());
            out.insert("scrollY".into(), json!(y));
            out.insert("scrollHeight".into(), json!(height));
            out.insert("viewportHeight".into(), json!(client));
            out.insert("atBottom".into(), json!(y + client >= height - 2.0));
            Ok(())
        })
    })
    .await
}

// eval

const MAX_EVAL_CHARS: usize = 100_000;

async fn finish_eval_timeout(page: &Arc<TabPage>, frame_used: &str, timeout: Duration) -> anyhow::Error {
    let stopped = eval::stop(page, frame_used).await;
    page.release().await;
    eval::timeout_error(stopped, timeout)
}

async fn finish_eval_lost<F>(
    page: &Arc<TabPage>,
    frame_used: &str,
    started_main_gen: Option<u64>,
    frame_changed_for: F,
    wait_for_reattach: bool,
) -> anyhow::Error
where
    F: Fn(&TabPage) -> bool,
{
    let main_gen = |page: &TabPage| page.frame(&page.main_frame()).map(|f| f.generation);
    if wait_for_reattach && frame_used != page.main_frame() && page.frame(frame_used).is_none() {
        page.wait_until(Duration::from_millis(150), Duration::from_millis(25), |page| {
            page.frame(frame_used).is_some()
                || main_gen(page) != started_main_gen
                || page.pending_navigation().is_some()
        })
        .await;
    }
    page.release().await;
    let main_navigated = main_gen(page) != started_main_gen || page.pending_navigation().is_some();
    let frame_changed = frame_changed_for(page);
    eval::lost_context(page, frame_used, main_navigated, frame_changed)
}

async fn eval(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let expression = str_arg(&args, "expression").ok_or_else(|| anyhow!("eval needs an expression"))?.to_string();
    let world = str_arg(&args, "world").unwrap_or("isolated");
    if !matches!(world, "isolated" | "main") {
        bail!("world must be isolated or main");
    }
    let main_world = world == "main";
    let timeout = timeout_arg(&args, 30_000);
    c.page.ensure_no_dialog().await?;
    let spec = Spec::from_args(&args);
    let arg = args.get("arg").cloned();
    let element = match &spec {
        Some(spec) => Some(target::resolve(&c.page, &c.tab_state, spec, ResolveOptions { timeout: timeout.min(Duration::from_millis(ACTION_TIMEOUT_MS)), act: false }).await?),
        None => None,
    };
    let frame = match (&element, str_arg(&args, "frame")) {
        (Some(resolved), _) => resolved.element.frame.clone(),
        (None, Some(selector)) => {
            let found = target::resolve(&c.page, &c.tab_state, &Spec::Selector(selector.into()), ResolveOptions { timeout: Duration::from_millis(ACTION_TIMEOUT_MS), act: false }).await?;
            c.page.content_frame(&found.element, Duration::from_secs(5)).await?
        }
        (None, None) => c.page.main_frame(),
    };
    let page = c.page.clone();
    let callable = element.is_some() || arg.is_some();
    let frame_gen = |page: &TabPage, id: &str| page.frame(id).map(|f| f.generation);
    let main_gen = |page: &TabPage| frame_gen(page, &page.main_frame());
    let started_main_gen = main_gen(&page);
    let initial_frame_gen = frame_gen(&page, &frame);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut attempt = 0;
    let outcome = loop {
        attempt += 1;
        let run = async {
            let target = match &element {
                Some(resolved) => eval::element_target(&page, &resolved.element, main_world).await?,
                None => eval::frame_target(&page, &frame, main_world).await?,
            };
            let compile = Some(frame.clone());
            Ok::<_, anyhow::Error>((target, compile))
        };
        let (target, compile) = match run.await {
            Ok(ready) => ready,
            Err(error)
                if eval::is_lost(&error)
                    && attempt < 2
                    && element.is_none()
                    && frame == page.main_frame()
                    && main_gen(&page) == started_main_gen
                    && frame_gen(&page, &frame) == initial_frame_gen =>
            {
                continue;
            }
            Err(error) if eval::is_lost(&error) => {
                c.page.release().await;
                let wait = if frame == page.main_frame() { Duration::from_millis(1_000) } else { Duration::from_millis(250) };
                page.wait_until(wait, Duration::from_millis(50), |page| {
                    main_gen(page) != started_main_gen
                        || page.pending_navigation().is_some()
                        || frame_gen(page, &frame) != initial_frame_gen
                })
                .await;
                let main_navigated = main_gen(&page) != started_main_gen || page.pending_navigation().is_some();
                let frame_changed = frame_gen(&page, &frame) != initial_frame_gen;
                return Err(eval::lost_context(&page, &frame, main_navigated, frame_changed));
            }
            Err(error) => {
                c.page.release().await;
                return Err(error);
            }
        };
        let frame_used = target.frame_id().to_string();
        let is_iframe = frame_used != page.main_frame();
        let started_frame_gen = frame_gen(&page, &frame_used);
        let frame_changed_for = |page: &TabPage| {
            frame_gen(page, &frame_used) != started_frame_gen || frame_gen(page, &frame) != initial_frame_gen
        };
        let generation_intact = |page: &TabPage| {
            main_gen(page) == started_main_gen && !frame_changed_for(page)
        };

        // Phase 1: Compile/parse for the original document generation without any grace period, so a navigation
        // interrupting compilation cancels immediately and never dispatches user code into a replacement document.
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let prepared = {
            let prep_fut = eval::prepare(&page, compile, initial_frame_gen, &expression);
            let mut rx = page.subscribe();
            let frame_waiter = async {
                loop {
                    if !generation_intact(&page) {
                        return;
                    }
                    if rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            };
            tokio::select! {
                res = tokio::time::timeout(remaining, prep_fut) => match res {
                    Ok(Ok(prepared)) => prepared,
                    Ok(Err(error)) if eval::is_lost(&error) => {
                        let wait = if is_iframe { Duration::from_millis(250) } else { Duration::from_millis(1_000) };
                        page.wait_until(wait, Duration::from_millis(50), |page| {
                            !generation_intact(page) || page.pending_navigation().is_some()
                        })
                        .await;
                        let main_navigated = main_gen(&page) != started_main_gen || page.pending_navigation().is_some();
                        let frame_changed = frame_changed_for(&page);
                        if !is_iframe && !main_navigated && !frame_changed && attempt < 2 && element.is_none() {
                            continue;
                        }
                        return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, !main_navigated).await);
                    }
                    Ok(Err(error)) => {
                        c.page.release().await;
                        return Err(error);
                    }
                    Err(_) => return Err(finish_eval_timeout(&page, &frame_used, timeout).await),
                },
                _ = frame_waiter => {
                    return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, true).await);
                }
            }
        };

        if !generation_intact(&page) {
            return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, true).await);
        }

        // Phase 2: Dispatch user code guarded against the original document generation. Only an already-dispatched
        // execution gets the 100 ms grace period to finish delivering a synchronous return value.
        let dispatched = std::sync::atomic::AtomicBool::new(false);
        let drain_only = std::sync::atomic::AtomicBool::new(false);
        if tokio::time::Instant::now() >= deadline {
            return Err(finish_eval_timeout(&page, &frame_used, timeout).await);
        }
        let run = eval::Run { arg: arg.as_ref(), callable, deadline: Some(deadline), drain_only: &drain_only };
        let eval_fut = eval::execute(&page, &target, prepared, run, generation_intact, &dispatched);
        tokio::pin!(eval_fut);
        let mut rx = page.subscribe();
        let frame_waiter = async {
            loop {
                if !generation_intact(&page) {
                    return;
                }
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        let raced = tokio::select! {
            res = tokio::time::timeout_at(deadline, &mut eval_fut) => Some(res),
            _ = frame_waiter => None,
        };
        let result = match raced {
            Some(res) => res,
            None => {
                if dispatched.load(std::sync::atomic::Ordering::SeqCst) {
                    match tokio::time::timeout(Duration::from_millis(100), &mut eval_fut).await {
                        Ok(Ok(outcome)) => Ok(Ok(outcome)),
                        Ok(Err(error)) if !eval::is_lost(&error) => Ok(Err(error)),
                        _ => return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, true).await),
                    }
                } else {
                    return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, true).await);
                }
            }
        };
        match result {
            Err(_) => {
                let stopped = eval::stop_inflight(&page, &frame_used, &mut eval_fut, &dispatched, &drain_only).await;
                page.release().await;
                return Err(eval::timeout_error(stopped, timeout));
            }
            Ok(Err(error)) if eval::is_deadline_elapsed(&error) => return Err(finish_eval_timeout(&page, &frame_used, timeout).await),
            Ok(Err(error)) if eval::is_terminated(&error) => {
                page.release().await;
                return Err(eval::timeout_error(eval::Stop::Stopped, timeout));
            }
            Ok(Err(error)) if eval::is_lost(&error) => {
                // The navigation's events can trail the error: give them a moment.
                let wait = if is_iframe { Duration::from_millis(250) } else { Duration::from_millis(1_000) };
                page.wait_until(wait, Duration::from_millis(50), |page| {
                    !generation_intact(page) || page.pending_navigation().is_some()
                })
                .await;
                let main_navigated = main_gen(&page) != started_main_gen || page.pending_navigation().is_some();
                let frame_changed = frame_changed_for(&page);
                // Never replay an already-dispatched iframe eval (even when navigation events trail by > 1 s).
                if !is_iframe && !main_navigated && !frame_changed && attempt < 2 && element.is_none() {
                    continue;
                }
                return Err(finish_eval_lost(&page, &frame_used, started_main_gen, frame_changed_for, !main_navigated).await);
            }
            Ok(other) => break other,
        }
    };
    c.page.release().await;
    let (value, hint) = match outcome? {
        eval::Outcome::Value(value) => (value, None),
        eval::Outcome::Cut => {
            let note = format!("the result has more than {} values (each typed array element counts); return less, or pick the fields you need", eval::MAX_VALUES);
            return Ok(ToolOutput { structured_content: Some(json!({ "value": null, "truncated": note })), ..ToolOutput::text(format!("… [truncated: {note}]")) });
        }
        eval::Outcome::Undefined { block } => {
            let hint = (block && !eval::has_return(&expression)).then_some(
                "The code ran as statements and returned nothing: statements must `return` their result (e.g. `const t = document.title; return t`).",
            );
            (Value::Null, hint)
        }
    };
    if let Some(hint) = hint {
        return Ok(ToolOutput { structured_content: Some(json!({ "value": null, "hint": hint })), ..json_output(json!({ "result": null, "hint": hint })) });
    }
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "null".into());
    let chars = text.chars().count();
    if chars > MAX_EVAL_CHARS {
        let cut: String = text.chars().take(MAX_EVAL_CHARS).collect();
        let note = format!("the result is {chars} characters; return less, or pick the fields you need");
        return Ok(ToolOutput { structured_content: Some(json!({ "value": null, "truncated": note })), ..ToolOutput::text(format!("{cut}\n… [truncated: {note}]")) });
    }
    Ok(ToolOutput { structured_content: Some(json!({ "value": value })), ..ToolOutput::text(text) })
}

// wait_for

async fn wait_for(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let conditions = navigation::parse_wait_for(&args)?;
    if conditions.text.is_none() && conditions.text_gone.is_none() && conditions.url.is_none() && conditions.url_regex.is_none() && conditions.spec.is_none() && conditions.load.is_none() && conditions.ms.is_none() {
        bail!("wait_for needs a condition: text, textGone, url, urlRegex, ref or selector (with state), load, or ms");
    }
    let timeout = timeout_arg(&args, ACTION_TIMEOUT_MS);
    let started = std::time::Instant::now();
    let waited = navigation::wait_for(&c.page, &c.tab_state, &conditions, timeout, crate::wayland_session).await;
    c.page.release().await;
    let waited = waited?;
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    if !waited.is_empty() {
        out.insert("waitedFor".into(), json!(waited));
    }
    out.insert("waitedMs".into(), json!(started.elapsed().as_millis() as u64));
    out.insert("url".into(), json!(c.page.main_url()));
    if let Some(dialog) = c.page.dialog() {
        out.insert("dialog".into(), json!({ "type": dialog.kind, "message": dialog.message, "pending": true }));
    }
    Ok(json_output(Value::Object(out)))
}

// dialog

async fn dialog(ctx: ToolContext, args: Value) -> Result<ToolOutput> {
    let c = open(&ctx, &args).await?;
    let action = str_arg(&args, "action").unwrap_or("status");
    let mut out = Map::new();
    if let Some(auto) = str_arg(&args, "auto") {
        let policy = match auto {
            "accept" => Some(DialogPolicy::Accept),
            "dismiss" => Some(DialogPolicy::Dismiss),
            "off" | "manual" => None,
            other => bail!("auto must be accept, dismiss or off; got {other:?}"),
        };
        let prompt_text = if policy == Some(DialogPolicy::Accept) { str_arg(&args, "promptText").map(str::to_string) } else { None };
        c.page.set_dialog_policy(policy, prompt_text);
        out.insert("auto".into(), json!(auto));
    }
    match action {
        "status" => {}
        "accept" | "dismiss" => {
            let before = aftermath::before(&c.ctx, &c.page).await;
            let handled = c.page.handle_dialog(action == "accept", str_arg(&args, "promptText")).await?;
            out.insert("handled".into(), json!({ "type": handled.kind, "message": handled.message, "action": action }));
            let extra = aftermath::after(&c.ctx, &c.page, &before, AfterOptions::default()).await;
            out.extend(extra);
            return Ok(json_output(Value::Object(out)));
        }
        other => bail!("action must be status, accept or dismiss; got {other:?}"),
    }
    match c.page.dialog() {
        Some(dialog) => {
            out.insert("dialog".into(), serde_json::to_value(dialog)?);
        }
        None => {
            out.insert("dialog".into(), Value::Null);
        }
    }
    out.insert("autoPolicy".into(), json!(match c.page.dialog_policy() { Some(DialogPolicy::Accept) => "accept", Some(DialogPolicy::Dismiss) => "dismiss", _ => "off" }));
    Ok(json_output(Value::Object(out)))
}

#[cfg(test)]
#[path = "navigate_tests.rs"]
mod navigate_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use browse_core::{HandoffResult, TabDriver, TabState};

    #[test]
    fn zero_timeout_means_no_limit() {
        let ms = |args: Value| timeout_arg(&args, ACTION_TIMEOUT_MS).as_millis() as u64;
        assert_eq!([ms(json!({ "timeout": 0 })), ms(json!({ "timeout": 5000 })), ms(json!({})), ms(json!({ "timeout": 999_999 }))], [300_000, 5000, ACTION_TIMEOUT_MS, 300_000]);
        assert!(overall_limit("click", &json!({ "timeout": 0 })) > Duration::from_secs(300));
    }

    /// A browser whose only tab is read-only; CDP work is counted, so a refusal can be shown to come before it.
    #[derive(Default)]
    struct ReadOnlyBrowser {
        cdp_calls: AtomicUsize,
    }

    #[async_trait]
    impl Browser for ReadOnlyBrowser {
        async fn open_tab(&self, _url: Option<&str>, _options: &TabOptions) -> anyhow::Result<TabInfo> {
            unreachable!("a refused call never opens a tab")
        }
        async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
            Ok(Vec::new())
        }
        async fn close_tab(&self, _tab: TabId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn tab_driver(&self, _tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
            self.cdp_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("driver was used")
        }
        async fn state(&self, _tab: TabId) -> anyhow::Result<Arc<TabState>> {
            self.cdp_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("CDP was used")
        }
        async fn handoff(&self, _tab: TabId, _message: &str) -> anyhow::Result<HandoffResult> {
            unreachable!("a refused call never hands off")
        }
        async fn read_only(&self, _tab: TabId) -> bool {
            true
        }
    }

    fn text_of(output: &ToolOutput) -> String {
        output
            .content
            .iter()
            .filter_map(|content| match content {
                browse_core::Content::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every input tool is refused on a read-only tab before any CDP work, and inspection tools keep working.
    #[tokio::test]
    async fn input_tools_refuse_a_read_only_tab_before_cdp() {
        let browser = Arc::new(ReadOnlyBrowser::default());
        let ctx = ToolContext { browser: browser.clone(), file_roots: Vec::new() };
        let list = tools();
        for tool in &list {
            let name = tool.spec().name;
            if !INPUT_TOOLS.contains(&name.as_str()) {
                continue;
            }
            let args = json!({ "tab": 1, "ref": "e1", "selector": "#x", "value": "x", "text": "x", "files": ["/tmp/x"] });
            let output = tool.call(ctx.clone(), args).await.unwrap();
            assert!(output.is_error, "{name} should be refused");
            let text = text_of(&output);
            assert!(text.contains("read-only"), "{name}: {text}");
            assert!(text.contains(&format!("browse blocked {name}")), "{name}: {text}");
        }
        assert_eq!(browser.cdp_calls.load(Ordering::SeqCst), 0, "input tools must not touch CDP on a read-only tab");

        // Read-only tabs keep what they need to inspect pages: eval reaches the page (and here, the fake's CDP).
        let eval = list.iter().find(|tool| tool.spec().name == "eval").unwrap();
        let output = eval.call(ctx, json!({ "tab": 1, "expression": "1" })).await.unwrap();
        assert!(output.is_error);
        let text = text_of(&output);
        assert!(text.contains("CDP was used") && !text.contains("read-only"), "{text}");
        assert_eq!(browser.cdp_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn typed_fills_accept_short_typable_text_and_cyrillic_greek_with_lab() {
        assert!(is_typable_fill_text("hunter2!", false));
        assert!(is_typable_fill_text("+1 (555) 123-4567", false));
        assert!(!is_typable_fill_text("", false));
        assert!(!is_typable_fill_text("пароль", false));
        assert!(is_typable_fill_text("Пароль1", true));
        assert!(is_typable_fill_text(&"ж".repeat(MAX_TYPED_FILL_CHARS), true), "the limit counts characters, not bytes");
        assert!(!is_typable_fill_text(&"ж".repeat(MAX_TYPED_FILL_CHARS + 1), true));
        assert!(is_typable_fill_text("café", false));
        assert!(is_typable_fill_text("José", false));
        assert!(is_typable_fill_text("café", true));
        assert!(!is_typable_fill_text("你好", false));
        assert!(!is_typable_fill_text("a\nb", true));
        assert!(!is_typable_fill_text("a\tb", false));
    }

    #[derive(Clone, Copy)]
    enum SubframeBehavior {
        Hang,
        StaleAfterCommit,
        StaleWithoutEvent,
        StaleDuringParses,
        ReturnAfterCommit,
    }

    /// Minimal fake `TabDriver` with a main frame and one cross-origin subframe for testing `eval` navigation races.
    struct FakeIframeDriver {
        events: tokio::sync::broadcast::Sender<browse_core::PageEvent>,
        behavior: SubframeBehavior,
        subframe_evals: AtomicUsize,
    }

    #[async_trait]
    impl browse_core::CaptureDriver for FakeIframeDriver {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
            Err(browse_core::DriverError::Unsupported("console"))
        }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
            Err(browse_core::DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait]
    impl TabDriver for FakeIframeDriver {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            Ok(vec![
                browse_core::Frame {
                    id: browse_core::FrameId::from("main"),
                    parent: None,
                    url: "https://shop.example/checkout".into(),
                    name: String::new(),
                    document: browse_core::DocumentId(1),
                },
                browse_core::Frame {
                    id: browse_core::FrameId::from("sub"),
                    parent: Some(browse_core::FrameId::from("main")),
                    url: "https://pay.example/step1".into(),
                    name: String::new(),
                    document: browse_core::DocumentId(2),
                },
            ])
        }
        async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
            Err(browse_core::DriverError::Unsupported("navigate"))
        }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::Unsupported("reload"))
        }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> {
            Ok(false)
        }
        async fn evaluate(&self, realm: &browse_core::Realm, _: &str, _: browse_core::CallOptions) -> browse_core::Eval {
            let doc = if realm.frame.as_str() == "sub" { browse_core::DocumentId(2) } else { browse_core::DocumentId(1) };
            Ok(Ok(browse_core::Evaluated::Object(browse_core::RemoteRef::new(
                realm.frame.clone(),
                browse_core::World::Isolated,
                doc,
                format!("helpers-{}", realm.frame.as_str()),
            ))))
        }
        async fn call(
            &self,
            on: &browse_core::Receiver,
            declaration: &str,
            _: &[browse_core::Arg],
            _: browse_core::CallOptions,
        ) -> browse_core::Eval {
            match on {
                browse_core::Receiver::Ref(_) => {
                    if declaration.contains("this.parses(") {
                        if matches!(self.behavior, SubframeBehavior::StaleDuringParses) {
                            let _ = self.events.send(browse_core::PageEvent::Committed {
                                frame: browse_core::FrameId::from("sub"),
                                document: browse_core::DocumentId(3),
                                navigation: None,
                                url: "https://pay.example/step2".into(),
                                name: String::new(),
                            });
                            return Err(browse_core::DriverError::Stale);
                        }
                        return Ok(Ok(browse_core::Evaluated::Json(json!(true))));
                    }
                    if declaration.contains("this.query(") {
                        return Ok(Ok(browse_core::Evaluated::Node(browse_core::RemoteRef::new(
                            browse_core::FrameId::from("main"),
                            browse_core::World::Isolated,
                            browse_core::DocumentId(1),
                            "iframe-el",
                        ))));
                    }
                    Ok(Ok(browse_core::Evaluated::Json(Value::Null)))
                }
                browse_core::Receiver::Global(realm) if realm.frame.as_str() == "sub" => {
                    self.subframe_evals.fetch_add(1, Ordering::SeqCst);
                    match self.behavior {
                        SubframeBehavior::Hang => std::future::pending().await,
                        SubframeBehavior::StaleAfterCommit => {
                            let _ = self.events.send(browse_core::PageEvent::Committed {
                                frame: browse_core::FrameId::from("sub"),
                                document: browse_core::DocumentId(3),
                                navigation: None,
                                url: "https://pay.example/step2".into(),
                                name: String::new(),
                            });
                            Err(browse_core::DriverError::Stale)
                        }
                        SubframeBehavior::StaleWithoutEvent => Err(browse_core::DriverError::Stale),
                        SubframeBehavior::StaleDuringParses => {
                            Ok(Ok(browse_core::Evaluated::Json(json!({ "value": "replayed-into-new-doc" }))))
                        }
                        SubframeBehavior::ReturnAfterCommit => {
                            let _ = self.events.send(browse_core::PageEvent::Committed {
                                frame: browse_core::FrameId::from("sub"),
                                document: browse_core::DocumentId(3),
                                navigation: None,
                                url: "https://pay.example/step2".into(),
                                name: String::new(),
                            });
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            Ok(Ok(browse_core::Evaluated::Json(json!({ "value": "ok" }))))
                        }
                    }
                }
                browse_core::Receiver::Global(_) => Ok(Ok(browse_core::Evaluated::Json(json!({ "value": null })))),
            }
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> {
            Ok(Some(browse_core::FrameId::from("sub")))
        }
        async fn set_files(&self, _: &browse_core::RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::Unsupported("set_files"))
        }
        async fn pointer(&self, _: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn key(&self, _: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn insert_text(&self, _: &str) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn drag(
            &self,
            _: (f64, f64),
            _: (f64, f64),
            _: &[browse_core::PointerStep],
            _: browse_core::Modifiers,
        ) -> browse_core::DragDelivery {
            browse_core::DragDelivery::Acked(DragOutcome::NotDraggable)
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
            Ok(())
        }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(browse_core::DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(browse_core::DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver {
            self
        }
    }

    fn eval_ctx(driver: Arc<FakeIframeDriver>) -> (ToolContext, Arc<dyn Tool>) {
        let browser = Arc::new(browse_core::testing::SingleTabBrowser::new(driver));
        let ctx = ToolContext { browser, file_roots: Vec::new() };
        let eval_tool = tools().into_iter().find(|t| t.spec().name == "eval").unwrap();
        (ctx, eval_tool)
    }

    #[tokio::test]
    async fn subframe_eval_aborts_promptly_on_subframe_commit_and_detach() {
        // 1. Committed event for subframe aborts a pending promise well before the 15 s timeout.
        let events = tokio::sync::broadcast::channel(16).0;
        let driver = Arc::new(FakeIframeDriver {
            events: events.clone(),
            behavior: SubframeBehavior::Hang,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let tx = events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = tx.send(browse_core::PageEvent::Committed {
                frame: browse_core::FrameId::from("sub"),
                document: browse_core::DocumentId(3),
                navigation: None,
                url: "https://pay.example/step2".into(),
                name: String::new(),
            });
        });
        let started = std::time::Instant::now();
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "new Promise(() => {})", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(output.is_error, "expected subframe navigation error");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        let text = text_of(&output);
        assert!(text.contains("iframe navigated to https://pay.example/step2"), "{text}");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 1);

        // 2. FrameDetached event for subframe aborts promptly with a removed/navigated error.
        let events = tokio::sync::broadcast::channel(16).0;
        let driver = Arc::new(FakeIframeDriver {
            events: events.clone(),
            behavior: SubframeBehavior::Hang,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let tx = events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = tx.send(browse_core::PageEvent::FrameDetached(browse_core::FrameId::from("sub")));
        });
        let started = std::time::Instant::now();
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "new Promise(() => {})", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(output.is_error, "expected subframe detached error");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        let text = text_of(&output);
        assert!(text.contains("iframe was removed or navigated away"), "{text}");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn subframe_eval_never_retries_after_stale_and_keeps_raced_sync_value() {
        // 1. Stale error accompanied by subframe commit must NOT silently re-run the eval in the new iframe document.
        let driver = Arc::new(FakeIframeDriver {
            events: tokio::sync::broadcast::channel(16).0,
            behavior: SubframeBehavior::StaleAfterCommit,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "new Promise(() => {})", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(output.is_error);
        let text = text_of(&output);
        assert!(text.contains("iframe navigated to https://pay.example/step2"), "{text}");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 1, "must never retry after subframe navigation");

        // 2. A synchronous return value arriving right after commit still succeeds during the 100 ms grace period.
        let driver = Arc::new(FakeIframeDriver {
            events: tokio::sync::broadcast::channel(16).0,
            behavior: SubframeBehavior::ReturnAfterCommit,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "location.href = '/step2'; return 'ok'", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(!output.is_error, "{}", text_of(&output));
        assert_eq!(text_of(&output), "\"ok\"");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 1);

        // 3. Navigation interrupting compilation (parses) must abort immediately and NEVER dispatch user code into
        // the replacement document.
        let driver = Arc::new(FakeIframeDriver {
            events: tokio::sync::broadcast::channel(16).0,
            behavior: SubframeBehavior::StaleDuringParses,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "1 + 1", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(output.is_error, "expected navigation error during compilation, got: {}", text_of(&output));
        let text = text_of(&output);
        assert!(text.contains("iframe navigated to https://pay.example/step2"), "{text}");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 0, "must never dispatch user code into replacement document");

        // 4. Stale response on an already-dispatched iframe eval with NO navigation event arriving must fail in < 1 s
        // and must NEVER replay the eval.
        let driver = Arc::new(FakeIframeDriver {
            events: tokio::sync::broadcast::channel(16).0,
            behavior: SubframeBehavior::StaleWithoutEvent,
            subframe_evals: AtomicUsize::new(0),
        });
        let (ctx, eval_tool) = eval_ctx(driver.clone());
        let started = std::time::Instant::now();
        let output = eval_tool
            .call(ctx, json!({ "tab": 1, "frame": "iframe.waybox-iframe", "expression": "sideEffect()", "timeout": 15000 }))
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(started.elapsed() < Duration::from_secs(1), "took {:?}", started.elapsed());
        let text = text_of(&output);
        assert!(text.contains("iframe"), "{text}");
        assert_eq!(driver.subframe_evals.load(Ordering::SeqCst), 1, "must never replay an already-dispatched iframe eval");
    }
    struct TrackingEvictBrowser {
        driver: Arc<dyn TabDriver>,
        state: Arc<TabState>,
    }

    #[async_trait]
    impl Browser for TrackingEvictBrowser {
        async fn open_tab(&self, _url: Option<&str>, _options: &TabOptions) -> anyhow::Result<TabInfo> {
            Ok(TabInfo::simple(1))
        }
        async fn tabs(&self) -> anyhow::Result<Vec<TabInfo>> {
            Ok(vec![TabInfo::simple(1)])
        }
        async fn close_tab(&self, _tab: TabId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn tab_driver(&self, _tab: TabId) -> anyhow::Result<Arc<dyn TabDriver>> {
            Ok(self.driver.clone())
        }
        async fn state(&self, _tab: TabId) -> anyhow::Result<Arc<TabState>> {
            Ok(self.state.clone())
        }
        async fn handoff(&self, _tab: TabId, _message: &str) -> anyhow::Result<HandoffResult> {
            unreachable!()
        }
        async fn human_input(&self, _tab: TabId) -> bool {
            false
        }
        async fn read_only(&self, _tab: TabId) -> bool {
            false
        }
    }

    struct ProtectedFlowDriver {
        events: tokio::sync::broadcast::Sender<browse_core::PageEvent>,
        log: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
        interrupt_first_fill: std::sync::atomic::AtomicBool,
        interrupt_first_focus: std::sync::atomic::AtomicBool,
        /// Records the inserted text, then fails as if Chrome lost the reply after dispatching it.
        interrupt_first_insert: std::sync::atomic::AtomicBool,
        protected_nav: bool,
        redirect_mismatch: bool,
        /// Another extension's popup covers the page until the first helper call made with eviction armed.
        popup: std::sync::atomic::AtomicBool,
        /// Another extension's popup takes the debugger on this mouse event ("down" or "up") and every one after it.
        popup_on_pointer: Option<&'static str>,
        /// The first helper call or mouse event ("down", "up") of this name fails as cut off by another extension's UI.
        cut_off: std::sync::Mutex<Option<&'static str>>,
        fail_locate: bool,
        key_mode: Option<&'static str>,
        drag_mode: Option<&'static str>,
        second_kind: Option<&'static str>,
        fill_needsvalue: bool,
    }

    impl ProtectedFlowDriver {
        fn cut_off(&self, op: &str) -> bool {
            let mut cut_off = self.cut_off.lock().unwrap();
            cut_off.take_if(|name| *name == op).is_some()
        }

        fn call_with_budget(&self, decl: &str, args: &[browse_core::Arg], budget: Option<&EvictionBudget>) -> browse_core::Eval {
            let allowed = budget.is_some_and(|b| b.allows(1));
            if let Some(b) = budget
                && allowed
                && self.popup.swap(false, Ordering::SeqCst)
            {
                b.note_evicted(1);
            }
            let op = decl
                .split("this.")
                .nth(1)
                .and_then(|s| s.split('(').next())
                .unwrap_or("call");
            self.log.lock().unwrap().push((op.to_string(), allowed));
            if self.cut_off(op) {
                return Err(browse_core::DriverError::Interrupted {
                    message: format!("Runtime.callFunctionOn {}", snapshot::INTERRUPTED_COMMAND),
                    reattached: true,
                });
            }
            if self.protected_nav && op == "frameInfo" {
                return Err(browse_core::DriverError::ProtectedUi { message: "Another extension's popup (a password manager or passkey prompt, maybe) is covering the page in tab 1.".into(), interrupted: false });
            }
            let el = || {
                browse_core::Evaluated::Node(browse_core::RemoteRef::new(
                    browse_core::FrameId::from("main"),
                    browse_core::World::Isolated,
                    browse_core::DocumentId(1),
                    "el",
                ))
            };
            match op {
                "query" if self.fail_locate => Err(browse_core::DriverError::ProtectedUi { message: "Another extension's popup is covering the page in tab 1. Press Escape, then retry.".into(), interrupted: false }),
                "query" => Ok(Ok(el())),
                "describe" => Ok(Ok(browse_core::Evaluated::Json(json!({ "role": "textbox", "name": "Email" })))),
                "kind" => {
                    let seen = self.log.lock().unwrap().iter().filter(|(o, _)| o == "kind").count();
                    let k = if seen >= 2 { self.second_kind.unwrap_or("text-input") } else { "text-input" };
                    Ok(Ok(browse_core::Evaluated::Json(json!(k))))
                }
                "checkStates" => Ok(Ok(browse_core::Evaluated::Json(json!("ok")))),
                "point" | "scrollAndPoint" => Ok(Ok(browse_core::Evaluated::Json(json!({ "ok": true, "x": 10.0, "y": 10.0 })))),
                "rect" => Ok(Ok(browse_core::Evaluated::Json(json!({ "x": 10.0, "y": 10.0, "width": 20.0, "height": 20.0 })))),
                "isSecret" | "isTextEntry" => Ok(Ok(browse_core::Evaluated::Json(json!(false)))),
                "focusForTyping" => {
                    if self.interrupt_first_focus.swap(false, Ordering::SeqCst) {
                        return Err(browse_core::DriverError::Interrupted { message: format!("Runtime.callFunctionOn {}", snapshot::INTERRUPTED_COMMAND), reattached: true });
                    }
                    Ok(Ok(browse_core::Evaluated::Json(json!("ok"))))
                }
                "isFocused" => Ok(Ok(browse_core::Evaluated::Json(json!(true)))),
                "fill" => {
                    // `encode_call` packs helper arguments as a JSON-encoded spec array in `args[0]`.
                    let select_only = matches!(
                        args.first(),
                        Some(browse_core::Arg::Json(Value::String(raw)))
                            if serde_json::from_str::<Value>(raw)
                                .ok()
                                .and_then(|spec| spec.get(2)?.get("v")?.as_bool())
                                == Some(true)
                    );
                    if self.fill_needsvalue && select_only {
                        return Ok(Ok(browse_core::Evaluated::Json(json!("needsvalue"))));
                    }
                    if self.interrupt_first_fill.swap(false, Ordering::SeqCst) {
                        return Err(browse_core::DriverError::Interrupted { message: format!("Runtime.callFunctionOn {}", snapshot::INTERRUPTED_COMMAND), reattached: true });
                    }
                    Ok(Ok(browse_core::Evaluated::Json(json!("needsinput"))))
                }
                _ => Ok(Ok(browse_core::Evaluated::Json(json!({})))),
            }
        }

        fn key_with_budget(&self, event: browse_core::KeyEvent, budget: Option<&EvictionBudget>) -> browse_core::DriverResult<()> {
            const POPUP: &str = "Another extension's popup is covering the page in tab 1. Press Escape, then retry.";
            let allowed = budget.is_some_and(|b| b.allows(1));
            self.log.lock().unwrap().push((format!("key:{}", event.key), allowed));
            match (self.key_mode, event.down, event.key.as_str()) {
                (Some("down-popup"), true, _)
                | (Some("up-popup"), false, _)
                | (Some("modifier-up-popup"), false, "Shift")
                | (Some("enter-down-popup"), true, "Enter")
                | (Some("enter-up-popup"), false, "Enter")
                | (Some("second-char-popup"), true, "b") => Err(browse_core::DriverError::ProtectedUi { message: POPUP.into(), interrupted: false }),
                (Some("down-interrupted"), true, _) => {
                    Err(browse_core::DriverError::Interrupted { message: format!("Input.dispatchKeyEvent {}", snapshot::INTERRUPTED_COMMAND), reattached: true })
                }
                (Some("down-detach"), true, _) => {
                    Err(browse_core::DriverError::Interrupted { message: "Command was cut off when the debugger detached.".into(), reattached: false })
                }
                (Some("down-timeout"), true, _) => Err(browse_core::DriverError::Timeout(Duration::from_secs(1))),
                (Some("down-closed"), true, _) => Err(browse_core::DriverError::Closed(browse_core::CloseReason::BrowserDisconnected)),
                _ => Ok(()),
            }
        }

        fn insert_with_budget(&self, text: &str, budget: Option<&EvictionBudget>) -> browse_core::DriverResult<()> {
            const POPUP: &str = "Another extension's popup is covering the page in tab 1. Press Escape, then retry.";
            let allowed = budget.is_some_and(|b| b.allows(1));
            self.log.lock().unwrap().push((format!("insert:{text}"), allowed));
            match self.key_mode {
                Some("insert-interrupted") => {
                    return Err(browse_core::DriverError::ProtectedUi {
                        message: format!(
                            "Command {} and may already have run. Another extension's popup is covering the page in tab 1.",
                            snapshot::INTERRUPTED_COMMAND
                        ),
                        interrupted: true,
                    });
                }
                Some("insert-popup") => return Err(browse_core::DriverError::ProtectedUi { message: POPUP.into(), interrupted: false }),
                Some("insert-timeout") => return Err(browse_core::DriverError::Timeout(Duration::from_secs(1))),
                Some("insert-closed") => return Err(browse_core::DriverError::Closed(browse_core::CloseReason::BrowserDisconnected)),
                _ => {}
            }
            if self.interrupt_first_insert.swap(false, Ordering::SeqCst) {
                return Err(browse_core::DriverError::Interrupted { message: format!("Input.insertText {}", snapshot::INTERRUPTED_COMMAND), reattached: true });
            }
            Ok(())
        }
    }

    struct ScopedFlowDriver {
        inner: Arc<ProtectedFlowDriver>,
        budget: Option<EvictionBudget>,
    }

    impl ScopedFlowDriver {
        fn wrap(inner: Arc<ProtectedFlowDriver>) -> Arc<dyn TabDriver> {
            Arc::new(Self { inner, budget: None })
        }
    }

    #[async_trait]
    impl TabDriver for ScopedFlowDriver {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
        fn with_eviction(&self, budget: EvictionBudget) -> Option<Arc<dyn TabDriver>> {
            budget.allows(1).then(|| {
                let view: Arc<dyn TabDriver> = Arc::new(Self { inner: self.inner.clone(), budget: Some(budget) });
                view
            })
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> { self.inner.frames().await }
        async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
        async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
        async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
        async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval { self.inner.evaluate(r, e, o).await }
        async fn call(&self, _: &browse_core::Receiver, decl: &str, args: &[browse_core::Arg], _: browse_core::CallOptions) -> browse_core::Eval {
            self.inner.call_with_budget(decl, args, self.budget.as_ref())
        }
        async fn release(&self, refs: Vec<browse_core::RemoteRef>) { self.inner.release(refs).await }
        async fn adopt(&self, n: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(n, w).await }
        async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
        async fn content_frame(&self, n: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(n).await }
        async fn set_files(&self, n: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(n, p).await }
        async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> { self.inner.pointer(e).await }
        async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> { self.inner.key_with_budget(e, self.budget.as_ref()) }
        async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_with_budget(t, self.budget.as_ref()) }
        async fn drag(&self, f: (f64, f64), t: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(f, t, s, m).await }
        async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
        async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
        fn capture(&self) -> &dyn browse_core::CaptureDriver { self.inner.capture() }
    }

    #[async_trait]
    impl browse_core::CaptureDriver for ProtectedFlowDriver {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
            Err(browse_core::DriverError::Unsupported("console"))
        }
        async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
            Err(browse_core::DriverError::Unsupported("network"))
        }
        async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[async_trait]
    impl TabDriver for ProtectedFlowDriver {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> {
            self.events.subscribe()
        }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            Ok(vec![browse_core::Frame {
                id: browse_core::FrameId::from("main"),
                parent: None,
                url: "https://login.example/".into(),
                name: String::new(),
                document: browse_core::DocumentId(1),
            }])
        }
        async fn navigate(&self, url: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
            let nav = browse_core::NavigationId::from("nav-passkey");
            let committed_nav = if self.redirect_mismatch {
                browse_core::NavigationId::from("nav-302-redirect")
            } else {
                nav.clone()
            };
            let _ = self.events.send(browse_core::PageEvent::NavigationStarted {
                frame: browse_core::FrameId::from("main"),
                url: url.into(),
                navigation: Some(committed_nav.clone()),
            });
            let _ = self.events.send(browse_core::PageEvent::Committed {
                frame: browse_core::FrameId::from("main"),
                url: url.into(),
                document: browse_core::DocumentId(2),
                navigation: Some(committed_nav),
                name: String::new(),
            });
            Ok(Some(nav))
        }
        async fn reload(&self, _: bool) -> browse_core::DriverResult<()> { Ok(()) }
        async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> { Ok(false) }
        async fn evaluate(&self, realm: &browse_core::Realm, expr: &str, _: browse_core::CallOptions) -> browse_core::Eval {
            if expr == "navigator.platform" {
                return Ok(Ok(browse_core::Evaluated::Json(json!("MacIntel"))));
            }
            if self.protected_nav {
                return Err(browse_core::DriverError::ProtectedUi { message: "Another extension's popup (a password manager or passkey prompt, maybe) is covering the page in tab 1.".into(), interrupted: false });
            }
            Ok(Ok(browse_core::Evaluated::Object(browse_core::RemoteRef::new(
                realm.frame.clone(),
                browse_core::World::Isolated,
                browse_core::DocumentId(1),
                "helpers",
            ))))
        }
        async fn call(&self, _: &browse_core::Receiver, decl: &str, args: &[browse_core::Arg], _: browse_core::CallOptions) -> browse_core::Eval {
            self.call_with_budget(decl, args, None)
        }
        async fn release(&self, _: Vec<browse_core::RemoteRef>) {}
        async fn adopt(&self, _: &browse_core::RemoteRef, _: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("adopt"))
        }
        async fn frame_element(&self, _: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> {
            Err(browse_core::DriverError::Unsupported("frame_element"))
        }
        async fn content_frame(&self, _: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> {
            Ok(None)
        }
        async fn set_files(&self, _: &browse_core::RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
            Err(browse_core::DriverError::Unsupported("set_files"))
        }
        async fn pointer(&self, event: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
            let kind = match event {
                browse_core::PointerEvent::Down { .. } => "down",
                browse_core::PointerEvent::Up { .. } => "up",
                _ => return Ok(()),
            };
            let mut log = self.log.lock().unwrap();
            let blocked = self.popup_on_pointer.is_some_and(|on| on == kind || log.iter().any(|(op, _)| op == &format!("pointer:{on}")));
            log.push((format!("pointer:{kind}"), false));
            if self.cut_off(kind) {
                return Err(browse_core::DriverError::Interrupted {
                    message: format!("Input.dispatchMouseEvent {}", snapshot::INTERRUPTED_COMMAND),
                    reattached: true,
                });
            }
            if blocked {
                return Err(browse_core::DriverError::ProtectedUi { message: "Another extension's popup (a password manager or passkey prompt, maybe) is covering the page in tab 1.".into(), interrupted: false });
            }
            Ok(())
        }
        async fn key(&self, event: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
            self.key_with_budget(event, None)
        }
        async fn insert_text(&self, text: &str) -> browse_core::DriverResult<()> {
            self.insert_with_budget(text, None)
        }
        async fn drag(
            &self,
            _: (f64, f64),
            _: (f64, f64),
            _: &[browse_core::PointerStep],
            _: browse_core::Modifiers,
        ) -> browse_core::DragDelivery {
            const POPUP: &str = "Another extension's popup is covering the page in tab 1. Press Escape, then retry.";
            match self.drag_mode {
                Some("pre-down-popup") => browse_core::DragDelivery::NotSent(browse_core::DriverError::ProtectedUi { message: POPUP.into(), interrupted: false }),
                Some("post-down-popup") => browse_core::DragDelivery::Uncertain {
                    err: browse_core::DriverError::ProtectedUi { message: POPUP.into(), interrupted: false },
                    button_may_be_held: true,
                },
                Some("down-interrupted") => browse_core::DragDelivery::Uncertain {
                    err: browse_core::DriverError::Interrupted { message: "Input.dispatchMouseEvent cut off.".into(), reattached: false },
                    button_may_be_held: true,
                },
                _ => browse_core::DragDelivery::Acked(DragOutcome::NotDraggable),
            }
        }
        async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> { Ok(()) }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
            Err(browse_core::DriverError::Unsupported("viewport"))
        }
        async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
            Err(browse_core::DriverError::Unsupported("screenshot"))
        }
        fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
    }

    /// Issue #586: `fill` and `type` arm eviction only AFTER initial resolve/reachability, retry on
    /// `INTERRUPTED_COMMAND`, and drop eviction BEFORE `submit: true` presses Enter.
    #[tokio::test]
    async fn fill_and_type_arm_eviction_only_during_input_and_disarm_before_submit() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(true),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(true),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        });
        let browser = Arc::new(TrackingEvictBrowser { driver: ScopedFlowDriver::wrap(driver), state: Arc::new(TabState::default()) });
        let ctx = ToolContext { browser, file_roots: Vec::new() };

        // 1. fill with submit: true — first fill interrupted by autofill, retried with eviction armed, Enter disarmed.
        let fill_tool = tools().into_iter().find(|t| t.spec().name == "fill").unwrap();
        let out = fill_tool.call(ctx.clone(), json!({ "tab": 1, "selector": "#email", "value": "u@e.com", "submit": true })).await.unwrap();
        assert!(!out.is_error, "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.iter().find(|(op, _)| op == "query").map(|(_, a)| *a), Some(false), "initial resolve must run without eviction: {entries:?}");
        assert_eq!(entries.iter().find(|(op, _)| op == "clickPoint" || op == "hitTest").map(|(_, a)| *a), Some(false), "ensure_reachable must run without eviction: {entries:?}");
        let fills: Vec<bool> = entries.iter().filter(|(op, _)| op == "fill").map(|(_, a)| *a).collect();
        assert_eq!(fills, vec![true, true], "both initial fill and INTERRUPTED_COMMAND retry run with eviction: {entries:?}");
        let enters: Vec<bool> = entries.iter().filter(|(op, _)| op == "key:Enter").map(|(_, a)| *a).collect();
        assert!(!enters.is_empty() && enters.iter().all(|&a| !a), "submit Enter must run without eviction: {entries:?}");

        // 2. type with selector + submit: true — resolve off, focus/retry/type on, Enter off.
        log.lock().unwrap().clear();
        let type_tool = tools().into_iter().find(|t| t.spec().name == "type").unwrap();
        let out = type_tool.call(ctx.clone(), json!({ "tab": 1, "selector": "#email", "text": "a", "submit": true })).await.unwrap();
        assert!(!out.is_error, "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.iter().find(|(op, _)| op == "query").map(|(_, a)| *a), Some(false), "{entries:?}");
        let focuses: Vec<bool> = entries.iter().filter(|(op, _)| op == "focusForTyping").map(|(_, a)| *a).collect();
        assert_eq!(focuses, vec![true, true], "focus retry runs with eviction: {entries:?}");
        assert_eq!(entries.iter().find(|(op, _)| op == "key:a").map(|(_, a)| *a), Some(true), "{entries:?}");
        let enters: Vec<bool> = entries.iter().filter(|(op, _)| op == "key:Enter").map(|(_, a)| *a).collect();
        assert!(!enters.is_empty() && enters.iter().all(|&a| !a), "submit Enter must run without eviction: {entries:?}");

        // 2b. Issue #689: `insert` (execute's keyboard.insertText) inserts the whole text in one step, with no keys.
        log.lock().unwrap().clear();
        let out = type_tool.call(ctx.clone(), json!({ "tab": 1, "selector": "#email", "text": "hello", "insert": true })).await.unwrap();
        assert!(!out.is_error, "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        let typed: Vec<(String, bool)> = entries.into_iter().filter(|(op, _)| op.starts_with("key:") || op.starts_with("insert:")).collect();
        assert_eq!(typed, vec![("insert:hello".to_string(), true)], "one insert with eviction armed, no key events");

        // 3. press({ selector, key: "Escape" }) retries focus_target once on INTERRUPTED_COMMAND while eviction is armed.
        log.lock().unwrap().clear();
        let driver_esc = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(true),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        });
        let ctx_esc = ToolContext {
            browser: Arc::new(TrackingEvictBrowser { driver: ScopedFlowDriver::wrap(driver_esc), state: Arc::new(TabState::default()) }),
            file_roots: Vec::new(),
        };
        let press_tool = tools().into_iter().find(|t| t.spec().name == "press").unwrap();
        let out = press_tool.call(ctx_esc.clone(), json!({ "tab": 1, "selector": "#email", "key": "Escape" })).await.unwrap();
        assert!(!out.is_error, "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        let focuses: Vec<bool> = entries.iter().filter(|(op, _)| op == "focusForTyping").map(|(_, a)| *a).collect();
        assert_eq!(focuses, vec![true, true], "Escape with target must retry focusForTyping: {entries:?}");
        assert!(entries.iter().any(|(op, a)| op == "key:Escape" && *a), "{entries:?}");
        // The TabPage cached in TabState by `press Escape` must NOT retain eviction for later non-Escape calls.
        log.lock().unwrap().clear();
        let out = press_tool.call(ctx_esc, json!({ "tab": 1, "key": "Enter" })).await.unwrap();
        assert!(!out.is_error, "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        assert!(!entries.is_empty() && entries.iter().all(|(_, a)| !a), "cached TabPage must not retain eviction: {entries:?}");

        // 4. Bare `type` on an already-cached page must probe frameInfo without eviction first and fail without typing
        //    if a pre-existing prompt blocks the page.
        let log_blocked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver_blocked = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log_blocked.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: true,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        });
        let state = Arc::new(TabState::default());
        let browser_blocked = Arc::new(TrackingEvictBrowser { driver: ScopedFlowDriver::wrap(driver_blocked), state });
        let ctx_blocked = ToolContext { browser: browser_blocked, file_roots: Vec::new() };
        // Seed cached TabPage (so `type` does not run TabPage::attach), then call bare `type`.
        let _ = open_tab(&ctx_blocked, 1).await.unwrap();
        let out = type_tool.call(ctx_blocked, json!({ "tab": 1, "text": "secret" })).await.unwrap();
        assert!(out.is_error, "bare type must fail when probe hits protected UI: {}", text_of(&out));
        assert!(text_of(&out).contains("Another extension's popup"), "{}", text_of(&out));
        let blocked_entries = log_blocked.lock().unwrap().clone();
        assert!(blocked_entries.iter().all(|(op, a)| !op.starts_with("key:") && !*a), "must send zero keystrokes and never arm eviction: {blocked_entries:?}");
    }

    /// Issue #650: an autofill frame that opens on the first input can cut off `Input.insertText` after it ran.
    /// `fill` must not type the value a second time (the page would see two input events); it reports the doubt.
    #[tokio::test]
    async fn fill_does_not_retype_after_input_was_interrupted() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(true),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        });
        let browser = Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) });
        let ctx = ToolContext { browser, file_roots: Vec::new() };
        let fill_tool = tools().into_iter().find(|t| t.spec().name == "fill").unwrap();
        let out = fill_tool.call(ctx, json!({ "tab": 1, "selector": "#first", "value": "Ada" })).await.unwrap();
        assert!(out.is_error, "an interrupted insert must not report success: {}", text_of(&out));
        assert!(text_of(&out).contains("check the field before retrying"), "{}", text_of(&out));
        let entries = log.lock().unwrap().clone();
        let inserts = entries.iter().filter(|(op, _)| op.starts_with("insert:")).count();
        assert_eq!(inserts, 1, "the value must be typed exactly once: {entries:?}");
    }

    /// Issue #649: a lone untargeted Escape that evicts another extension's popup is spent on it and never reaches the
    /// page (which could close its own dialog); with nothing to evict, or with a target, Escape is sent as usual.
    #[tokio::test]
    async fn untargeted_escape_that_evicts_a_popup_is_not_sent_to_the_page() {
        let press_tool = tools().into_iter().find(|t| t.spec().name == "press").unwrap();
        for (popup, args, sent) in [
            (true, json!({ "tab": 1, "key": "Escape" }), false),
            (false, json!({ "tab": 1, "key": "Escape" }), true),
            (true, json!({ "tab": 1, "key": "Escape", "count": 2 }), true),
            (true, json!({ "tab": 1, "selector": "#email", "key": "Escape" }), true),
        ] {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: log.clone(),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: false,
                redirect_mismatch: false,
                popup: std::sync::atomic::AtomicBool::new(popup),
                popup_on_pointer: None,
                cut_off: Default::default(),
                fail_locate: false,
                key_mode: None,
                drag_mode: None,
                second_kind: None,
                fill_needsvalue: false,
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver: ScopedFlowDriver::wrap(driver), state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            let out = press_tool.call(ctx, args.clone()).await.unwrap();
            assert!(!out.is_error, "{}", text_of(&out));
            let entries = log.lock().unwrap().clone();
            assert_eq!(entries.iter().any(|(op, _)| op == "key:Escape"), sent, "{args}: {entries:?}");
            assert_eq!(text_of(&out).contains("dismissed"), !sent, "{args}: {}", text_of(&out));
        }
    }

    /// Issue #586: `navigate` / `wait_lifecycle` returns early with a `warning` instead of stalling 30 s when a
    /// passkey prompt detaches the debugger before `Page.loadEventFired` — including after a 302 redirect whose
    /// `loaderId` no longer matches `Page.navigate`'s initial navigation id.
    #[tokio::test]
    async fn navigate_returns_early_with_warning_when_passkey_prompt_blocks_mid_load() {
        for (wait_until, redirect_mismatch) in [("load", false), ("settle", false), ("load", true), ("settle", true)] {
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: true,
                redirect_mismatch,
                popup: std::sync::atomic::AtomicBool::new(false),
                popup_on_pointer: None,
                cut_off: Default::default(),
                fail_locate: false,
                key_mode: None,
                drag_mode: None,
                second_kind: None,
                fill_needsvalue: false,
            });
            let browser = Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) });
            let ctx = ToolContext { browser, file_roots: Vec::new() };
            let nav_tool = tools().into_iter().find(|t| t.spec().name == "navigate").unwrap();
            let started = std::time::Instant::now();
            let out = nav_tool
                .call(ctx, json!({ "tab": 1, "url": "https://login.example/passkey", "waitUntil": wait_until, "timeout": 30000 }))
                .await
                .unwrap();
            assert!(!out.is_error, "{wait_until} (redirect={redirect_mismatch}): {}", text_of(&out));
            assert!(started.elapsed() < Duration::from_secs(3), "{wait_until} (redirect={redirect_mismatch}) stalled for {:?}", started.elapsed());
            let parsed: Value = serde_json::from_str(&text_of(&out)).unwrap();
            assert!(
                parsed["warning"].as_str().is_some_and(|w| w.contains("Another extension's popup")),
                "{wait_until} (redirect={redirect_mismatch}): expected protected-ui warning, got {parsed}"
            );
        }
    }

    /// Issue #667: when another extension's popup takes the debugger while the release is in flight (an autofill menu
    /// the click itself opened), the page may already have the click, so click must not suggest a plain retry. A popup
    /// that refused the press passes the usual dismiss-and-retry advice through.
    #[tokio::test]
    async fn click_cut_off_after_the_release_went_out_does_not_suggest_a_retry() {
        let click_tool = tools().into_iter().find(|t| t.spec().name == "click").unwrap();
        for (on, landed) in [("up", true), ("down", false)] {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: log.clone(),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: false,
                redirect_mismatch: false,
                popup: std::sync::atomic::AtomicBool::new(false),
                popup_on_pointer: Some(on),
                cut_off: Default::default(),
                fail_locate: false,
                key_mode: None,
                drag_mode: None,
                second_kind: None,
                fill_needsvalue: false,
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            let text = match click_tool.call(ctx, json!({ "tab": 1, "selector": "#new" })).await {
                Ok(out) => text_of(&out),
                Err(error) => error.to_string(),
            };
            let entries = log.lock().unwrap().clone();
            assert_eq!(entries.iter().filter(|(op, _)| op == "pointer:down").count(), 1, "{on}: pressed once: {entries:?}");
            assert_eq!(text.contains("may already have handled it"), landed, "{on}: {text}");
            assert_eq!(text.contains("is covering the page"), !landed, "{on}: the original message passes through: {text}");
        }
    }

    /// Issue #745: an autofill menu that takes the debugger before the press (slow human-like input gives it time)
    /// doesn't cost the click: browse is attached again and clicks once more. One that cuts off the press itself
    /// isn't retried, and says the click didn't finish.
    #[tokio::test]
    async fn click_retries_when_cut_off_before_the_press() {
        let click_tool = tools().into_iter().find(|t| t.spec().name == "click").unwrap();
        for (op, presses, ok) in [("hitTest", 1, true), ("down", 1, false)] {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: log.clone(),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: false,
                redirect_mismatch: false,
                popup: std::sync::atomic::AtomicBool::new(false),
                popup_on_pointer: None,
                cut_off: std::sync::Mutex::new(Some(op)),
                fail_locate: false,
                key_mode: None,
                drag_mode: None,
                second_kind: None,
                fill_needsvalue: false,
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver: driver.clone(), state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            let (text, is_error) = match click_tool.call(ctx, json!({ "tab": 1, "selector": "#new" })).await {
                Ok(out) => (text_of(&out), out.is_error),
                Err(error) => (error.to_string(), true),
            };
            let entries = log.lock().unwrap().clone();
            assert!(driver.cut_off.lock().unwrap().is_none(), "{op} was cut off: {entries:?}");
            assert_eq!(entries.iter().filter(|(e, _)| e == "pointer:down").count(), presses, "{op}: {entries:?}");
            assert_eq!(!is_error, ok, "{op}: {text}");
            if !ok {
                assert!(text.contains("the click didn't finish"), "{op}: {text}");
            }
        }
    }

    #[tokio::test]
    async fn fill_types_short_inputs_when_human_without_login_heuristic() {
        struct FillDriver {
            inner: ProtectedFlowDriver,
            kinds: &'static [&'static str],
            kind_calls: std::sync::atomic::AtomicUsize,
            fill_state: &'static str,
            native_keyboard: bool,
            focused: std::sync::atomic::AtomicBool,
        }
        #[async_trait]
        impl browse_core::CaptureDriver for FillDriver {
            async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { self.inner.console().await }
            async fn network(&self, o: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { self.inner.network(o).await }
            async fn body(&self, r: &browse_core::RequestId, k: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { self.inner.body(r, k).await }
        }
        #[async_trait]
        impl TabDriver for FillDriver {
            fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
            fn native_keyboard(&self) -> bool { self.native_keyboard }
            async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> { self.inner.frames().await }
            async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
            async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
            async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
            async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval { self.inner.evaluate(r, e, o).await }
            async fn call(&self, r: &browse_core::Receiver, decl: &str, a: &[browse_core::Arg], o: browse_core::CallOptions) -> browse_core::Eval {
                let op = decl.split("this.").nth(1).and_then(|s| s.split('(').next()).unwrap_or("call");
                match op {
                    "kind" => {
                        let idx = self.kind_calls.fetch_add(1, Ordering::SeqCst).min(self.kinds.len() - 1);
                        Ok(Ok(browse_core::Evaluated::Json(json!(self.kinds[idx]))))
                    }
                    "isFocused" => Ok(Ok(browse_core::Evaluated::Json(json!(self.focused.load(Ordering::SeqCst))))),
                    "fill" => {
                        self.focused.store(true, Ordering::SeqCst);
                        Ok(Ok(browse_core::Evaluated::Json(json!(self.fill_state))))
                    }
                    _ => self.inner.call(r, decl, a, o).await,
                }
            }
            async fn release(&self, r: Vec<browse_core::RemoteRef>) { self.inner.release(r).await }
            async fn adopt(&self, r: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(r, w).await }
            async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
            async fn content_frame(&self, r: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(r).await }
            async fn set_files(&self, r: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(r, p).await }
            async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> {
                if matches!(e, browse_core::PointerEvent::Down { .. }) {
                    self.focused.store(true, Ordering::SeqCst);
                }
                self.inner.pointer(e).await
            }
            async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> { self.inner.key(e).await }
            async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_text(t).await }
            async fn drag(&self, a: (f64, f64), b: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(a, b, s, m).await }
            async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
            async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
            async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
            fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
        }

        let long = "a".repeat(MAX_TYPED_FILL_CHARS + 1);
        struct Case<'a> {
            name: &'a str,
            human: bool,
            native_keyboard: bool,
            kinds: &'static [&'static str],
            fill_state: &'static str,
            value: &'a str,
            want_click: bool,
            want_keys: bool,
            want_insert: bool,
        }
        let cases = [
            Case { name: "human short text-input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "+5", want_click: true, want_keys: true, want_insert: false },
            Case { name: "human number native", human: true, native_keyboard: true, kinds: &["number"], fill_state: "needsinput", value: "12.5", want_click: true, want_keys: true, want_insert: false },
            Case { name: "human number synthetic", human: true, native_keyboard: false, kinds: &["number"], fill_state: "needsinput", value: "12.5", want_click: true, want_keys: false, want_insert: true },
            Case { name: "human text-input synthetic", human: true, native_keyboard: false, kinds: &["text-input"], fill_state: "needsinput", value: "+5", want_click: true, want_keys: true, want_insert: false },
            Case { name: "human swapped to non-text", human: true, native_keyboard: true, kinds: &["text-input", "other"], fill_state: "done", value: "hi", want_click: false, want_keys: false, want_insert: false },
            Case { name: "human legacy input token", human: true, native_keyboard: true, kinds: &["input"], fill_state: "done", value: "hi", want_click: false, want_keys: false, want_insert: false },
            Case { name: "non-human text-input", human: false, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "+5", want_click: false, want_keys: false, want_insert: true },
            Case { name: "human value-set input", human: true, native_keyboard: true, kinds: &["other"], fill_state: "done", value: "#ff0000", want_click: false, want_keys: false, want_insert: false },
            Case { name: "human textarea", human: true, native_keyboard: true, kinds: &["textarea"], fill_state: "needsinput", value: "hi", want_click: true, want_keys: true, want_insert: false },
            Case { name: "human contenteditable", human: true, native_keyboard: true, kinds: &["contenteditable"], fill_state: "needsinput", value: "hi", want_click: true, want_keys: true, want_insert: false },
            Case { name: "human overlong input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: &long, want_click: true, want_keys: false, want_insert: true },
            Case { name: "human mixed non-ascii input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "café", want_click: true, want_keys: true, want_insert: true },
            Case { name: "human unmapped-only input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "пароль", want_click: true, want_keys: false, want_insert: true },
            Case { name: "human control char input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "a\nb", want_click: true, want_keys: false, want_insert: true },
            Case { name: "human clear input", human: true, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "", want_click: true, want_keys: true, want_insert: false },
            Case { name: "non-human clear input", human: false, native_keyboard: true, kinds: &["text-input"], fill_state: "needsinput", value: "", want_click: false, want_keys: true, want_insert: false },
        ];
        for Case { name, human, native_keyboard, kinds, fill_state, value, want_click, want_keys, want_insert } in cases {
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let state = Arc::new(TabState::default());
            let driver = Arc::new(FillDriver {
                inner: ProtectedFlowDriver {
                    events: tokio::sync::broadcast::channel(16).0,
                    log: log.clone(),
                    interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                    protected_nav: false,
                    redirect_mismatch: false,
                    popup: std::sync::atomic::AtomicBool::new(false),
                    popup_on_pointer: None,
                    cut_off: Default::default(),
                    fail_locate: false,
                    key_mode: None,
                    drag_mode: None,
                    second_kind: None,
                    fill_needsvalue: false,
                },
                kinds,
                kind_calls: std::sync::atomic::AtomicUsize::new(0),
                fill_state,
                native_keyboard,
                focused: std::sync::atomic::AtomicBool::new(false),
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state }), file_roots: Vec::new() };
            let c = open_tab(&ctx, 1).await.unwrap();
            if human {
                // Keep pointer at the mock click point (0, 0) so the trajectory finishes without sleeping.
                c.page.input.lock().await.pointer = Some(crate::human::Point { x: 0.0, y: 0.0 });
            }
            let mut input = Input::new(&c.page, human).await;
            let field = Field { spec: Spec::Selector("#f".into()), value: Some(value.to_string()), checked: None };
            let mut fill_state = FillState { budget: EvictionBudget::new(c.page.tab()), armed: false, typed: false };
            fill_one(&c, &mut input, &field, Duration::from_secs(1), false, &mut fill_state).await.unwrap_or_else(|e| panic!("{name}: {e}"));
            let ops: Vec<String> = log.lock().unwrap().iter().map(|(op, _)| op.clone()).collect();
            assert_eq!(ops.iter().any(|op| op == "pointer:down"), want_click, "{name}: click: {ops:?}");
            assert_eq!(ops.iter().any(|op| op.starts_with("key:")), want_keys, "{name}: keys: {ops:?}");
            assert_eq!(ops.iter().any(|op| op.starts_with("insert:")), want_insert, "{name}: insert: {ops:?}");
            if value.is_empty() {
                let expected_clear = if human { "key:Backspace" } else { "key:Delete" };
                let other_clear = if human { "key:Delete" } else { "key:Backspace" };
                assert!(ops.iter().any(|op| op == expected_clear), "{name}: expected {expected_clear}: {ops:?}");
                assert!(!ops.iter().any(|op| op == other_clear), "{name}: unexpected {other_clear}: {ops:?}");
            }
        }
    }

    #[tokio::test]
    async fn fill_cancelled_after_select_all_modifier_down_releases_modifier() {
        type KeyRec = (bool, String, String, browse_core::Modifiers);
        struct CancelFillDriver {
            inner: ProtectedFlowDriver,
            platform: &'static str,
            keys: Arc<std::sync::Mutex<Vec<KeyRec>>>,
            hang_a: std::sync::atomic::AtomicBool,
            entered: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl browse_core::CaptureDriver for CancelFillDriver {
            async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { self.inner.console().await }
            async fn network(&self, o: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { self.inner.network(o).await }
            async fn body(&self, r: &browse_core::RequestId, k: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { self.inner.body(r, k).await }
        }
        #[async_trait]
        impl TabDriver for CancelFillDriver {
            fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
            async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> { self.inner.frames().await }
            async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
            async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
            async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
            async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval {
                if e == "navigator.platform" {
                    return Ok(Ok(browse_core::Evaluated::Json(json!(self.platform))));
                }
                self.inner.evaluate(r, e, o).await
            }
            async fn call(&self, r: &browse_core::Receiver, decl: &str, a: &[browse_core::Arg], o: browse_core::CallOptions) -> browse_core::Eval {
                if decl.contains("nonEmpty") {
                    return Ok(Ok(browse_core::Evaluated::Json(json!({ "state": "needsinput", "nonEmpty": true }))));
                }
                self.inner.call(r, decl, a, o).await
            }
            async fn release(&self, r: Vec<browse_core::RemoteRef>) { self.inner.release(r).await }
            async fn adopt(&self, r: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(r, w).await }
            async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
            async fn content_frame(&self, r: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(r).await }
            async fn set_files(&self, r: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(r, p).await }
            async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> { self.inner.pointer(e).await }
            async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
                let hang = e.down && e.key == "a" && self.hang_a.swap(false, Ordering::SeqCst);
                self.keys.lock().unwrap().push((e.down, e.code.clone(), e.key.clone(), e.modifiers));
                if hang {
                    self.entered.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
            async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_text(t).await }
            async fn drag(&self, a: (f64, f64), b: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(a, b, s, m).await }
            async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
            async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
            async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
            fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
        }

        for (platform, mod_code, mod_key, mod_flag) in [
            ("Linux x86_64", "ControlLeft", "Control", browse_core::Modifiers::CONTROL),
            ("MacIntel", "MetaLeft", "Meta", browse_core::Modifiers::META),
        ] {
            let keys = Arc::new(std::sync::Mutex::new(Vec::new()));
            let entered = Arc::new(tokio::sync::Notify::new());
            let driver = Arc::new(CancelFillDriver {
                inner: ProtectedFlowDriver {
                    events: tokio::sync::broadcast::channel(16).0,
                    log: Arc::new(std::sync::Mutex::new(Vec::new())),
                    interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                    protected_nav: false,
                    redirect_mismatch: false,
                    popup: std::sync::atomic::AtomicBool::new(false),
                    popup_on_pointer: None,
                    cut_off: Default::default(),
                    fail_locate: false,
                    key_mode: None,
                    drag_mode: None,
                    second_kind: None,
                    fill_needsvalue: false,
                },
                platform,
                keys: keys.clone(),
                hang_a: std::sync::atomic::AtomicBool::new(true),
                entered: entered.clone(),
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            let c = open_tab(&ctx, 1).await.unwrap();
            {
                let mut input = Input::new(&c.page, true).await;
                let field = Field { spec: Spec::Selector("#f".into()), value: Some("hi".into()), checked: None };
                let mut fill_state = FillState { budget: EvictionBudget::new(c.page.tab()), armed: false, typed: false };
                let fut = fill_one(&c, &mut input, &field, Duration::from_secs(5), false, &mut fill_state);
                tokio::pin!(fut);
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        biased;
                        res = &mut fut => panic!("{platform}: fill unexpectedly completed: {res:?}"),
                        _ = entered.notified() => {}
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("{platform}: timed out waiting for select-all keydown"));
            }
            let first: Vec<KeyRec> = std::mem::take(&mut *keys.lock().unwrap());
            assert_eq!(
                first,
                vec![
                    (true, mod_code.to_string(), mod_key.to_string(), mod_flag),
                    (true, "KeyA".to_string(), "a".to_string(), mod_flag),
                ],
                "{platform}"
            );

            let mut next = Input::new(&c.page, false).await;
            next.press("x").await.unwrap();
            let second: Vec<KeyRec> = std::mem::take(&mut *keys.lock().unwrap());
            assert_eq!(
                second,
                vec![
                    (false, mod_code.to_string(), mod_key.to_string(), browse_core::Modifiers::NONE),
                    (true, "KeyX".to_string(), "x".to_string(), browse_core::Modifiers::NONE),
                    (false, "KeyX".to_string(), "x".to_string(), browse_core::Modifiers::NONE),
                ],
                "{platform}"
            );
        }
    }

    #[test]
    fn type_and_press_limits_grow_with_their_keys() {
        let secs = |name: &str, args: Value| overall_limit(name, &args).as_secs();
        assert_eq!(secs("type", json!({ "text": "short" })), 21);
        // Human-like typing runs at about ten characters a second: 300 of them need more than the old flat 20 s.
        assert_eq!(secs("type", json!({ "text": "a".repeat(300) })), 95);
        assert_eq!(secs("type", json!({ "text": "a".repeat(300), "delay": 50 })), 110);
        assert_eq!(secs("type", json!({ "text": "a".repeat(300), "insert": true })), 20, "inserted text is one step");
        assert_eq!(secs("press", json!({ "key": ["Tab", "Tab", "Enter"], "count": 100 })), 95);
        assert_eq!(secs("press", json!({ "key": "Enter" })), 20);
        assert_eq!(secs("type", json!({ "text": "a".repeat(100_000) })), 610, "still capped");
        assert_eq!(secs("click", json!({})), 20);
    }

    /// Issue #671: input cut off after dispatch (including modifier release, partial typing, submit Enter key-up,
    /// bare detach, and post-down drag) must emit an uncertain-delivery message without advising a retry, while
    /// pre-dispatch refusals (including pre-down drag refusal) pass the original message through.
    #[tokio::test]
    async fn input_cut_off_after_dispatch_does_not_suggest_retry() {
        let make_ctx = |key_mode, fail_locate, drag_mode| {
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: false,
                redirect_mismatch: false,
                popup: std::sync::atomic::AtomicBool::new(false),
                popup_on_pointer: None,
                cut_off: Default::default(),
                fail_locate,
                key_mode,
                drag_mode,
                second_kind: None,
                fill_needsvalue: false,
            });
            ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() }
        };
        let all = tools();
        let find = |name: &str| all.iter().find(|t| t.spec().name == name).unwrap().clone();
        let press_tool = find("press");
        let click_tool = find("click");
        let drag_tool = find("drag");
        let fill_tool = find("fill");
        let type_tool = find("type");

        for (label, tool, args, key_mode, fail_locate, drag_mode, uncertain) in [
            ("press down-popup", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("down-popup"), false, None, false),
            ("press up-popup", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("up-popup"), false, None, true),
            ("press down-interrupted", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("down-interrupted"), false, None, true),
            ("press down-detach", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("down-detach"), false, None, true),
            ("press down-timeout", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("down-timeout"), false, None, true),
            ("press down-closed", &press_tool, json!({ "tab": 1, "key": "Enter" }), Some("down-closed"), false, None, true),
            ("press shifted down-popup", &press_tool, json!({ "tab": 1, "key": "!" }), Some("down-popup"), false, None, false),
            ("press shifted down-interrupted", &press_tool, json!({ "tab": 1, "key": "!" }), Some("down-interrupted"), false, None, true),
            ("press shifted down-timeout", &press_tool, json!({ "tab": 1, "key": "!" }), Some("down-timeout"), false, None, true),
            ("press shifted down-closed", &press_tool, json!({ "tab": 1, "key": "!" }), Some("down-closed"), false, None, true),
            ("press insert-popup", &press_tool, json!({ "tab": 1, "key": "é" }), Some("insert-popup"), false, None, false),
            ("press insert-interrupted", &press_tool, json!({ "tab": 1, "key": "é" }), Some("insert-interrupted"), false, None, true),
            ("press insert-timeout", &press_tool, json!({ "tab": 1, "key": "é" }), Some("insert-timeout"), false, None, true),
            ("press insert-closed", &press_tool, json!({ "tab": 1, "key": "é" }), Some("insert-closed"), false, None, true),
            ("press second-key-popup", &press_tool, json!({ "tab": 1, "key": ["Tab", "Enter"] }), Some("enter-down-popup"), false, None, true),
            ("click modifier-up-popup", &click_tool, json!({ "tab": 1, "selector": "#ok", "modifiers": ["Shift"] }), Some("modifier-up-popup"), false, None, true),
            ("drag locate-popup", &drag_tool, json!({ "tab": 1, "from": { "selector": "#a" }, "to": { "selector": "#b" } }), None, true, None, false),
            ("drag pre-down-popup", &drag_tool, json!({ "tab": 1, "from": { "selector": "#a" }, "to": { "selector": "#b" } }), None, false, Some("pre-down-popup"), false),
            ("drag post-down-popup", &drag_tool, json!({ "tab": 1, "from": { "selector": "#a" }, "to": { "selector": "#b" } }), None, false, Some("post-down-popup"), true),
            ("drag down-interrupted", &drag_tool, json!({ "tab": 1, "from": { "selector": "#a" }, "to": { "selector": "#b" } }), None, false, Some("down-interrupted"), true),
            ("type partial-popup", &type_tool, json!({ "tab": 1, "selector": "#email", "text": "ab" }), Some("second-char-popup"), false, None, true),
            ("type submit-up-popup", &type_tool, json!({ "tab": 1, "selector": "#email", "text": "a", "submit": true }), Some("enter-up-popup"), false, None, true),
            ("type submit-shift-up-popup", &type_tool, json!({ "tab": 1, "selector": "#email", "text": "A", "submit": true }), Some("modifier-up-popup"), false, None, true),
            ("fill submit-up-popup", &fill_tool, json!({ "tab": 1, "selector": "#email", "value": "a", "submit": true }), Some("enter-up-popup"), false, None, true),
            ("fill submit-down-popup", &fill_tool, json!({ "tab": 1, "selector": "#email", "value": "a", "submit": true }), Some("enter-down-popup"), false, None, true),
        ] {
            let text = match tool.call(make_ctx(key_mode, fail_locate, drag_mode), args).await {
                Ok(out) => text_of(&out),
                Err(error) => error.to_string(),
            };
            assert_eq!(text.contains("may already have handled it"), uncertain, "{label}: {text}");
            let lower = text.to_ascii_lowercase();
            if uncertain {
                assert!(!lower.contains("retry") && !lower.contains("try again"), "{label}: {text}");
            } else {
                assert!(text.contains("is covering the page"), "{label}: {text}");
            }
        }
    }

    #[tokio::test]
    async fn fill_does_not_replay_when_kind_changes_to_dom_mutating() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(true),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: Some("other"),
            fill_needsvalue: false,
        });
        let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
        let fill_tool = tools().into_iter().find(|t| t.spec().name == "fill").unwrap();
        let out = fill_tool.call(ctx, json!({ "tab": 1, "selector": "#date", "value": "2026-12-24" })).await.unwrap();
        assert!(out.is_error, "{}", text_of(&out));
        let text = text_of(&out);
        assert!(text.contains("may already have handled it"), "{text}");
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{text}");
        let entries = log.lock().unwrap().clone();
        assert_eq!(entries.iter().filter(|(op, _)| op == "fill").count(), 1, "DOM-mutating fill must not replay: {entries:?}");
    }

    #[test]
    fn protocol_error_text_never_triggers_typed_interrupt_or_protected_ui() {
        for raw in [
            format!("Runtime.callFunctionOn {}", snapshot::INTERRUPTED_COMMAND),
            "Another extension's popup is covering the page in tab 1.".into(),
            "The page navigated or re-rendered while browse was reading it; try again.".into(),
        ] {
            let err = anyhow::Error::new(browse_core::DriverError::Protocol(raw.clone()));
            assert!(!target::is_input_interrupt(&err), "{raw}");
            assert!(!crate::input::is_interrupted(&err), "{raw}");
            assert!(!navigation::is_protected_ui_error(&err), "{raw}");
        }
        let detached = anyhow::Error::new(browse_core::DriverError::Interrupted { message: "cut off".into(), reattached: false });
        assert!(crate::input::is_interrupted(&detached));
        assert!(!target::is_input_interrupt(&detached));
    }

    #[tokio::test]
    async fn fill_does_not_replay_when_input_flips_type_before_fill() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let driver = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: log.clone(),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(true),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: true,
        });
        let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
        let fill_tool = tools().into_iter().find(|t| t.spec().name == "fill").unwrap();
        let out = fill_tool.call(ctx, json!({ "tab": 1, "selector": "#date", "value": "2026-12-24" })).await.unwrap();
        assert!(out.is_error, "{}", text_of(&out));
        let text = text_of(&out);
        assert!(text.contains("may already have handled it"), "{text}");
        let lower = text.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{text}");
        let entries = log.lock().unwrap().clone();
        // Exactly 2 calls: the selectOnly probe ("needsvalue") and the single interrupted value-setting fill.
        assert_eq!(entries.iter().filter(|(op, _)| op == "fill").count(), 2, "must not replay after needsvalue: {entries:?}");
    }

    #[tokio::test]
    async fn retry_after_interrupt_ignores_protocol_frame_text_after_reattach() {
        let driver = Arc::new(ProtectedFlowDriver {
            events: tokio::sync::broadcast::channel(16).0,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
            interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
            interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
            protected_nav: false,
            redirect_mismatch: false,
            popup: std::sync::atomic::AtomicBool::new(false),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        });
        let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
        let c = open_tab(&ctx, 1).await.unwrap();
        let old_attachment = c.page.attachment().wrapping_add(1);
        let spec = Spec::Selector("#x".into());
        for raw in ["The frame is gone", "The iframe's document is not available"] {
            let proto = anyhow::Error::new(browse_core::DriverError::Protocol(raw.into()));
            assert!(!target::retry_after_interrupt(&c.page, &c.tab_state, &spec, &proto, old_attachment).await, "{raw}");
            let typed = anyhow::Error::new(crate::page::FrameUnavailable(raw));
            assert!(target::retry_after_interrupt(&c.page, &c.tab_state, &spec, &typed, old_attachment).await, "{raw}");
        }
        let gone = anyhow::Error::new(target::TargetGone::DetachedFrame("iframe is gone".into()));
        assert!(target::retry_after_interrupt(&c.page, &c.tab_state, &spec, &gone, old_attachment).await);
    }

    #[tokio::test]
    async fn first_key_popup_after_prior_dispatch_does_not_suggest_retry() {
        let make_ctx = |key_mode| {
            let driver = Arc::new(ProtectedFlowDriver {
                events: tokio::sync::broadcast::channel(16).0,
                log: Arc::new(std::sync::Mutex::new(Vec::new())),
                interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                protected_nav: false,
                redirect_mismatch: false,
                popup: std::sync::atomic::AtomicBool::new(false),
                popup_on_pointer: None,
                cut_off: Default::default(),
                fail_locate: false,
                key_mode: Some(key_mode),
                drag_mode: None,
                second_kind: None,
                fill_needsvalue: false,
            });
            ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() }
        };

        // Sequential focus click -> type first-key popup refusal.
        let c = open_tab(&make_ctx("down-popup"), 1).await.unwrap();
        let mut input = Input::new(&c.page, false).await;
        input.mark_dispatched();
        let budget = EvictionBudget::new(c.page.tab());
        let err = actions::type_and_submit(&budget, &mut input, "a", 0.0, false, false).await.unwrap_err().to_string();
        assert!(err.contains("may already have handled it"), "{err}");
        let lower = err.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{err}");

        // Sequential focus click -> press first-key popup refusal.
        let c = open_tab(&make_ctx("down-popup"), 1).await.unwrap();
        let mut input = Input::new(&c.page, false).await;
        input.mark_dispatched();
        let keys = actions::EscapePress::new(vec!["Enter".into()], 1, &json!({ "selector": "#email" }), None);
        let mut out = Map::new();
        let err = keys.press(&c.page, &mut input, &mut out).await.unwrap_err().to_string();
        assert!(err.contains("may already have handled it"), "{err}");
        let lower = err.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{err}");

        // Nested fill: prior focus click / Select All inside the outer field phase -> insert popup refusal.
        let c = open_tab(&make_ctx("insert-popup"), 1).await.unwrap();
        let mut input = Input::new(&c.page, false).await;
        let field = parse_field(&json!({ "selector": "#email", "value": "a" })).unwrap();
        let mut fill_state = FillState { budget: EvictionBudget::new(c.page.tab()), armed: false, typed: false };
        let mut outer = input.phase(SideEffect::Fill);
        outer.mark_dispatched();
        let res = fill_one_scoped(&c, &mut outer, &field, Duration::from_secs(1), false, &mut fill_state).await;
        let delivery = outer.finish(res);
        assert!(matches!(delivery, Delivery::Uncertain { effect: SideEffect::Fill, .. }), "{delivery:?}");
        let err = crate::input::after_dispatch(delivery).unwrap_err().to_string();
        assert!(err.contains("may already have handled it"), "{err}");
        let lower = err.to_ascii_lowercase();
        assert!(!lower.contains("retry") && !lower.contains("try again"), "{err}");
    }

    #[tokio::test]
    async fn select_guards_disabled_before_calling_legacy_select_options() {
        // Simulates a v0.5.1/v0.5.2 Firefox add-on (ffext-helpers-v1): checkStates is present and follows labels /
        // disabled fieldsets, while selectOptions has no :disabled guard and selectState only reads element.disabled.
        struct LegacySelectDriver {
            inner: ProtectedFlowDriver,
            state: &'static str,
            select_calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl browse_core::CaptureDriver for LegacySelectDriver {
            async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { self.inner.console().await }
            async fn network(&self, o: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { self.inner.network(o).await }
            async fn body(&self, r: &browse_core::RequestId, k: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { self.inner.body(r, k).await }
        }
        #[async_trait]
        impl TabDriver for LegacySelectDriver {
            fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
            async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> { self.inner.frames().await }
            async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
            async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
            async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
            async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval { self.inner.evaluate(r, e, o).await }
            async fn call(&self, r: &browse_core::Receiver, decl: &str, a: &[browse_core::Arg], o: browse_core::CallOptions) -> browse_core::Eval {
                let op = if decl.starts_with("function (spec,") {
                    decl.split("this.").nth(1).and_then(|s| s.split('(').next()).unwrap_or("call")
                } else {
                    "call"
                };
                match op {
                    "checkStates" => Ok(Ok(browse_core::Evaluated::Json(json!(self.state)))),
                    "selectOptions" => {
                        self.select_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(Ok(browse_core::Evaluated::Json(json!([]))))
                    }
                    _ if decl.contains("selectedIndex: element.selectedIndex") => Ok(Ok(browse_core::Evaluated::Json(json!({
                        "multiple": false,
                        "disabled": false,
                        "selectedIndex": 0,
                        "options": [{ "index": 0, "value": "free", "label": "Free", "disabled": false, "hidden": false }],
                    })))),
                    _ => self.inner.call(r, decl, a, o).await,
                }
            }
            async fn release(&self, r: Vec<browse_core::RemoteRef>) { self.inner.release(r).await }
            async fn adopt(&self, r: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(r, w).await }
            async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
            async fn content_frame(&self, r: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(r).await }
            async fn set_files(&self, r: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(r, p).await }
            async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> { self.inner.pointer(e).await }
            async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> { self.inner.key(e).await }
            async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_text(t).await }
            async fn drag(&self, a: (f64, f64), b: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(a, b, s, m).await }
            async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
            async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
            async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
            fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
        }

        let make = |state| {
            let driver = Arc::new(LegacySelectDriver {
                inner: ProtectedFlowDriver {
                    events: tokio::sync::broadcast::channel(16).0,
                    log: Arc::new(std::sync::Mutex::new(Vec::new())),
                    interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                    protected_nav: false,
                    redirect_mismatch: false,
                    popup: std::sync::atomic::AtomicBool::new(false),
                    popup_on_pointer: None,
                    cut_off: Default::default(),
                    fail_locate: false,
                    key_mode: None,
                    drag_mode: None,
                    second_kind: None,
                    fill_needsvalue: false,
                },
                state,
                select_calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let ctx = ToolContext {
                browser: Arc::new(TrackingEvictBrowser { driver: driver.clone(), state: Arc::new(TabState::default()) }),
                file_roots: Vec::new(),
            };
            (driver, ctx)
        };
        let element = crate::page::Element {
            frame: "main".into(),
            handle: browse_core::RemoteRef::new(
                browse_core::FrameId::from("main"),
                browse_core::World::Isolated,
                browse_core::DocumentId(1),
                "el",
            ),
        };

        // Clearing a disabled select (values: []) must fail before calling the unguarded legacy selectOptions.
        let (disabled, ctx) = make("enabled");
        let c = open_tab(&ctx, 1).await.unwrap();
        let err = select_options(&c, &element, &[], Duration::ZERO).await.unwrap_err().to_string();
        assert_eq!(err, "The select is disabled");
        assert_eq!(disabled.select_calls.load(Ordering::SeqCst), 0);

        // Selecting the already-selected option with human input must not trust legacy selectState's disabled: false.
        let mut input = Input::new(&c.page, true).await;
        let by_key = select_by_key(&c, &mut input, &element, &[json!({ "valueOrLabel": "free" })]).await.unwrap();
        assert_eq!(by_key, None);

        // An enabled select still reaches selectOptions on the legacy add-on.
        let (enabled, ctx) = make("ok");
        let c = open_tab(&ctx, 1).await.unwrap();
        assert_eq!(select_options(&c, &element, &[], Duration::ZERO).await.unwrap(), json!([]));
        assert_eq!(enabled.select_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn select_by_key_stops_when_popup_closes_or_navigates_and_escapes_on_enter_error() {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Mode {
            CloseAfterFirstChar,
            NavigateAfterFirstChar,
            FailEnter,
        }

        struct PopupSelectDriver {
            inner: ProtectedFlowDriver,
            mode: Mode,
            open: std::sync::atomic::AtomicBool,
            keys: std::sync::Mutex<Vec<String>>,
            page: std::sync::Mutex<Option<std::sync::Weak<TabPage>>>,
        }

        #[async_trait]
        impl browse_core::CaptureDriver for PopupSelectDriver {
            async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { self.inner.console().await }
            async fn network(&self, o: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { self.inner.network(o).await }
            async fn body(&self, r: &browse_core::RequestId, k: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { self.inner.body(r, k).await }
        }

        #[async_trait]
        impl TabDriver for PopupSelectDriver {
            fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
            async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> { self.inner.frames().await }
            async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
            async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
            async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
            async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval {
                if e == "navigator.platform" {
                    return Ok(Ok(browse_core::Evaluated::Json(json!("Linux x86_64"))));
                }
                self.inner.evaluate(r, e, o).await
            }
            async fn call(&self, r: &browse_core::Receiver, decl: &str, a: &[browse_core::Arg], o: browse_core::CallOptions) -> browse_core::Eval {
                if decl.starts_with("function (element)") {
                    if decl.contains("selectedIndex: element.selectedIndex") {
                        return Ok(Ok(browse_core::Evaluated::Json(json!({
                            "multiple": false,
                            "disabled": false,
                            "selectedIndex": 0,
                            "options": [
                                { "index": 0, "value": "us", "label": "United States", "disabled": false, "hidden": false },
                                { "index": 1, "value": "gb", "label": "United Kingdom", "disabled": false, "hidden": false },
                                { "index": 2, "value": "ua", "label": "Ukraine", "disabled": false, "hidden": false },
                            ],
                        }))));
                    }
                    if decl.contains("element.size > 1") {
                        return Ok(Ok(browse_core::Evaluated::Json(json!(true))));
                    }
                    if decl.contains("element.isConnected") && decl.contains("element.matches(\":open\")") {
                        return Ok(Ok(browse_core::Evaluated::Json(json!(self.open.load(Ordering::SeqCst)))));
                    }
                }
                self.inner.call(r, decl, a, o).await
            }
            async fn release(&self, r: Vec<browse_core::RemoteRef>) { self.inner.release(r).await }
            async fn adopt(&self, r: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(r, w).await }
            async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
            async fn content_frame(&self, r: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(r).await }
            async fn set_files(&self, r: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(r, p).await }
            async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> { self.inner.pointer(e).await }
            async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> {
                if !e.down {
                    return Ok(());
                }
                self.keys.lock().unwrap().push(e.key.clone());
                match e.key.as_str() {
                    "ArrowDown" => {
                        self.open.store(true, Ordering::SeqCst);
                        Ok(())
                    }
                    "u" if self.mode == Mode::CloseAfterFirstChar => {
                        self.open.store(false, Ordering::SeqCst);
                        Ok(())
                    }
                    "u" if self.mode == Mode::NavigateAfterFirstChar => {
                        let _ = self.inner.events.send(browse_core::PageEvent::Committed {
                            frame: browse_core::FrameId::from("main"),
                            url: "https://login.example/next".into(),
                            document: browse_core::DocumentId(2),
                            navigation: None,
                            name: String::new(),
                        });
                        let page = self.page.lock().unwrap().as_ref().and_then(std::sync::Weak::upgrade);
                        if let Some(page) = page {
                            let waited = tokio::time::timeout(Duration::from_secs(2), async {
                                while page.frame("main").is_some_and(|f| f.generation == 1) {
                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                }
                            })
                            .await;
                            assert!(waited.is_ok(), "expected TabPage to apply Committed event");
                        }
                        Ok(())
                    }
                    "Enter" if self.mode == Mode::FailEnter => {
                        Err(browse_core::DriverError::Refused("enter blocked".into()))
                    }
                    "Escape" => {
                        self.open.store(false, Ordering::SeqCst);
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_text(t).await }
            async fn drag(&self, a: (f64, f64), b: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(a, b, s, m).await }
            async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
            async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
            async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
            fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
        }

        async fn run(mode: Mode) -> (Result<Option<Value>>, Vec<String>, bool) {
            let driver = Arc::new(PopupSelectDriver {
                inner: ProtectedFlowDriver {
                    events: tokio::sync::broadcast::channel(16).0,
                    log: Arc::new(std::sync::Mutex::new(Vec::new())),
                    interrupt_first_fill: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_focus: std::sync::atomic::AtomicBool::new(false),
                    interrupt_first_insert: std::sync::atomic::AtomicBool::new(false),
                    protected_nav: false,
                    redirect_mismatch: false,
                    popup: std::sync::atomic::AtomicBool::new(false),
                    popup_on_pointer: None,
                    cut_off: Default::default(),
                    fail_locate: false,
                    key_mode: None,
                    drag_mode: None,
                    second_kind: None,
                    fill_needsvalue: false,
                },
                mode,
                open: std::sync::atomic::AtomicBool::new(false),
                keys: std::sync::Mutex::new(Vec::new()),
                page: std::sync::Mutex::new(None),
            });
            let ctx = ToolContext {
                browser: Arc::new(TrackingEvictBrowser { driver: driver.clone(), state: Arc::new(TabState::default()) }),
                file_roots: Vec::new(),
            };
            let element = crate::page::Element {
                frame: "main".into(),
                handle: browse_core::RemoteRef::new(
                    browse_core::FrameId::from("main"),
                    browse_core::World::Isolated,
                    browse_core::DocumentId(1),
                    "el",
                ),
            };
            let c = open_tab(&ctx, 1).await.unwrap();
            *driver.page.lock().unwrap() = Some(Arc::downgrade(&c.page));
            let mut input = Input::new(&c.page, true).await;
            let outcome = select_by_key(&c, &mut input, &element, &[json!({ "valueOrLabel": "Ukraine" })]).await;
            let keys = driver.keys.lock().unwrap().clone();
            let open = driver.open.load(Ordering::SeqCst);
            (outcome, keys, open)
        }

        let (closed, closed_keys, _) = run(Mode::CloseAfterFirstChar).await;
        assert_eq!(closed.unwrap(), None);
        assert_eq!(closed_keys, vec!["Alt", "ArrowDown", "u"]);

        let (navigated, navigated_keys, _) = run(Mode::NavigateAfterFirstChar).await;
        assert_eq!(navigated.unwrap(), None);
        assert_eq!(navigated_keys, vec!["Alt", "ArrowDown", "u"]);

        let (failed, failed_keys, still_open) = run(Mode::FailEnter).await;
        let err = failed.unwrap_err().to_string();
        assert!(err.contains("enter blocked"), "{err}");
        assert_eq!(failed_keys, vec!["Alt", "ArrowDown", "u", "k", "Enter", "Escape"]);
        assert!(!still_open);
    }

    fn base_protected_driver(events: tokio::sync::broadcast::Sender<browse_core::PageEvent>, protected_nav: bool) -> ProtectedFlowDriver {
        ProtectedFlowDriver {
            events,
            log: Arc::new(std::sync::Mutex::new(Vec::new())),
            interrupt_first_fill: Default::default(),
            interrupt_first_focus: Default::default(),
            interrupt_first_insert: Default::default(),
            protected_nav,
            redirect_mismatch: false,
            popup: Default::default(),
            popup_on_pointer: None,
            cut_off: Default::default(),
            fail_locate: false,
            key_mode: None,
            drag_mode: None,
            second_kind: None,
            fill_needsvalue: false,
        }
    }

    type CallHook = Box<dyn Fn(&str) -> Option<browse_core::Eval> + Send + Sync>;

    struct CallOverrideDriver {
        inner: ProtectedFlowDriver,
        url: Option<&'static str>,
        on_call: CallHook,
    }

    #[async_trait]
    impl browse_core::CaptureDriver for CallOverrideDriver {
        async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> { self.inner.console().await }
        async fn network(&self, o: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> { self.inner.network(o).await }
        async fn body(&self, r: &browse_core::RequestId, k: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> { self.inner.body(r, k).await }
    }

    #[async_trait]
    impl TabDriver for CallOverrideDriver {
        fn events(&self) -> tokio::sync::broadcast::Receiver<browse_core::PageEvent> { self.inner.events() }
        async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
            match self.url {
                Some(url) => Ok(vec![browse_core::Frame { id: "main".into(), parent: None, url: url.into(), name: String::new(), document: browse_core::DocumentId(1) }]),
                None => self.inner.frames().await,
            }
        }
        async fn navigate(&self, u: &str, r: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> { self.inner.navigate(u, r).await }
        async fn reload(&self, i: bool) -> browse_core::DriverResult<()> { self.inner.reload(i).await }
        async fn traverse_history(&self, d: i32) -> browse_core::DriverResult<bool> { self.inner.traverse_history(d).await }
        async fn evaluate(&self, r: &browse_core::Realm, e: &str, o: browse_core::CallOptions) -> browse_core::Eval { self.inner.evaluate(r, e, o).await }
        async fn call(&self, r: &browse_core::Receiver, decl: &str, a: &[browse_core::Arg], o: browse_core::CallOptions) -> browse_core::Eval {
            if let Some(reply) = (self.on_call)(decl) { return reply; }
            self.inner.call(r, decl, a, o).await
        }
        async fn release(&self, r: Vec<browse_core::RemoteRef>) { self.inner.release(r).await }
        async fn adopt(&self, r: &browse_core::RemoteRef, w: browse_core::World) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.adopt(r, w).await }
        async fn frame_element(&self, f: &browse_core::FrameId) -> browse_core::DriverResult<browse_core::RemoteRef> { self.inner.frame_element(f).await }
        async fn content_frame(&self, r: &browse_core::RemoteRef) -> browse_core::DriverResult<Option<browse_core::FrameId>> { self.inner.content_frame(r).await }
        async fn set_files(&self, r: &browse_core::RemoteRef, p: &[std::path::PathBuf]) -> browse_core::DriverResult<()> { self.inner.set_files(r, p).await }
        async fn pointer(&self, e: browse_core::PointerEvent) -> browse_core::DriverResult<()> { self.inner.pointer(e).await }
        async fn key(&self, e: browse_core::KeyEvent) -> browse_core::DriverResult<()> { self.inner.key(e).await }
        async fn insert_text(&self, t: &str) -> browse_core::DriverResult<()> { self.inner.insert_text(t).await }
        async fn drag(&self, a: (f64, f64), b: (f64, f64), s: &[browse_core::PointerStep], m: browse_core::Modifiers) -> browse_core::DragDelivery { self.inner.drag(a, b, s, m).await }
        async fn answer_dialog(&self, a: bool, t: Option<&str>) -> browse_core::DriverResult<()> { self.inner.answer_dialog(a, t).await }
        async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> { self.inner.viewport().await }
        async fn screenshot(&self, s: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> { self.inner.screenshot(s).await }
        fn capture(&self) -> &dyn browse_core::CaptureDriver { self }
    }

    #[tokio::test]
    async fn fill_hides_value_when_is_secret_fails_or_returns_non_bool() {
        let fill_tool = tools().into_iter().find(|t| t.spec().name == "fill").unwrap();
        let secret = "s3cr3t-p@ss";
        for case in 0..3 {
            let driver = Arc::new(CallOverrideDriver {
                inner: base_protected_driver(tokio::sync::broadcast::channel(16).0, false),
                url: None,
                on_call: Box::new(move |decl| {
                    decl.contains("this.isSecret(").then(|| match case {
                        0 => Err(browse_core::DriverError::Protocol("boom".into())),
                        1 => Ok(Ok(browse_core::Evaluated::Json(Value::Null))),
                        _ => Ok(Ok(browse_core::Evaluated::Json(json!("false")))),
                    })
                }),
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            let out = fill_tool.call(ctx, json!({ "tab": 1, "selector": "#pw", "value": secret })).await.unwrap();
            assert!(!out.is_error, "{}", text_of(&out));
            let body = text_of(&out);
            assert!(!body.contains(secret), "leaked plaintext: {body}");
            assert!(body.contains("[hidden: 11 characters]"), "{body}");
        }
    }

    #[tokio::test]
    async fn protected_ui_block_is_not_reported_as_lifecycle_ready() {
        let make_ctx = || {
            let driver = Arc::new(base_protected_driver(tokio::sync::broadcast::channel(16).0, true));
            ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() }
        };

        let ctx = make_ctx();
        let c = open_tab(&ctx, 1).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        assert!(!navigation::wait_lifecycle(&c.page, browse_core::LoadState::Load, None, deadline).await);

        let nav = navigation::goto(&c.page, "https://login.example/passkey", WaitUntil::Load, Duration::from_secs(5), None).await.unwrap();
        assert!(nav.blocked && !nav.timed_out, "{nav:?}");
        c.page.release().await;

        let wait_tool = tools().into_iter().find(|t| t.spec().name == "wait_for").unwrap();
        let out = wait_tool.call(make_ctx(), json!({ "tab": 1, "load": "load", "timeout": 5000 })).await.unwrap();
        assert!(out.is_error, "{}", text_of(&out));
        let body = text_of(&out);
        assert!(body.contains("blocked") && !body.contains("Timed out") && !body.contains("login.example"), "{body}");

        // Protected UI appearing after load + network idle, during DOM settling (initial call or hidden-tab poll),
        // must also fail as blocked without embedding the current URL.
        for block_on_poll in [false, true] {
            let (events, _) = tokio::sync::broadcast::channel(16);
            let tx = events.clone();
            let dom_calls = std::sync::atomic::AtomicUsize::new(0);
            let driver = Arc::new(CallOverrideDriver {
                inner: base_protected_driver(events, false),
                url: Some("https://login.example/callback?code=secret-oauth-code"),
                on_call: Box::new(move |decl| {
                    decl.contains("this.domQuiet(").then(|| {
                        if block_on_poll && dom_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            Ok(Ok(browse_core::Evaluated::Json(json!({ "epoch": 1, "hidden": true }))))
                        } else {
                            Err(browse_core::DriverError::ProtectedUi { message: "Another extension's popup is covering the page.".into(), interrupted: false })
                        }
                    })
                }),
            });
            let ctx = ToolContext { browser: Arc::new(TrackingEvictBrowser { driver, state: Arc::new(TabState::default()) }), file_roots: Vec::new() };
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                for state in [browse_core::LoadState::Load, browse_core::LoadState::NetworkIdle] {
                    let _ = tx.send(browse_core::PageEvent::Loaded { frame: "main".into(), document: browse_core::DocumentId(1), state });
                }
            });
            let out = wait_tool.call(ctx, json!({ "tab": 1, "load": "settle", "timeout": 5000 })).await.unwrap();
            assert!(out.is_error, "block_on_poll={block_on_poll}: {}", text_of(&out));
            let body = text_of(&out);
            assert!(body.contains("blocked") && !body.contains("Timed out"), "block_on_poll={block_on_poll}: {body}");
            assert!(!body.contains("secret-oauth-code") && !body.contains("login.example"), "block_on_poll={block_on_poll}: leaked URL: {body}");
        }
    }
}
