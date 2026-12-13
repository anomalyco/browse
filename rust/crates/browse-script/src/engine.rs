//! The JavaScript engine side of an execute: compiles and runs user code in pure-Rust `psychoscript` with a cached
//! copy-on-write `prelude.js` boot image, enforcing CPU-slice, memory and syntax limits and formatting diagnostics.

use std::sync::LazyLock;
use std::time::Duration;

use oxc_allocator::Allocator;
use oxc_ast::ast::{CallExpression, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType};
use psychoscript::{
    CompileOptions, Compiled, Diagnostic, DiagnosticKind, HostValue, Limits, ProgramOptions, Runtime,
    Translate, TranslateFunctions,
};
use serde_json::{Value, json};

const PRELUDE: &str = include_str!("prelude.js");
/// How long synchronous JavaScript may run before the host gets control back (TS's CPU slice).
pub const CPU_SLICE: Duration = Duration::from_secs(2);
const MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// The globals the code gets, in the order of the wrapper's parameters (the prelude returns them in this order).
pub const GLOBALS: &[&str] = &[
    "console",
    "browser",
    "context",
    "page",
    "state",
    "browse",
    "files",
    "snapshot",
    "ariaSnapshot",
    "ref",
    "handoff",
    "demonstrate",
    "screenshotWithLabels",
    "screenshotDiff",
    "network",
    "pageConsole",
    "webmcp",
    "fillInput",
    "fillInputs",
];

/// Base runtime holding limits, translation policy and the precompiled `browse-prelude.js` boot module.
/// Cloned per run so the initialized `BootImage` stays shared copy-on-write across executes.
static BASE_RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    let rt = Runtime::make()
        .limits(Limits {
            slice_ms: Some(CPU_SLICE.as_millis() as u64),
            max_heap_bytes: Some(MEMORY_LIMIT),
            max_source_bytes: Some(MAX_SOURCE_BYTES),
            max_value_depth: Some(psychoscript::MAX_VALUE_DEPTH_LIMIT),
            ..Default::default()
        })
        .translate(Translate {
            functions: TranslateFunctions::Drop,
            ..Default::default()
        });
    let prelude = rt
        .compile_module(PRELUDE, "browse-prelude.js")
        .expect("browse-prelude.js must compile");
    rt.boot_modules([prelude])
});

pub struct Job {
    pub code: String,
    pub state: String,
    pub tools: Vec<String>,
    /// The tab `page` stands for, when the call named one.
    pub tab: Option<i64>,
    pub timeout_ms: u64,
}

#[derive(Debug)]
pub struct Finished {
    /// What the prelude reported: `{ ok, value?, text, images, warnings, error?, stack? }`, or None when the engine
    /// stopped the run itself (`stopped` says why).
    pub report: Option<Value>,
    pub stopped: Option<String>,
    /// The `state` object as JSON, to keep for the next call.
    pub state: Option<String>,
}

/// Builds a per-run runtime sharing the cached prelude boot image, with the run's host globals and user-code line range.
pub fn runtime_for<F>(host_global: F, program_lines: (u32, u32)) -> Runtime
where
    F: Fn() -> HostValue + Send + Sync + 'static,
{
    BASE_RUNTIME
        .clone()
        .program_lines(program_lines.0, program_lines.1)
        .globals(move |_run| [("__browseHost", host_global())])
}

/// Compiles user code as a single auto-returned expression first, falling back to a statement body.
/// Returns `(compiled, (first_user_line, last_user_line))` in raw 1-based wrapper lines.
pub fn compile(code: &str) -> Result<(Compiled, (u32, u32)), Diagnostic> {
    let rt = &*BASE_RUNTIME;
    let params = GLOBALS.join(", ");
    let trimmed = code.trim_end().trim_end_matches(';');
    let expr_prefix = format!(
        "return await ((__p, __h, __c, __s) => {{\n\
         const __b = __p(__h, __c, __s); const {{ globalThis, setTimeout, setInterval, clearTimeout, clearInterval, queueMicrotask, fetch, require, structuredClone }} = __b;\n\
         return __b.start((() => {{ const __browsePrelude = undefined, __browseHost = undefined, __browseConfig = undefined, __browseState = undefined; return async function ({params}) {{\n\
         \"use strict\"; return await (\n"
    );
    let expr_offset = expr_prefix.matches('\n').count() as u32;
    let expr_source = format!(
        "{expr_prefix}{trimmed}\n)\n}}; }})());\n}})(__browsePrelude, __browseHost, __browseConfig, __browseState);"
    );
    if let Ok(compiled) = rt.compile_with(&expr_source, &CompileOptions::new().line_offset(expr_offset)) {
        let user_lines = trimmed.matches('\n').count() as u32 + 1;
        return Ok((compiled, (expr_offset + 1, expr_offset + user_lines)));
    }

    let stmt_prefix = format!(
        "return await ((__p, __h, __c, __s) => {{\n\
         const __b = __p(__h, __c, __s); const {{ globalThis, setTimeout, setInterval, clearTimeout, clearInterval, queueMicrotask, fetch, require, structuredClone }} = __b;\n\
         return __b.start((() => {{ const __browsePrelude = undefined, __browseHost = undefined, __browseConfig = undefined, __browseState = undefined; return async function ({params}) {{\n\
         \"use strict\";\n"
    );
    let stmt_offset = stmt_prefix.matches('\n').count() as u32;
    let stmt_source = format!(
        "{stmt_prefix}{code}\n}}; }})());\n}})(__browsePrelude, __browseHost, __browseConfig, __browseState);"
    );
    let compiled = rt.compile_with(&stmt_source, &CompileOptions::new().line_offset(stmt_offset))?;
    let user_lines = code.matches('\n').count() as u32 + 1;
    Ok((compiled, (stmt_offset + 1, stmt_offset + user_lines)))
}

pub fn program_options(job: &Job) -> ProgramOptions {
    let config = json!({
        "tools": job.tools,
        "tab": job.tab,
        "timeoutMs": job.timeout_ms,
        "globals": GLOBALS,
    });
    ProgramOptions::new().bindings([
        ("__browseConfig", config.to_string()),
        ("__browseState", job.state.clone()),
    ])
}

fn synthetic_error_report(diag: &Diagnostic, tab: Option<i64>) -> Value {
    let mut report = json!({
        "ok": false,
        "error": format_compile_error(diag),
        "images": [],
        "warnings": [],
        "tabs": tab.into_iter().collect::<Vec<_>>(),
    });
    if let Some(tab) = tab {
        report["tab"] = json!(tab);
    }
    report
}

/// Converts a compile error diagnostic into a failed prelude report (keeping `state` and `tab` intact).
pub fn compile_error_finished(diag: &Diagnostic, state: String, tab: Option<i64>) -> Finished {
    Finished {
        report: Some(synthetic_error_report(diag, tab)),
        stopped: None,
        state: Some(state),
    }
}

/// Maps a fatal psychoscript diagnostic into `Finished` (stopped vs syntax/unsupported report).
pub fn fatal_finished(diag: &Diagnostic, fallback_state: Option<String>, tab: Option<i64>) -> Finished {
    match diag.kind {
        DiagnosticKind::SliceExceeded => Finished {
            report: None,
            stopped: Some(format!(
                "Synchronous JavaScript ran for more than {} seconds without awaiting anything, so execute stopped it. Break long loops up with `await` (each browse call awaits), or do heavy work in the page with page.evaluate().",
                CPU_SLICE.as_secs()
            )),
            state: fallback_state,
        },
        DiagnosticKind::MemoryLimitExceeded
        | DiagnosticKind::ObjectLimitExceeded
        | DiagnosticKind::StringLimitExceeded => Finished {
            report: None,
            stopped: Some(
                "out of memory: execute code has 64 MB; keep large data in the page or write it to a file".into(),
            ),
            state: fallback_state,
        },
        DiagnosticKind::ParseError | DiagnosticKind::UnsupportedSyntax => Finished {
            report: Some(synthetic_error_report(diag, tab)),
            stopped: None,
            state: fallback_state,
        },
        DiagnosticKind::ExecutionFailure
            if diag.message_lossy().contains("promise that can never settle") =>
        {
            Finished {
                report: None,
                stopped: Some(
                    "The code is waiting on a promise that nothing will ever settle (no browse call or timer is pending), so execute ended it.".into(),
                ),
                state: fallback_state,
            }
        }
        _ => Finished {
            report: None,
            stopped: Some(diag.message_lossy()),
            state: fallback_state,
        },
    }
}

/// Converts a psychoscript `Outcome.warnings` entry into browse's unhandled-rejection warning wording.
pub fn format_warning(diag: &Diagnostic) -> String {
    let raw = diag.message_lossy();
    let first = raw.lines().next().unwrap_or_default();
    if let Some(rest) = first.strip_prefix("Unhandled rejection from an un-awaited promise: ") {
        let reason = rest.strip_prefix("Error: ").unwrap_or(rest);
        return format!("Unhandled promise rejection: {reason} (await or catch every promise)");
    }
    first.to_string()
}

/// Formats a compile/parse diagnostic concisely as `SyntaxError: ...` with `execute.js:L:C`.
fn format_compile_error(diag: &Diagnostic) -> String {
    let raw = diag.message_lossy();
    let first = raw
        .lines()
        .next()
        .unwrap_or("SyntaxError")
        .trim_end_matches(". Code must be plain JavaScript written as a program body.")
        .trim_end_matches(" Code must be plain JavaScript written as a program body.");
    let head = if first.starts_with("SyntaxError:") {
        first.to_string()
    } else {
        format!("SyntaxError: {first}")
    };
    match diag.location {
        Some((line, col)) => format!("{head}\n    at execute.js:{line}:{col}"),
        None => head,
    }
}

/// Enriches psychoscript's generic `TypeError: The called value is not a function.` with the exact callee
/// expression from `code` at the first `execute.js:<line>:<col>` stack frame (e.g. `(await files.read('a.txt')).trim`
/// or `f()[0]`). Simple identifiers and member chains are already named by psychoscript's compiler.
pub fn enrich_report_error(report: &mut Value, code: &str) {
    let Some(error) = report.get("error").and_then(Value::as_str) else { return };
    const GENERIC: &str = "TypeError: The called value is not a function.";
    let Some(rest) = error.strip_prefix(GENERIC) else { return };
    let Some((line, col)) = first_execute_frame(rest) else { return };
    let Some(callee) = extract_callee_at(code, line, col) else { return };
    let enriched = format!("TypeError: {callee} is not a function.{rest}");
    if let Some(map) = report.as_object_mut() {
        map.insert("error".into(), Value::String(enriched));
    }
}

fn first_execute_frame(stack: &str) -> Option<(u32, u32)> {
    let marker = "execute.js:";
    let idx = stack.find(marker)?;
    let tail = &stack[idx + marker.len()..];
    let mut parts = tail.split(|c: char| !c.is_ascii_digit());
    let line: u32 = parts.next()?.parse().ok()?;
    let col: u32 = parts.next()?.parse().ok()?;
    Some((line, col))
}

fn byte_offset_for_utf16_pos(code: &str, line: u32, col: u32) -> Option<usize> {
    if line == 0 || col == 0 {
        return None;
    }
    let mut line_start = 0usize;
    for _ in 1..line {
        let nl = code[line_start..].find('\n')?;
        line_start += nl + 1;
    }
    let line_slice = match code[line_start..].find('\n') {
        Some(nl) => &code[line_start..line_start + nl],
        None => &code[line_start..],
    };
    let mut utf16 = 1u32;
    for (idx, ch) in line_slice.char_indices() {
        if utf16 >= col {
            return Some(line_start + idx);
        }
        utf16 += ch.len_utf16() as u32;
    }
    None
}

/// Mirrors psychoscript's `compiler::callee_name`: returns true when the compiler already names `e` natively
/// (identifiers, member chains with plain or string-literal keys, and calls of those).
fn is_natively_named_callee(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Identifier(_) => true,
        Expression::CallExpression(c) => is_natively_named_callee(&c.callee),
        Expression::StaticMemberExpression(m) => is_natively_named_callee(&m.object),
        Expression::ComputedMemberExpression(m) => {
            matches!(&m.expression, Expression::StringLiteral(_)) && is_natively_named_callee(&m.object)
        }
        _ => false,
    }
}

/// Extracts the exact failing callee expression at `(line, col)` using `oxc_parser`'s AST so chained calls followed by
/// computed members (e.g. `f()[0]()`) blame `f()[0]` rather than `f`.
fn extract_callee_at(code: &str, line: u32, col: u32) -> Option<String> {
    let trimmed = code.trim_end().trim_end_matches(';');
    let expr_prefix = "(async function () {\nreturn await (\n";
    let expr_wrapped = format!("{expr_prefix}{trimmed}\n)\n}})");
    if let Some(found) = extract_callee_from_wrapped(&expr_wrapped, expr_prefix.len(), trimmed, line, col) {
        return Some(found);
    }

    let stmt_prefix = "(async function () {\n";
    let stmt_wrapped = format!("{stmt_prefix}{code}\n}})");
    extract_callee_from_wrapped(&stmt_wrapped, stmt_prefix.len(), code, line, col)
}

fn extract_callee_from_wrapped(
    wrapped: &str,
    prefix_len: usize,
    user_code: &str,
    line: u32,
    col: u32,
) -> Option<String> {
    let user_offset = byte_offset_for_utf16_pos(user_code, line, col)?;
    let target_start = (prefix_len + user_offset) as u32;

    let allocator = Allocator::default();
    let options = ParseOptions {
        allow_return_outside_function: true,
        preserve_parens: true,
        ..ParseOptions::default()
    };
    let parsed = Parser::new(&allocator, wrapped, SourceType::mjs())
        .with_options(options)
        .parse();
    if !parsed.diagnostics.is_empty() {
        return None;
    }

    struct CalleeFinder<'s> {
        source: &'s str,
        target_start: u32,
        matches: Vec<String>,
    }

    impl<'a> Visit<'a> for CalleeFinder<'_> {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            let inner = call.callee.without_parentheses();
            let matches_start =
                inner.span().start == self.target_start || call.callee.span().start == self.target_start;
            let always_callable =
                matches!(inner, Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_));
            if matches_start && !always_callable && !is_natively_named_callee(inner) {
                let span = call.callee.span();
                if let Some(raw) = self.source.get(span.start as usize..span.end as usize) {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        self.matches.push(trimmed.to_string());
                    }
                }
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut finder = CalleeFinder { source: wrapped, target_start, matches: Vec::new() };
    finder.visit_program(&parsed.program);
    if finder.matches.len() != 1 {
        return None;
    }
    let collapsed: String = finder.matches[0].split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.len() > 80 {
        return None;
    }
    Some(collapsed)
}
