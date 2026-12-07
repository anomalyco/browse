//! The eval tool's page side: wrapping the user's code so declarations stay local and results serialize like the
//! TypeScript implementation, plus the error, timeout and navigation handling around it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use browse_core::{Arg as DriverArg, CallOptions, Evaluated, FrameId, JsError, Realm, Receiver, RemoteRef, Returns, World};
use serde_json::Value;

use crate::page::{Element, TabPage, is_stale};
use crate::scripts;

/// Lines of the wrapper before the user's code, to map exception positions back to it.
const PREFIX_LINES: i64 = 3;

/// A function declaration `async function (__element, __argJson)` running `body` (an async function body built
/// from the user's code) inside its own function, so declarations never leak into the page's global scope. `this`
/// is the global object, as for top-level code. The result goes through js/eval_result.js, which returns `{ value }`,
/// `{ undefined: true }`, `{ function: true }` (a function result it may not call) or `{ notFunction: true }` (a
/// ref/selector/arg was given but the code isn't a function): `__helpers.evalResult` when `on_helpers` (browse's
/// helpers object in the isolated world is the third argument, so the call doesn't ship it), otherwise the function
/// inlined after the code. Without a ref/selector/arg, a function whose source is the whole `source` (the code
/// is a function literal, like `() => document.title`) is called with no arguments; any other function
/// (`window.close`, a page's own function) is never called.
pub fn declaration(body: &str, callable: bool, source: &str, on_helpers: bool) -> String {
    let source = serde_json::to_string(source.trim()).unwrap_or_else(|_| "null".into());
    let (helpers, result) = if on_helpers { (", __helpers", "__helpers.evalResult".to_string()) } else { ("", format!("({})", scripts::eval_result())) };
    format!(
        "async function (__element, __argJson{helpers}) {{\nconst __arg = __argJson === undefined ? undefined : JSON.parse(__argJson);\nconst __value = await (async function () {{ {body} }}).call(globalThis);\nreturn {result}(__value, __element, __arg, {callable}, {source});\n}}"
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
/// that blocks it).
async fn compiles(page: &Arc<TabPage>, frame: &Option<String>, body: &str) -> Option<bool> {
    let frame = frame.as_ref()?;
    page.call_value(frame, "parses", vec![crate::page::v(body)], false).await.ok()?.as_bool()
}

const STATEMENT_KEYWORDS: &[&str] = &["return", "throw", "if", "else", "for", "while", "do", "switch", "try", "catch", "finally", "const", "let", "var", "function", "class", "async function", "import", "export", "break", "continue", "debugger", "case", "default", "}", "{"];

/// REPL-like statements: when the last statement is an expression, the body that returns its value. Split points
/// are the `;` and line breaks near the end; Chrome's parser confirms that the tail is a whole expression and the
/// head plus `return (tail)` is valid, so a split inside a string, comment or expression is never taken.
async fn last_expression_body(page: &Arc<TabPage>, context: &Option<String>, code: &str) -> Option<String> {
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
        match compiles(page, context, &expression_body(tail)).await {
            Some(true) => {}
            Some(false) => continue,
            // A policy blocks compiling: no split can be checked.
            None => return None,
        }
        let body = format!("\n{head}return ({tail}\n)");
        if compiles(page, context, &body).await == Some(true) {
            return Some(body);
        }
    }
    None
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

    /// The frame's helpers object when the code runs in browse's isolated world, so the call can use its
    /// `evalResult`. None in the main world, or when the helpers can't be set up or belong to another document.
    async fn helpers(&self, page: &Arc<TabPage>) -> Option<RemoteRef> {
        let (world, document) = match self {
            Target::Element { handle } => (handle.world, Some(handle.document)),
            Target::Realm(realm) => (realm.world, None),
        };
        if world != World::Isolated {
            return None;
        }
        let helpers = page.helpers(self.frame_id()).await.ok()?;
        document.is_none_or(|document| document == helpers.document).then_some(helpers)
    }

    fn receiver(&self) -> Receiver {
        match self {
            Target::Element { handle } => Receiver::Ref(handle.clone()),
            Target::Realm(realm) => Receiver::Global(realm.clone()),
        }
    }

    fn args(&self, arg: Option<&Value>, helpers: Option<&RemoteRef>) -> Vec<DriverArg> {
        let second = match arg {
            Some(a) => DriverArg::Json(Value::String(a.to_string())),
            None => DriverArg::Undefined,
        };
        let first = match self {
            Target::Element { handle } => DriverArg::Ref(handle.clone()),
            Target::Realm(_) => DriverArg::Undefined,
        };
        let mut args = vec![first, second];
        args.extend(helpers.map(|helpers| DriverArg::Ref(helpers.clone())));
        args
    }
}

pub enum Outcome {
    Value(Value),
    Undefined { block: bool },
}

/// Options for an ordinary eval call. Reading the page must not claim a user gesture: `userGesture: true` makes
/// `navigator.userActivation.isActive` / `hasBeenActive` true before the user has clicked or typed anything.
pub(crate) fn call_options() -> CallOptions {
    CallOptions { returns: Returns::Json, await_promise: true, user_activation: false }
}

pub async fn run(page: &Arc<TabPage>, target: &Target, compile: Option<String>, expression: &str, arg: Option<&Value>, callable: bool) -> Result<Outcome> {
    let expression = expression.trim().trim_end_matches(';').trim_end();
    // Run the code as an expression first; Chrome's parser decides, in the same call, whether it is one.
    let mut block = false;
    let mut body = expression_body(expression);
    let element = matches!(target, Target::Element { .. });
    let helpers = target.helpers(page).await;
    let receiver = target.receiver();
    let args = target.args(arg, helpers.as_ref());
    loop {
        let outcome = match page.call_driver(&receiver, &declaration(&body, callable, expression, helpers.is_some()), &args, call_options()).await {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some(helpers) = &helpers
                    && is_stale(&error)
                {
                    page.forget_world(target.frame_id(), helpers.document);
                }
                return Err(error);
            }
        };
        let value = match outcome {
            Err(details) => {
                // The expression form didn't compile, so nothing ran: run the code as statements. A SyntaxError
                // without frames can also be thrown at run time (response.json(), Error.stackTraceLimit = 0), so
                // confirm the expression form really doesn't compile before running anything again.
                if details.is_compile_syntax_error && !block && compiles(page, &compile, &expression_body(expression)).await != Some(true) {
                    block = true;
                    body = match last_expression_body(page, &compile, expression).await {
                        Some(body) => body,
                        None => statements_body(expression),
                    };
                    continue;
                }
                if element && details.name.as_deref() == Some("ReferenceError") {
                    bail!(
                        "{}. With ref or selector, expression must be a function called with the element, e.g. \"(el) => el.textContent\" or \"(el, arg) => …\"",
                        exception_text(&details, expression)
                    );
                }
                bail!("{}", exception_text(&details, expression));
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
        if value["undefined"] == true {
            return Ok(Outcome::Undefined { block: block && !body.contains("return (") });
        }
        return Ok(Outcome::Value(value.get("value").cloned().unwrap_or(Value::Null)));
    }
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

pub fn lost_context(page: &TabPage, navigated: bool) -> anyhow::Error {
    if navigated {
        let to = page.pending_navigation().unwrap_or_else(|| page.main_url());
        anyhow!("The page navigated to {to} while eval ran, so its result is lost (the code may have run partly). Run it again on the new page if needed.")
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
    fn eval_does_not_claim_user_activation() {
        let options = call_options();
        assert!(!options.user_activation, "eval must not set userGesture: it would fake navigator.userActivation");
        assert!(options.await_promise);
        assert_eq!(options.returns, Returns::Json);
    }
}
