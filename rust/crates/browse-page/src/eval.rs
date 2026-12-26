//! The eval tool's page side: wrapping the user's code so declarations stay local and results serialize like the
//! TypeScript implementation, plus the error, timeout and navigation handling around it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use browse_core::{Arg as DriverArg, CallOptions, Evaluated, FrameId, JsError, Realm, Receiver, RemoteRef, Returns, World};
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

const STATEMENT_KEYWORDS: &[&str] = &["return", "throw", "if", "else", "for", "while", "do", "switch", "try", "catch", "finally", "const", "let", "var", "function", "class", "async function", "import", "export", "break", "continue", "debugger", "case", "default", "}", "{"];

/// REPL-like statements: when the last statement is an expression, the body that returns its value. Split points
/// are the `;` and line breaks near the end; Chrome's parser confirms that the tail is a whole expression and the
/// head plus `return (tail)` is valid, so a split inside a string, comment or expression is never taken.
async fn last_expression_body(page: &Arc<TabPage>, context: &Option<String>, expected_generation: Option<u64>, code: &str) -> Result<Option<String>> {
    let mut candidates: Vec<usize> = code.char_indices().filter(|(_, c)| *c == ';' || *c == '\n').map(|(i, _)| i + 1).collect();
    candidates.reverse();
    for split in candidates.into_iter().take(30) {
        let (head, tail) = code.split_at(split);
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            continue;
        }
        let starts_with_keyword = STATEMENT_KEYWORDS.iter().any(|k| {
            trimmed.starts_with(k) && trimmed[k.len()..].chars().next().map(|c| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(true)
        });
        let head_word = head.trim_end().trim_end_matches(';').rsplit(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).next().unwrap_or("");
        if starts_with_keyword || matches!(head_word, "return" | "throw" | "else" | "do") {
            continue;
        }
        if compiles(page, context, expected_generation, &expression_body(tail)).await? != Some(true) {
            continue;
        }
        let body = format!("\n{head}return ({tail}\n)");
        if compiles(page, context, expected_generation, &body).await? == Some(true) {
            return Ok(Some(body));
        }
    }
    Ok(None)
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
    let expression = expression.trim().trim_end_matches(';').trim_end().to_string();
    let known = compiles(page, &compile, expected_generation, &expression_body(&expression)).await?;
    let block = known == Some(false);
    let body = if block {
        match last_expression_body(page, &compile, expected_generation, &expression).await? {
            Some(body) => body,
            None => statements_body(&expression),
        }
    } else {
        expression_body(&expression)
    };
    Ok(Prepared { expression, known, block, body })
}

/// Dispatches prepared user code to `target`, guarding every driver dispatch with `can_dispatch(page)` so user code
/// never runs in a replacement document. Sets `dispatched` right before invoking the driver.
pub async fn execute<F>(
    page: &Arc<TabPage>,
    target: &Target,
    prepared: Prepared,
    arg: Option<&Value>,
    callable: bool,
    mut can_dispatch: F,
    dispatched: &AtomicBool,
) -> Result<Outcome>
where
    F: FnMut(&TabPage) -> bool,
{
    let Prepared { expression, known, mut block, mut body } = prepared;
    let element = matches!(target, Target::Element { .. });
    let receiver = target.receiver();
    let args = target.args(arg);
    loop {
        if !can_dispatch(page) {
            return Err(anyhow::Error::new(StaleContext));
        }
        dispatched.store(true, Ordering::SeqCst);
        let outcome = page
            .call_driver(
                &receiver,
                &declaration(&body, callable, &expression),
                &args,
                call_options(),
            )
            .await?;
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
                let hint = main_world_hint(page, target, &details, &expression).await;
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

/// For an eval in browse's isolated world that failed on a missing global: which of those the page's own world has
/// (`name in globalThis`, which runs none of the page's code), as a hint to retry with world "main".
async fn main_world_hint(page: &Arc<TabPage>, target: &Target, details: &JsError, expression: &str) -> Option<String> {
    let world = match target {
        Target::Element { handle } => &handle.world,
        Target::Realm(realm) => &realm.world,
    };
    if !matches!(world, World::Isolated) {
        return None;
    }
    let receiver = Receiver::Global(Realm { frame: FrameId::from(target.frame_id()), world: World::Main });
    let mut found: Vec<String> = Vec::new();
    for name in missing_globals(details, expression) {
        let args = [DriverArg::Json(Value::String(name.clone()))];
        let probe = page.call_driver(&receiver, "function (name) { return name in globalThis }", &args, call_options());
        if let Ok(Ok(Ok(Evaluated::Json(Value::Bool(true))))) = tokio::time::timeout(Duration::from_secs(1), probe).await {
            found.push(name);
        }
    }
    let names = found.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    (!found.is_empty()).then(|| format!(". {names} {} in the page's own JavaScript, which eval's default isolated world can't see: run it again with world: \"main\"", if found.len() == 1 { "exists" } else { "exist" }))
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

#[derive(Debug, PartialEq)]
pub enum Stop {
    Idle,
    Stopped,
    Stuck,
}

async fn answers(page: &Arc<TabPage>, frame_id: &str, within: Duration) -> bool {
    matches!(tokio::time::timeout(within, page.probe_responsive(frame_id)).await, Ok(true))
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
}
