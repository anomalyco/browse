//! The eval tool's page side: wrapping the user's code so declarations stay local and results serialize like the
//! TypeScript implementation, plus the error, timeout and navigation handling around it.

mod last_expression;

use last_expression::last_expression_body_with;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use browse_core::{Arg as DriverArg, CallOptions, DriverError, Evaluated, FrameId, JsError, Realm, Receiver, RemoteRef, Returns, World};
use serde_json::Value;

use crate::page::{Element, StaleContext, TabPage, is_stale};

/// Turns any value into JSON-safe data in the page: Map → object, Set → array, Date → ISO string, Error →
/// {name, message, stack}, DOM nodes → "<tag#id.class>", circular references → "[Circular]", BigInt → "10n",
/// symbols and functions → descriptive strings. Returns `{ value }`, or `{ cut: true }` when the value has more than
/// [MAX_VALUES] values (each typed array element counts): nothing is ever returned half.
const SERIALIZE: &str = r##"(value) => {
  let budget = 100000
  let cut = false
  const stack = new Set()
  const tag = (v) => Object.prototype.toString.call(v)
  const describeNode = (node) => {
    if (node.nodeType === 1) {
      let s = String(node.localName || node.nodeName).toLowerCase()
      if (node.id) s += "#" + node.id
      const cls = typeof node.className === "string" ? node.className.trim().split(/\s+/).filter(Boolean).slice(0, 3) : []
      for (const c of cls) s += "." + c
      const text = String(node.textContent || "").replace(/\s+/g, " ").trim()
      if (text) s += " " + JSON.stringify(text.length > 40 ? text.slice(0, 40) + "…" : text)
      return "<" + s + ">"
    }
    if (node.nodeType === 3) return "#text " + JSON.stringify(String(node.textContent || "").slice(0, 80))
    if (node.nodeType === 9) return "<#document>"
    return "<" + node.nodeName + ">"
  }
  const walk = (v, depth) => {
    if (cut) return null
    if (--budget < 0) { cut = true; return null }
    if (v === null) return null
    switch (typeof v) {
      case "undefined": return undefined
      case "string": case "boolean": return v
      case "number": return Number.isFinite(v) ? v : String(v)
      case "bigint": return v + "n"
      case "symbol": return v.toString()
      case "function": return "[Function " + (v.name || "anonymous") + "]"
    }
    if (stack.has(v)) return "[Circular]"
    if (depth > 30) return "[…]"
    const kind = tag(v)
    if (kind === "[object Window]" || v === globalThis) return "[Window]"
    if (typeof v.nodeType === "number" && typeof v.nodeName === "string") return describeNode(v)
    if (v instanceof Date || kind === "[object Date]") return isNaN(v.getTime()) ? "Invalid Date" : v.toISOString()
    if (v instanceof RegExp || kind === "[object RegExp]") return String(v)
    stack.add(v)
    try {
      if (v instanceof Error || kind === "[object Error]") {
        const out = { name: v.name, message: v.message }
        if (v.stack) out.stack = String(v.stack).split("\n").slice(0, 6).join("\n")
        return out
      }
      if (kind === "[object NodeList]" || kind === "[object HTMLCollection]" || Array.isArray(v)) {
        return Array.from(v, (item) => { const w = walk(item, depth + 1); return w === undefined ? null : w })
      }
      if (v instanceof Map || kind === "[object Map]") {
        // Keys that aren't strings or numbers would collapse when used as object keys: keep [key, value] pairs.
        if (Array.from(v.keys()).some((key) => typeof key !== "string" && typeof key !== "number")) {
          return Array.from(v, ([key, item]) => [walk(key, depth + 1) ?? null, walk(item, depth + 1) ?? null])
        }
        const out = {}
        for (const [key, item] of v) { const w = walk(item, depth + 1); if (w !== undefined) out[String(key)] = w }
        return out
      }
      if (v instanceof Set || kind === "[object Set]") return Array.from(v, (item) => { const w = walk(item, depth + 1); return w === undefined ? null : w })
      if (ArrayBuffer.isView(v)) {
        const items = typeof v.length === "number" ? v : new Uint8Array(v.buffer, v.byteOffset, v.byteLength)
        budget -= items.length
        if (budget < 0) { cut = true; return null }
        return Array.from(items, (n) => typeof n === "bigint" ? n + "n" : n)
      }
      if (v instanceof ArrayBuffer) return "[ArrayBuffer " + v.byteLength + " bytes]"
      if (typeof v.toJSON === "function") {
        try { return walk(v.toJSON(), depth + 1) } catch {}
      }
      const out = {}
      for (const key of Object.keys(v)) {
        let item
        try { item = v[key] } catch (error) { item = "[Thrown: " + (error && error.message || error) + "]" }
        const w = walk(item, depth + 1)
        if (w !== undefined) out[key] = w
      }
      return out
    } finally {
      stack.delete(v)
    }
  }
  const out = walk(value, 0)
  return cut ? { cut: true } : { value: out }
}"##;

/// The most values [SERIALIZE] returns; it must match `budget` there. Each value takes at least a character and a
/// separator, so a value with more is over the eval's character cap anyway.
pub const MAX_VALUES: usize = 100_000;

/// Lines of the wrapper before the user's code, to map exception positions back to it.
const PREFIX_LINES: i64 = 3;

/// A function declaration `async function (__element, __argJson)` running `body` (an async function body built
/// from the user's code) inside its own function, so declarations never leak into the page's global scope. `this`
/// is the global object, as for top-level code. It returns `{ value }`, `{ cut: true }` (too many values to return
/// whole), `{ undefined: true }`, `{ function: true }`
/// (a function result it may not call) or `{ notFunction: true }` (a ref/selector/arg was given but the code isn't a
/// function), the value serialized by [SERIALIZE]. Without a ref/selector/arg, a function whose source is the whole
/// `source` (the code is a function literal, like `() => document.title`) is called with no arguments; any other
/// function (`window.close`, a page's own function) is never called.
pub fn declaration(body: &str, callable: bool, source: &str) -> String {
    let source = serde_json::to_string(source.trim()).unwrap_or_else(|_| "null".into());
    format!(
        "async function (__element, __argJson) {{\nconst __arg = __argJson === undefined ? undefined : JSON.parse(__argJson);\nlet __value = await (async function () {{ {body} }}).call(globalThis);\nif (typeof __value === \"function\") {{ if ({callable}) __value = await __value(__element, __arg); else if (Function.prototype.toString.call(__value).trim() === {source}) __value = await __value(); else return {{ function: true }} }} else if ({callable}) return {{ notFunction: true }};\nreturn __value === undefined ? {{ undefined: true }} : ({SERIALIZE})(__value);\n}}"
    )
}

fn expression_body(expression: &str) -> String {
    format!("return (\n{expression}\n)")
}

fn statements_body(code: &str) -> String {
    format!("\n{code}\n")
}

/// Whether `body` parses as an async function body, checked in browse's isolated world of `frame` by compiling it
/// with the AsyncFunction constructor, which runs nothing. None when that isn't possible (a Content Security Policy
/// that blocks it). Propagates `StaleContext` if the frame navigated or went stale without retrying in a replacement
/// document.
async fn compiles(page: &Arc<TabPage>, frame: &Option<String>, expected_generation: Option<u64>, body: &str) -> Result<Option<bool>> {
    let Some(frame) = frame.as_ref() else {
        return Ok(None);
    };
    match page.call_value_for_generation(frame, expected_generation, "parses", vec![crate::page::v(body)]).await {
        Ok(value) => Ok(value.as_bool()),
        Err(error) if is_lost(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Whether the code has a `return` outside strings and comments (roughly: nested functions count too).
pub fn has_return(code: &str) -> bool {
    static STRIP: std::sync::OnceLock<regex_lite::Regex> = std::sync::OnceLock::new();
    let strip = STRIP.get_or_init(|| regex_lite::Regex::new(r#"(?s)"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|`(?:[^`\\]|\\.)*`|//[^\n]*|/\*.*?\*/"#).unwrap());
    let stripped = strip.replace_all(code, " ");
    regex_lite::Regex::new(r"\breturn\b").unwrap().is_match(&stripped)
}

/// What an eval call needs to run: where and against what.
pub enum Target {
    Element { handle: RemoteRef },
    Realm(Realm),
}

impl Target {
    pub fn frame_id(&self) -> &str {
        match self {
            Target::Element { handle } => handle.frame.as_str(),
            Target::Realm(realm) => realm.frame.as_str(),
        }
    }

    fn receiver(&self) -> Receiver {
        match self {
            Target::Element { handle } => Receiver::Ref(handle.clone()),
            Target::Realm(realm) => Receiver::Global(realm.clone()),
        }
    }

    fn args(&self, arg: Option<&Value>) -> Vec<DriverArg> {
        let second = match arg {
            Some(a) => DriverArg::Json(Value::String(a.to_string())),
            None => DriverArg::Undefined,
        };
        let first = match self {
            Target::Element { handle } => DriverArg::Ref(handle.clone()),
            Target::Realm(_) => DriverArg::Undefined,
        };
        vec![first, second]
    }
}

pub enum Outcome {
    Value(Value),
    /// The value has more than [MAX_VALUES] values; nothing of it is returned.
    Cut,
    Undefined { block: bool },
}

/// Options for an ordinary eval call. Reading the page must not claim a user gesture: `userGesture: true` makes
/// `navigator.userActivation.isActive` / `hasBeenActive` true before the user has clicked or typed anything.
pub(crate) fn call_options() -> CallOptions {
    CallOptions { returns: Returns::Json, await_promise: true, user_activation: false }
}

pub struct Prepared {
    expression: String,
    known: Option<bool>,
    block: bool,
    body: String,
}

/// Compiles and classifies `expression` in `compile`'s isolated world for `expected_generation` without running
/// user code or retrying into a replacement document.
pub async fn prepare(
    page: &Arc<TabPage>,
    compile: Option<String>,
    expected_generation: Option<u64>,
    expression: &str,
) -> Result<Prepared> {
    let compile = &compile;
    prepare_with(expression, |body| async move { compiles(page, compile, expected_generation, &body).await }).await
}

async fn prepare_with<F, Fut>(expression: &str, mut compiles: F) -> Result<Prepared>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Option<bool>>>,
{
    let expression = expression.trim().trim_end_matches(';').trim_end().to_string();
    let known = compiles(expression_body(&expression)).await?;
    let block = known == Some(false);
    let body = if block {
        match last_expression_body_with(&expression, &mut compiles).await? {
            Some(body) => body,
            None => statements_body(&expression),
        }
    } else {
        expression_body(&expression)
    };
    Ok(Prepared { expression, known, block, body })
}

/// Per-dispatch arguments and optional deadline for [`execute`].
pub struct Run<'a> {
    pub arg: Option<&'a Value>,
    pub callable: bool,
    pub deadline: Option<tokio::time::Instant>,
    /// When set (during post-deadline grace polling), [`execute`] only finishes awaiting an already-dispatched
    /// driver call and never dispatches a retry.
    pub drain_only: &'a AtomicBool,
}

#[derive(Debug)]
struct DeadlineElapsed;

impl std::fmt::Display for DeadlineElapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("eval deadline elapsed")
    }
}

impl std::error::Error for DeadlineElapsed {}

pub fn is_deadline_elapsed(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<DeadlineElapsed>())
}

/// Dispatches prepared user code to `target`, guarding every driver dispatch with `can_dispatch(page)` so user code
/// never runs in a replacement document. Sets `dispatched` right before invoking the driver.
pub async fn execute<F>(
    page: &Arc<TabPage>,
    target: &Target,
    prepared: Prepared,
    run: Run<'_>,
    mut can_dispatch: F,
    dispatched: &AtomicBool,
) -> Result<Outcome>
where
    F: FnMut(&TabPage) -> bool,
{
    let Prepared { expression, known, mut block, mut body } = prepared;
    let element = matches!(target, Target::Element { .. });
    let receiver = target.receiver();
    let args = target.args(run.arg);
    let remaining_budget = || -> std::result::Result<Option<Duration>, DeadlineElapsed> {
        if run.drain_only.load(Ordering::SeqCst) {
            return Err(DeadlineElapsed);
        }
        match run.deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                if left.is_zero() { Err(DeadlineElapsed) } else { Ok(Some(left)) }
            }
            None => Ok(None),
        }
    };
    loop {
        if !can_dispatch(page) {
            return Err(anyhow::Error::new(StaleContext));
        }
        let call_timeout = remaining_budget()?;
        dispatched.store(true, Ordering::SeqCst);
        let outcome = match page
            .call_driver_with_timeout(
                &receiver,
                &declaration(&body, run.callable, &expression),
                &args,
                call_options(),
                call_timeout,
            )
            .await
        {
            Err(error)
                if error.chain().any(|e| matches!(e.downcast_ref::<DriverError>(), Some(DriverError::Timeout(_))))
                    && remaining_budget().is_err() =>
            {
                return Err(anyhow::Error::new(DeadlineElapsed));
            }
            other => other?,
        };
        let value = match outcome {
            Err(details) => {
                if known.is_none() && details.is_compile_syntax_error && !block {
                    block = true;
                    body = statements_body(&expression);
                    continue;
                }
                if element && details.name.as_deref() == Some("ReferenceError") {
                    bail!(
                        "{}. With ref or selector, expression must be a function called with the element, e.g. \"(el) => el.textContent\" or \"(el, arg) => …\"",
                        exception_text(&details, &expression)
                    );
                }
                let hint = main_world_hint(target, &details, &expression);
                bail!("{}{}", exception_text(&details, &expression), hint.unwrap_or_default());
            }
            Ok(Evaluated::Json(value)) => value,
            Ok(_) => Value::Null,
        };
        if value["function"] == true {
            bail!("The expression evaluated to a function it doesn't define, which browse never calls on its own; call it yourself: (fn)(), or pass arg (or a ref/selector) to call it with them");
        }
        if value["notFunction"] == true {
            bail!("With {}, expression must be a function, called as (element, arg) => …; e.g. \"(el) => el.textContent\"", if element { "ref or selector" } else { "arg" });
        }
        if value["cut"] == true {
            return Ok(Outcome::Cut);
        }
        if value["undefined"] == true {
            return Ok(Outcome::Undefined { block: block && !body.contains("return (") });
        }
        return Ok(Outcome::Value(value.get("value").cloned().unwrap_or(Value::Null)));
    }
}

/// Names that are never the missing page global (`window.x.y` names `x`, not `window`).
const NOT_GLOBALS: [&str; 6] = ["window", "globalThis", "self", "document", "this", "frames"];

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// The page globals an eval error may be missing: `X` of "X is not defined"; for "Cannot read properties of
/// undefined (reading 'p')", each `X` the code reads `p` from as `X.p`, `X?.p` or `X["p"]` (`window.X.p` included);
/// Firefox's "window.X is undefined" too. At most three, in order.
pub fn missing_globals(details: &JsError, expression: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        if identifier(name) && !NOT_GLOBALS.contains(&name) && !names.iter().any(|n| n == name) && names.len() < 3 {
            names.push(name.to_string());
        }
    };
    let message = details.message.as_str();
    if details.name.as_deref() == Some("ReferenceError") {
        // The message may start with the error's name, as Chromium's exception descriptions do.
        let message = message.strip_prefix("Uncaught ").unwrap_or(message);
        let message = message.strip_prefix("ReferenceError: ").unwrap_or(message);
        if let Some(name) = message.strip_suffix(" is not defined") {
            add(name.trim());
        }
        return names;
    }
    if details.name.as_deref() != Some("TypeError") {
        return names;
    }
    let read = regex_lite::Regex::new(r"Cannot (?:read|set) properties of (?:undefined|null) \((?:reading|setting) '([^']+)'\)").unwrap();
    if let Some(prop) = read.captures(message).map(|c| c[1].to_string()) {
        let prop = regex_lite::escape(&prop);
        let base = r"(?:^|[^\w$.])(?:(?:window|globalThis|self)\s*\.\s*)?([A-Za-z_$][\w$]*)\s*";
        let uses = regex_lite::Regex::new(&format!(r#"{base}(?:\?\.\s*|\.\s*){prop}(?:[^\w$]|$)|{base}(?:\?\.)?\[\s*["'`]{prop}["'`]\s*\]"#)).unwrap();
        for found in uses.captures_iter(expression) {
            if let Some(name) = found.get(1).or_else(|| found.get(2)) {
                add(name.as_str());
            }
        }
    }
    let firefox = regex_lite::Regex::new(r"(?:^|[\s,])(?:(?:window|globalThis|self)\.)?([A-Za-z_$][\w$]*) is (?:undefined|null)").unwrap();
    if let Some(found) = firefox.captures(message) {
        add(&found[1]);
    }
    names
}

/// For an eval in browse's isolated world that failed on a missing global, a hint to retry with world "main"
/// without probing the page's main world.
fn main_world_hint(target: &Target, details: &JsError, expression: &str) -> Option<String> {
    let world = match target {
        Target::Element { handle } => handle.world,
        Target::Realm(realm) => realm.world,
    };
    if world != World::Isolated {
        return None;
    }
    let missing = missing_globals(details, expression);
    if missing.is_empty() {
        return None;
    }
    let names = missing.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    let (kind, pronoun) = if missing.len() == 1 { ("is a page global", "it") } else { ("are page globals", "them") };
    Some(format!(". If {names} {kind}, eval's default isolated world can't see {pronoun}; run it again with world: \"main\"."))
}

pub fn exception_text(details: &JsError, expression: &str) -> String {
    let mut message = details.message.clone();
    let description = details.stack.as_deref().unwrap_or("");
    let first_frame = description.lines().map(str::trim).find(|line| line.starts_with("at "));
    let position = match first_frame {
        Some(frame) => {
            let location = frame.trim_end_matches(')').rsplit(['(', ' ']).next().unwrap_or("");
            let mut parts = location.rsplitn(3, ':');
            let column = parts.next().and_then(|c| c.parse::<i64>().ok());
            let line = parts.next().and_then(|l| l.parse::<i64>().ok());
            let script = parts.next().unwrap_or("");
            (script == "<anonymous>").then_some(()).and(line.zip(column)).map(|(l, c)| (l - PREFIX_LINES, c))
        }
        None if details.url.as_deref().map(str::is_empty).unwrap_or(true) && details.line.unwrap_or(0) > 0 => {
            Some((details.line.unwrap_or(0) - PREFIX_LINES + 1, details.column.unwrap_or(0) + 1))
        }
        None => None,
    };
    let lines = expression.lines().count() as i64;
    if let Some((line, column)) = position
        && line >= 1 && line <= lines
    {
        message = format!("{message} (at line {line}:{column} of the eval code)");
    }
    message
}

/// Extra time after the caller's deadline for a driver-enforced execution timeout (such as CDP's
/// `Runtime.evaluate` `timeout`) to return [`DriverError::Terminated`] before falling back to [`stop`].
pub const TERMINATE_GRACE: Duration = Duration::from_millis(750);

#[derive(Debug, PartialEq)]
pub enum Stop {
    Idle,
    Stopped,
    Stuck,
}

pub fn is_terminated(error: &anyhow::Error) -> bool {
    error.chain().any(|e| matches!(e.downcast_ref::<DriverError>(), Some(DriverError::Terminated)))
}

pub fn timeout_error(stopped: Stop, timeout: Duration) -> anyhow::Error {
    match stopped {
        Stop::Stopped => anyhow!("eval timed out after {} ms; the script was still running, so browse stopped it", timeout.as_millis()),
        Stop::Idle => anyhow!("eval timed out after {} ms waiting for its result (the code may still finish in the page)", timeout.as_millis()),
        Stop::Stuck => anyhow!("eval timed out after {} ms and browse could not stop the script: the tab is not responding. Close or reload the tab", timeout.as_millis()),
    }
}

async fn answers(page: &Arc<TabPage>, frame_id: &str, within: Duration) -> bool {
    matches!(tokio::time::timeout(within, page.probe_responsive(frame_id)).await, Ok(true))
}

/// Resolves an `eval` whose outer deadline just elapsed while `inflight` is still pending. Keeps polling `inflight`
/// alongside a responsiveness probe so a busy loop terminated by V8 a few milliseconds after the outer deadline
/// reports [`Stop::Stopped`] (without needing `Runtime.terminateExecution`), while an idle tab waiting on an
/// unsettled promise reports [`Stop::Idle`] right away.
pub async fn stop_inflight<F>(
    page: &Arc<TabPage>,
    frame_id: &str,
    inflight: &mut F,
    dispatched: &AtomicBool,
    drain_only: &AtomicBool,
) -> Stop
where
    F: std::future::Future<Output = Result<Outcome>> + Unpin,
{
    drain_only.store(true, Ordering::SeqCst);
    if !dispatched.load(Ordering::SeqCst) {
        return stop(page, frame_id).await;
    }
    let grace = tokio::time::sleep(TERMINATE_GRACE);
    tokio::pin!(grace);
    let probe = page.probe_responsive(frame_id);
    tokio::pin!(probe);
    let mut probe_idle = false;
    tokio::select! {
        biased;
        res = &mut *inflight => {
            return if matches!(res, Err(ref error) if is_terminated(error)) {
                Stop::Stopped
            } else {
                Stop::Idle
            };
        }
        ok = &mut probe => {
            probe_idle = ok;
        }
        _ = &mut grace => {}
    }
    if probe_idle {
        // A termination reply queued just ahead of the probe can wake a tick later on a separate task.
        if let Ok(Err(error)) = tokio::time::timeout(Duration::from_millis(50), inflight).await
            && is_terminated(&error)
        {
            return Stop::Stopped;
        }
        return Stop::Idle;
    }
    stop(page, frame_id).await
}

pub async fn stop(page: &Arc<TabPage>, frame_id: &str) -> Stop {
    if answers(page, frame_id, Duration::from_millis(150)).await {
        return Stop::Idle;
    }
    for _ in 0..3 {
        if !page.interrupt(Some(frame_id)).await {
            return Stop::Stuck;
        }
        if answers(page, frame_id, Duration::from_millis(1_000)).await {
            return Stop::Stopped;
        }
    }
    Stop::Stuck
}

pub async fn element_target(page: &Arc<TabPage>, element: &Element, main_world: bool) -> Result<Target> {
    let handle = if main_world { page.adopt_main_world(element).await? } else { element.handle.clone() };
    Ok(Target::Element { handle })
}

pub async fn frame_target(_page: &Arc<TabPage>, frame: &str, main_world: bool) -> Result<Target> {
    let world = if main_world { World::Main } else { World::Isolated };
    Ok(Target::Realm(Realm { frame: FrameId::from(frame), world }))
}

pub fn lost_context(page: &TabPage, frame_id: &str, main_navigated: bool, frame_changed: bool) -> anyhow::Error {
    if main_navigated {
        let to = page.pending_navigation().unwrap_or_else(|| page.main_url());
        anyhow!("The page navigated to {to} while eval ran, so its result is lost (the code may have run partly). Run it again on the new page if needed.")
    } else if frame_changed && frame_id != page.main_frame() {
        match page.frame(frame_id) {
            Some(info) if !info.url.is_empty() => anyhow!(
                "The iframe navigated to {} while eval ran, so its result is lost (the code may have run partly). Run it again on the new frame if needed.",
                info.url
            ),
            Some(_) => anyhow!(
                "The iframe navigated while eval ran, so its result is lost (the code may have run partly). Run it again on the new frame if needed."
            ),
            None => anyhow!(
                "The iframe was removed or navigated away while eval ran, so its result is lost (the code may have run partly)."
            ),
        }
    } else if frame_id != page.main_frame() {
        anyhow!("The iframe's document changed while eval ran; run it again.")
    } else {
        anyhow!("The page's document changed while eval ran; run it again.")
    }
}

pub fn is_lost(error: &anyhow::Error) -> bool {
    is_stale(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializer_budget_matches_max_values() {
        assert!(SERIALIZE.contains(&format!("let budget = {MAX_VALUES}\n")));
    }

    #[test]
    fn eval_does_not_claim_user_activation() {
        let options = call_options();
        assert!(!options.user_activation, "eval must not set userGesture: it would fake navigator.userActivation");
        assert!(options.await_promise);
        assert_eq!(options.returns, Returns::Json);
    }

    #[test]
    fn missing_globals_come_from_the_error_and_the_code() {
        let error = |name: &str, message: &str| JsError { name: Some(name.into()), message: message.into(), ..Default::default() };
        let read = error("TypeError", "Cannot read properties of undefined (reading 'render')");
        assert_eq!(missing_globals(&error("ReferenceError", "turnstile is not defined"), "turnstile.render()"), ["turnstile"]);
        assert_eq!(missing_globals(&error("ReferenceError", "ReferenceError: turnstile is not defined"), "turnstile.render()"), ["turnstile"]);
        assert_eq!(missing_globals(&read, "window.turnstile.render('#box', {})"), ["turnstile"]);
        assert_eq!(missing_globals(&read, "grecaptcha?.render(); hcaptcha['render']()"), ["grecaptcha", "hcaptcha"]);
        assert!(missing_globals(&read, "document.body.renderer.render()").is_empty(), "only a global read straight from the window");
        assert!(missing_globals(&read, "window.render()").is_empty());
        assert_eq!(missing_globals(&error("TypeError", "can't access property \"render\", window.turnstile is undefined"), "window.turnstile.render()"), ["turnstile"]);
        assert!(missing_globals(&error("SyntaxError", "turnstile is not defined"), "x").is_empty());
        assert!(missing_globals(&error("ReferenceError", "Cannot access 'a' before initialization"), "a").is_empty());
    }

    #[tokio::test]
    async fn isolated_reference_error_never_probes_main_world() {
        use std::sync::atomic::AtomicUsize;

        use browse_core::{PageEvent, TabDriver};
        use tokio::sync::broadcast;

        struct ProbeCountingTab {
            events: broadcast::Sender<PageEvent>,
            present_in_main: bool,
            main_world_calls: AtomicUsize,
            isolated_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl browse_core::CaptureDriver for ProbeCountingTab {
            async fn console(&self) -> browse_core::DriverResult<browse_core::Subscription<browse_core::ConsoleEvent>> {
                Err(DriverError::Unsupported("console"))
            }
            async fn network(&self, _: browse_core::NetworkOptions) -> browse_core::DriverResult<browse_core::Subscription<browse_core::NetworkEvent>> {
                Err(DriverError::Unsupported("network"))
            }
            async fn body(&self, _: &browse_core::RequestId, _: browse_core::BodyKind) -> browse_core::DriverResult<Option<Vec<u8>>> {
                Ok(None)
            }
        }

        #[async_trait::async_trait]
        impl TabDriver for ProbeCountingTab {
            fn events(&self) -> broadcast::Receiver<PageEvent> {
                self.events.subscribe()
            }
            async fn frames(&self) -> browse_core::DriverResult<Vec<browse_core::Frame>> {
                Ok(vec![browse_core::Frame {
                    id: FrameId::from("top"),
                    parent: None,
                    url: "https://example.com/".into(),
                    name: String::new(),
                    document: browse_core::DocumentId(1),
                }])
            }
            async fn navigate(&self, _: &str, _: Option<&str>) -> browse_core::DriverResult<Option<browse_core::NavigationId>> {
                Err(DriverError::Unsupported("navigate"))
            }
            async fn reload(&self, _: bool) -> browse_core::DriverResult<()> {
                Err(DriverError::Unsupported("reload"))
            }
            async fn traverse_history(&self, _: i32) -> browse_core::DriverResult<bool> {
                Ok(false)
            }
            async fn evaluate(&self, realm: &Realm, _: &str, _: CallOptions) -> browse_core::Eval {
                if realm.world == World::Main {
                    self.main_world_calls.fetch_add(1, Ordering::SeqCst);
                }
                Err(DriverError::Unsupported("evaluate"))
            }
            async fn call(&self, on: &Receiver, _: &str, _: &[DriverArg], _: CallOptions) -> browse_core::Eval {
                let world = match on {
                    Receiver::Global(realm) => realm.world,
                    Receiver::Ref(handle) => handle.world,
                };
                if world == World::Main {
                    self.main_world_calls.fetch_add(1, Ordering::SeqCst);
                    return Ok(Ok(Evaluated::Json(Value::Bool(self.present_in_main))));
                }
                self.isolated_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Err(Box::new(JsError {
                    name: Some("ReferenceError".into()),
                    message: "ReferenceError: turnstile is not defined".into(),
                    ..Default::default()
                })))
            }
            async fn release(&self, _: Vec<RemoteRef>) {}
            async fn adopt(&self, _: &RemoteRef, world: World) -> browse_core::DriverResult<RemoteRef> {
                if world == World::Main {
                    self.main_world_calls.fetch_add(1, Ordering::SeqCst);
                }
                Err(DriverError::Unsupported("adopt"))
            }
            async fn frame_element(&self, _: &FrameId) -> browse_core::DriverResult<RemoteRef> {
                Err(DriverError::Unsupported("frame_element"))
            }
            async fn content_frame(&self, _: &RemoteRef) -> browse_core::DriverResult<Option<FrameId>> {
                Ok(None)
            }
            async fn set_files(&self, _: &RemoteRef, _: &[std::path::PathBuf]) -> browse_core::DriverResult<()> {
                Err(DriverError::Unsupported("set_files"))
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
            async fn drag(&self, _: (f64, f64), _: (f64, f64), _: &[browse_core::PointerStep], _: browse_core::Modifiers) -> browse_core::DragDelivery {
                browse_core::DragDelivery::Acked(browse_core::DragOutcome::NotDraggable)
            }
            async fn answer_dialog(&self, _: bool, _: Option<&str>) -> browse_core::DriverResult<()> {
                Err(DriverError::NoDialog)
            }
            async fn viewport(&self) -> browse_core::DriverResult<browse_core::Viewport> {
                Err(DriverError::Unsupported("viewport"))
            }
            async fn screenshot(&self, _: browse_core::Screenshot) -> browse_core::DriverResult<browse_core::Image> {
                Err(DriverError::Unsupported("screenshot"))
            }
            fn capture(&self) -> &dyn browse_core::CaptureDriver {
                self
            }
        }

        async fn run_once(present_in_main: bool) -> (String, usize, usize) {
            let tab = Arc::new(ProbeCountingTab {
                events: broadcast::channel(16).0,
                present_in_main,
                main_world_calls: AtomicUsize::new(0),
                isolated_calls: AtomicUsize::new(0),
            });
            let page = TabPage::attach(1, tab.clone()).await.unwrap();
            let target = Target::Realm(Realm { frame: FrameId::from("top"), world: World::Isolated });
            let prepared = prepare(&page, None, None, "turnstile.render()").await.unwrap();
            let drain_only = AtomicBool::new(false);
            let dispatched = AtomicBool::new(false);
            let run = Run { arg: None, callable: false, deadline: None, drain_only: &drain_only };
            let Err(error) = execute(&page, &target, prepared, run, |_| true, &dispatched).await else {
                panic!("expected ReferenceError");
            };
            (
                error.to_string(),
                tab.main_world_calls.load(Ordering::SeqCst),
                tab.isolated_calls.load(Ordering::SeqCst),
            )
        }

        let (present_err, present_main, present_iso) = run_once(true).await;
        let (absent_err, absent_main, absent_iso) = run_once(false).await;
        assert_eq!(present_main, 0, "isolated eval must not call into World::Main");
        assert_eq!(absent_main, 0, "isolated eval must not call into World::Main");
        assert_eq!(present_iso, 1);
        assert_eq!(absent_iso, 1);
        assert_eq!(present_err, absent_err);
        assert_eq!(
            present_err,
            "ReferenceError: turnstile is not defined. If `turnstile` is a page global, eval's default isolated world can't see it; run it again with world: \"main\"."
        );

        let main_target = Target::Realm(Realm { frame: FrameId::from("top"), world: World::Main });
        let ref_err = JsError {
            name: Some("ReferenceError".into()),
            message: "ReferenceError: turnstile is not defined".into(),
            ..Default::default()
        };
        assert_eq!(main_world_hint(&main_target, &ref_err, "turnstile.render()"), None);

        let iso_target = Target::Realm(Realm { frame: FrameId::from("top"), world: World::Isolated });
        let multi_err = JsError {
            name: Some("TypeError".into()),
            message: "Cannot read properties of undefined (reading 'render')".into(),
            ..Default::default()
        };
        assert_eq!(
            main_world_hint(&iso_target, &multi_err, "grecaptcha?.render(); hcaptcha['render']()").as_deref(),
            Some(". If `grecaptcha`, `hcaptcha` are page globals, eval's default isolated world can't see them; run it again with world: \"main\"."),
        );
    }

    #[tokio::test]
    async fn eval_stops_runaway_loop_without_terminate_execution_and_keeps_idle_promise_distinct() {
        use std::sync::atomic::AtomicUsize;

        use async_trait::async_trait;
        use browse_cdp::{Cdp, CdpError, CdpEvent, CdpTabDriver};
        use browse_core::{Content, ToolContext, ToolOutput, testing::SingleTabBrowser};
        use serde_json::json;
        use tokio::sync::{broadcast, watch};

        struct ClearBusy<'a>(&'a watch::Sender<bool>);
        impl Drop for ClearBusy<'_> {
            fn drop(&mut self) {
                self.0.send_replace(false);
            }
        }

        struct ExtensionCdp {
            events: broadcast::Sender<CdpEvent>,
            busy: watch::Sender<bool>,
            terminate_calls: AtomicUsize,
            syntax_evals: AtomicUsize,
        }

        #[async_trait]
        impl Cdp for ExtensionCdp {
            async fn send(&self, method: &str, params: Value, _: Option<&str>) -> std::result::Result<Value, CdpError> {
                match method {
                    "Page.getFrameTree" => Ok(json!({ "frameTree": { "frame": { "id": "main", "url": "https://example.com/", "loaderId": "l1" } } })),
                    "Page.createIsolatedWorld" => Ok(json!({ "executionContextId": 7 })),
                    "DOM.describeNode" => Ok(json!({ "node": { "backendNodeId": 99 } })),
                    "DOM.resolveNode" => Ok(json!({ "object": { "objectId": "-12345.9.1" } })),
                    "Runtime.terminateExecution" => {
                        self.terminate_calls.fetch_add(1, Ordering::SeqCst);
                        Err(CdpError::Protocol(
                            r#"{"code":-32000,"message":"Runtime.terminateExecution is not allowed for untrusted clients"}"#.into(),
                        ))
                    }
                    "Runtime.callFunctionOn" => {
                        let arg = params["arguments"][0]["value"].as_str().unwrap_or("");
                        if arg.contains("const x = 1") {
                            return Ok(json!({ "result": { "type": "undefined" } }));
                        }
                        Ok(json!({ "result": { "type": "boolean", "value": !arg.contains("while (true)") } }))
                    }
                    "Runtime.evaluate" => {
                        if params["returnByValue"] == false {
                            return Ok(json!({ "result": { "type": "object", "objectId": "helpers" } }));
                        }
                        let expr = params["expression"].as_str().unwrap_or("");
                        if expr == "document" {
                            return Ok(json!({ "result": { "type": "object", "objectId": "iso-doc" } }));
                        }
                        if expr == "navigator.platform" {
                            return Ok(json!({ "result": { "type": "string", "value": "Linux" } }));
                        }
                        if expr == "0" {
                            let mut rx = self.busy.subscribe();
                            let _ = rx.wait_for(|b| !*b).await;
                            return Ok(json!({ "result": { "type": "number", "value": 0 } }));
                        }
                        if expr.contains("while (true)") {
                            params["contextId"].as_i64().expect("Runtime.evaluate must pin contextId");
                            let ms = params["timeout"].as_u64().expect("Runtime.evaluate must carry timeout");
                            self.busy.send_replace(true);
                            let _clear = ClearBusy(&self.busy);
                            // Finish slightly after the outer Rust deadline to exercise the termination grace window.
                            tokio::time::sleep(Duration::from_millis(ms + 40)).await;
                            return Err(CdpError::Protocol(
                                r#"{"code":-32000,"message":"Execution was terminated"}"#.into(),
                            ));
                        }
                        if expr.contains("const x = 1") {
                            self.syntax_evals.fetch_add(1, Ordering::SeqCst);
                            let ms = params["timeout"].as_u64().expect("Runtime.evaluate must carry timeout");
                            self.busy.send_replace(true);
                            let _clear = ClearBusy(&self.busy);
                            // Return a compile SyntaxError during the grace window; execute must not retry it.
                            tokio::time::sleep(Duration::from_millis(ms + 40)).await;
                            return Ok(json!({
                                "result": { "type": "object", "subtype": "error", "className": "SyntaxError" },
                                "exceptionDetails": {
                                    "exceptionId": 1,
                                    "text": "Uncaught",
                                    "lineNumber": 0,
                                    "columnNumber": 0,
                                    "exception": {
                                        "type": "object",
                                        "subtype": "error",
                                        "className": "SyntaxError",
                                        "description": "SyntaxError: Unexpected token 'const'"
                                    }
                                }
                            }));
                        }
                        if expr.contains("new Promise(() => {})") {
                            return std::future::pending().await;
                        }
                        if expr.contains("1 + 1") {
                            return Ok(json!({ "result": { "type": "object", "value": { "value": 2 } } }));
                        }
                        Ok(json!({ "result": { "type": "undefined" } }))
                    }
                    _ => Ok(json!({})),
                }
            }
            fn events(&self) -> broadcast::Receiver<CdpEvent> {
                self.events.subscribe()
            }
        }

        fn text_of(output: &ToolOutput) -> String {
            output.content.iter().filter_map(|c| match c { Content::Text { text } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("\n")
        }

        let (busy, _rx) = watch::channel(false);
        let cdp = Arc::new(ExtensionCdp {
            events: broadcast::channel(16).0,
            busy,
            terminate_calls: AtomicUsize::new(0),
            syntax_evals: AtomicUsize::new(0),
        });
        let ctx = ToolContext { browser: Arc::new(SingleTabBrowser::new(CdpTabDriver::new(cdp.clone()))), file_roots: Vec::new() };
        let eval_tool = crate::tools().into_iter().find(|t| t.spec().name == "eval").unwrap();

        for world in ["isolated", "main"] {
            let out = eval_tool
                .call(ctx.clone(), json!({ "tab": 1, "expression": "while (true) {}", "timeout": 120, "world": world }))
                .await
                .unwrap();
            assert!(out.is_error, "{world}");
            assert_eq!(text_of(&out), "eval timed out after 120 ms; the script was still running, so browse stopped it", "{world}");

            let ok = eval_tool.call(ctx.clone(), json!({ "tab": 1, "expression": "1 + 1" })).await.unwrap();
            assert!(!ok.is_error, "{}", text_of(&ok));
            assert_eq!(text_of(&ok), "2");
        }
        assert_eq!(cdp.terminate_calls.load(Ordering::SeqCst), 0);

        let started = std::time::Instant::now();
        let pending = eval_tool
            .call(ctx.clone(), json!({ "tab": 1, "expression": "new Promise(() => {})", "timeout": 120 }))
            .await
            .unwrap();
        assert!(pending.is_error);
        assert_eq!(text_of(&pending), "eval timed out after 120 ms waiting for its result (the code may still finish in the page)");
        assert!(started.elapsed() < TERMINATE_GRACE, "idle promise should not wait the full grace window: {:?}", started.elapsed());

        let syntax = eval_tool
            .call(ctx, json!({ "tab": 1, "expression": "const x = 1; x", "timeout": 120 }))
            .await
            .unwrap();
        assert!(syntax.is_error);
        assert_eq!(text_of(&syntax), "eval timed out after 120 ms waiting for its result (the code may still finish in the page)");
        assert_eq!(cdp.syntax_evals.load(Ordering::SeqCst), 1, "grace polling must not dispatch a syntax-fallback retry");
    }

    #[tokio::test]
    async fn prepare_keeps_expression_mode_and_rewrites_statement_tail() {
        let run = |code: &'static str, table: Vec<(String, Option<bool>)>| async move {
            let map: std::collections::HashMap<String, Option<bool>> = table.into_iter().collect();
            prepare_with(code, |body| {
                let answer = *map.get(&body).unwrap_or_else(|| panic!("unexpected probe for {code:?}: {body:?}"));
                std::future::ready(Ok(answer))
            })
            .await
            .unwrap()
        };

        // Single-line expression forms (including named function/class expressions and sloppy-mode `let[0]`) stay in
        // expression mode without extra probes, whether compilation succeeds or is unavailable.
        for expr in ["function double(n) { return n * 2 }(21)", "class C { static x = 42 }[\"x\"]", "let[0]"] {
            for known in [Some(true), None] {
                let prep = run(expr, vec![(expression_body(expr), known)]).await;
                assert!(!prep.block, "{expr:?} (known={known:?})");
                assert_eq!(prep.known, known, "{expr:?}");
                assert_eq!(prep.body, expression_body(expr), "{expr:?}");
            }
        }

        // A declaration preceded by another statement fails as an expression and still rewrites its trailing
        // expression statement.
        let code = "let x = 0; function f() {}\n(1)";
        let head = "let x = 0; function f() {}\n";
        let expected = format!("\n{head}return ((1)\n)");
        let prep = run(
            code,
            vec![
                (expression_body(code), Some(false)),
                (statements_body(code), Some(true)),
                (expression_body("(1)"), Some(true)),
                (statements_body(head), Some(true)),
                (format!("\n{head}\n.x\n"), Some(false)),
                (expected.clone(), Some(true)),
            ],
        )
        .await;
        assert!(prep.block);
        assert_eq!(prep.body, expected);
    }
}
