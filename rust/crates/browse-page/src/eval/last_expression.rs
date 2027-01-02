//! REPL-like rewriting of an eval statement list whose final statement is an expression.

use anyhow::Result;

use super::{expression_body, statements_body};

/// Keywords that can never start an `ExpressionStatement` in an `AsyncFunction` body. `let` (only `let [` is excluded;
/// `let + 2` is valid in sloppy mode) and `import` (dynamic `import()` is an expression) are intentionally omitted.
const STATEMENT_KEYWORDS: &[&str] = &[
    "return", "throw", "if", "else", "for", "while", "do", "with", "switch", "try", "catch", "finally",
    "const", "var", "function", "class", "export", "break", "continue", "debugger", "case", "default",
];

/// Reserved words that can start an expression (after [STATEMENT_KEYWORDS] are excluded) and therefore cannot be a
/// `BindingIdentifier` after a bare `let` on the previous line.
const NON_BINDING_EXPR_KEYWORDS: &[&str] = &["this", "null", "true", "false", "new", "typeof", "void", "delete", "super", "import"];

const MAX_SPLIT_PROBES: usize = 30;

fn is_js_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\x0B' | '\x0C' | ' ' | '\u{00A0}' | '\u{FEFF}'
            | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// Whether `c` can continue a JS identifier (including `\` for Unicode escapes). Outside literals and comments,
/// ECMAScript has no non-ASCII punctuators, so every non-ASCII char other than whitespace and line terminators counts.
fn is_ident_continue(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '\\')
    } else {
        !is_js_whitespace(c) && !is_js_line_terminator(c)
    }
}

fn starts_with_word(s: &str, word: &str) -> bool {
    s.strip_prefix(word).is_some_and(|rest| rest.chars().next().is_none_or(|c| !is_ident_continue(c)))
}

/// Result of skipping trivia without crossing a line terminator outside `/* ... */`: `Ok(tok)` is the first non-trivia
/// byte (or unclosed `/*`); `Err(line_end)` is the byte after the line terminator reached, or `code.len()` at EOF.
type ScanEnd = std::result::Result<usize, usize>;
type BlockMemo = [Option<ScanEnd>; 2];

/// Right-to-left trivia index keeping `last_expression_body_with` O(n log n) even on runs of `//;\n` or repeated `/*\n`
/// inside a block comment: line comments and bare line terminators stop immediately at the already-visited line-end
/// candidate, and `*/` jumps are binary-searched and memoized.
struct TriviaIndex<'a> {
    code: &'a str,
    lines: Vec<usize>,
    line_tokens: Vec<usize>,
    blocks: Option<(Vec<usize>, Vec<BlockMemo>)>,
}

impl<'a> TriviaIndex<'a> {
    fn new(code: &'a str, lines: Vec<usize>) -> Self {
        let line_tokens = vec![code.len(); lines.len()];
        Self { code, lines, line_tokens, blocks: None }
    }

    fn next_line(&self, pos: usize) -> usize {
        self.lines.get(self.lines.partition_point(|&l| l <= pos)).copied().unwrap_or(self.code.len())
    }

    fn scan(&mut self, mut pos: usize, mut at_line_start: bool) -> ScanEnd {
        let mut visited: Vec<(usize, usize)> = Vec::new();
        let res = loop {
            let s = &self.code[pos..];
            let Some(c) = s.chars().next() else { break Err(self.code.len()) };
            if is_js_whitespace(c) {
                pos += c.len_utf8();
                continue;
            }
            if is_js_line_terminator(c) {
                break Err(pos + c.len_utf8());
            }
            if s.starts_with("//") || s.starts_with("<!--") || (at_line_start && s.starts_with("-->")) {
                break Err(self.next_line(pos));
            }
            if s.starts_with("/*") {
                let next_lt = self.next_line(pos + 2);
                let (ends, memo) = self.blocks.get_or_insert_with(|| {
                    let ends: Vec<usize> = self.code.match_indices("*/").map(|(i, _)| i).collect();
                    let memo = vec![[None; 2]; ends.len()];
                    (ends, memo)
                });
                let idx = ends.partition_point(|&e| e < pos + 2);
                let Some(&end) = ends.get(idx) else { break Ok(pos) };
                at_line_start |= next_lt <= end;
                let slot = usize::from(at_line_start);
                if let Some(cached) = memo[idx][slot] {
                    break cached;
                }
                visited.push((idx, slot));
                pos = end + 2;
                continue;
            }
            break Ok(pos);
        };
        if !visited.is_empty()
            && let Some((_, memo)) = &mut self.blocks
        {
            for (idx, slot) in visited {
                memo[idx][slot] = Some(res);
            }
        }
        res
    }

    fn resolve(&self, end: ScanEnd) -> usize {
        match end {
            Ok(tok) => tok,
            Err(lt) if lt == self.code.len() => lt,
            Err(lt) => self.lines.binary_search(&lt).map_or(self.code.len(), |i| self.line_tokens[i]),
        }
    }

    /// Whether `code[tok..]` cannot start an `ExpressionStatement` (including ECMA-262 lookahead exclusions `{`,
    /// `function`, `async [no LineTerminator] function`, `class`, and `let [`).
    fn is_statement_prefix(&mut self, tok: usize, skipped: &mut std::collections::HashSet<usize>) -> bool {
        let s = &self.code[tok..];
        if s.starts_with(['{', '}', ';']) || STATEMENT_KEYWORDS.iter().any(|k| starts_with_word(s, k)) {
            return true;
        }
        let is_async = starts_with_word(s, "async");
        let is_let = !is_async && starts_with_word(s, "let");
        if !is_async && !is_let {
            return false;
        }
        if skipped.contains(&tok) {
            return true;
        }
        let excluded = if is_async {
            let after = tok + "async".len();
            let next_lt = self.next_line(after);
            matches!(self.scan(after, false), Ok(p) if p < next_lt && starts_with_word(&self.code[p..], "function"))
        } else {
            let end = self.scan(tok + "let".len(), false);
            self.code[self.resolve(end)..].starts_with('[')
        };
        if excluded {
            skipped.insert(tok);
        }
        excluded
    }
}

/// Conservative check for whether a valid `head` may end with the token `let` (ignoring trailing trivia). `let` in a
/// `LexicalDeclaration` cannot contain Unicode escapes, and any trailing comment leaves a marker on the last non-blank
/// line.
fn may_end_with_let(head: &str) -> bool {
    if !head.contains("let") {
        return false;
    }
    let trimmed = head.trim_end_matches(|c| is_js_whitespace(c) || is_js_line_terminator(c));
    let last_line = match trimmed.char_indices().rfind(|(_, c)| is_js_line_terminator(*c)) {
        Some((i, c)) => &trimmed[i + c.len_utf8()..],
        None => trimmed,
    };
    if last_line.contains("//") || last_line.contains("*/") || last_line.contains("<!--") || last_line.contains("-->") {
        return true;
    }
    last_line
        .strip_suffix("let")
        .is_some_and(|prefix| prefix.chars().next_back().is_none_or(|c| !is_ident_continue(c)))
}

/// For a split after a line terminator, the suffix to append on a new line after `head` to test whether `stripped`
/// continues `head`'s final statement instead of starting a new `ExpressionStatement`. None of these suffixes can
/// begin a statement on their own, so `head` + newline + suffix parses iff `head` stays open to that continuation:
/// - `== 0`: binary `+` (not `++`), `-` (not `--`), and `/` (including `/=`)
/// - `.x`: `LeftHandSideExpression` continuations `(`, `[` (also `let\n[...`), and `` ` `` (unlike `== 0`, this still
///   splits after postfix `a++`/`a--`, where `(`, `[`, and `` ` `` cannot attach)
/// - `{} = 0`: sloppy-mode `let` followed across a line break by a `BindingIdentifier` (`let\nx = 1` is a
///   `LexicalDeclaration`, since `let` has no `[no LineTerminator here]` restriction)
fn continuation_probe(head: &str, stripped: &str) -> Option<&'static str> {
    if (stripped.starts_with('+') && !stripped.starts_with("++"))
        || (stripped.starts_with('-') && !stripped.starts_with("--"))
        || stripped.starts_with('/')
    {
        return Some("== 0");
    }
    if stripped.starts_with(['(', '[', '`']) {
        return Some(".x");
    }
    let can_start_binding = stripped.chars().next().is_some_and(|c| !c.is_ascii_digit() && is_ident_continue(c))
        && !NON_BINDING_EXPR_KEYWORDS.iter().any(|k| starts_with_word(stripped, k));
    if can_start_binding && may_end_with_let(head) {
        return Some("{} = 0");
    }
    None
}

/// REPL-like statements: when the last statement is an expression, the body that returns its value. Split points are
/// `;` and ECMAScript line terminators near the end; the browser's parser confirms that the original code is valid,
/// the tail is a whole expression, the head is a complete statement list on its own (so brace-less loop/branch/label
/// bodies are never wrapped in `return`), a line-break tail does not continue the head's final statement, and the
/// rewritten body parses. Returns `None` whenever `compiles` is uncertain (`None`).
pub(super) async fn last_expression_body_with<F, Fut>(code: &str, mut compiles: F) -> Result<Option<String>>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Option<bool>>>,
{
    let mut candidates = Vec::new();
    let mut lines = Vec::new();
    for (i, c) in code.char_indices() {
        if c == ';' {
            candidates.push((i + 1, None));
        } else if is_js_line_terminator(c) {
            let end = i + c.len_utf8();
            candidates.push((end, Some(lines.len())));
            lines.push(end);
        }
    }

    let mut trivia = TriviaIndex::new(code, lines);
    let mut skipped_prefixes = std::collections::HashSet::new();
    let mut code_checked = false;
    let mut probed = 0;
    for (split, line_idx) in candidates.into_iter().rev() {
        if probed >= MAX_SPLIT_PROBES {
            break;
        }
        let after_line_terminator = line_idx.is_some();
        let scanned = trivia.scan(split, after_line_terminator);
        if let Some(i) = line_idx {
            trivia.line_tokens[i] = trivia.resolve(scanned);
        }
        // `Err(_)` means EOF or a line terminator whose candidate split was already visited right-to-left.
        let Ok(tok) = scanned else { continue };
        if trivia.is_statement_prefix(tok, &mut skipped_prefixes) {
            continue;
        }
        let (head, tail) = code.split_at(split);
        let stripped = &code[tok..];
        if !code_checked {
            if compiles(statements_body(code)).await? != Some(true) {
                return Ok(None);
            }
            code_checked = true;
        }
        probed += 1;
        let Some(tail_ok) = compiles(expression_body(tail)).await? else { return Ok(None) };
        if !tail_ok {
            continue;
        }
        // No appended `;`: unclosed `for`/`while`/`if`/`else`/`do`/`with`/label headers must fail to parse.
        let Some(head_ok) = compiles(statements_body(head)).await? else { return Ok(None) };
        if !head_ok {
            continue;
        }
        if after_line_terminator && let Some(suffix) = continuation_probe(head, stripped) {
            let Some(continues) = compiles(format!("\n{head}\n{suffix}\n")).await? else { return Ok(None) };
            if continues {
                continue;
            }
        }
        let body = format!("\n{head}return ({tail}\n)");
        let Some(body_ok) = compiles(body.clone()).await? else { return Ok(None) };
        if body_ok {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::is_lost;
    use super::*;
    use crate::page::StaleContext;

    /// Hermetic `compiles` oracle backed by an explicit map of valid `AsyncFunction` bodies (keyed by exact string).
    /// Any unexpected probe panics so tests stay honest about what `last_expression_body_with` actually asks.
    async fn rewrite_with_table(code: &str, table: &[(&str, Option<bool>)]) -> Result<Option<String>> {
        let map: std::collections::HashMap<&str, Option<bool>> = table.iter().copied().collect();
        last_expression_body_with(code, |body| {
            let answer = *map
                .get(body.as_str())
                .unwrap_or_else(|| panic!("unexpected compiles probe for {code:?}: {body:?}"));
            std::future::ready(Ok(answer))
        })
        .await
    }

    #[tokio::test]
    async fn last_expression_rejects_braceless_headers_and_labels() {
        for (head, tail) in [
            ("for (const box of document.querySelectorAll(\"input\"))\n", "  box.checked = true"),
            ("for await (const x of xs)\n", "  seen.push(x)"),
            ("while (n < 3)\n", "  n++"),
            ("if (cond)\n", "  run()"),
            ("if (cond) a\nelse\n", "  b"),
            ("with (obj)\n", "  x = 1"),
            ("lbl:\n", "  x"),
            ("for (const x of xs)\u{2028}", "  x.v = 1"),
        ] {
            let code = format!("{head}{tail}");
            let full = statements_body(&code);
            let expr = expression_body(tail);
            let head_body = statements_body(head);
            let out = rewrite_with_table(&code, &[(&full, Some(true)), (&expr, Some(true)), (&head_body, Some(false))])
                .await
                .unwrap();
            assert_eq!(out, None, "must not insert return inside {code:?}");
        }

        // Valid brace-less `do…while`: `while (x < 3)` is skipped as a statement keyword, and `x++\nwhile (x < 3)` is
        // not an expression. An incomplete `do\n  x++` fails the full-body compile check.
        let do_while = "do\n  x++\nwhile (x < 3)";
        let out = rewrite_with_table(
            do_while,
            &[(&statements_body(do_while), Some(true)), (&expression_body("  x++\nwhile (x < 3)"), Some(false))],
        )
        .await
        .unwrap();
        assert_eq!(out, None);
        assert_eq!(rewrite_with_table("do\n  x++", &[(&statements_body("do\n  x++"), Some(false))]).await.unwrap(), None);

        // Classic `for (;;)` also exposes `;` inside the header, whose tails fail as expressions.
        let c_for = "for (let i = 0; i < 3; i++)\n  a = i";
        let out = rewrite_with_table(
            c_for,
            &[
                (&statements_body(c_for), Some(true)),
                (&expression_body("  a = i"), Some(true)),
                (&statements_body("for (let i = 0; i < 3; i++)\n"), Some(false)),
                (&expression_body(" i++)\n  a = i"), Some(false)),
                (&expression_body(" i < 3; i++)\n  a = i"), Some(false)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out, None);
    }

    #[tokio::test]
    async fn last_expression_rejects_multiline_continuations_and_walks_back_to_statement_start() {
        // #808 repro: `return t\n  + " page"` must not insert `return` before `+ " page"`.
        let ret = "const t = document.title\nreturn t\n  + \" page\"";
        let out = rewrite_with_table(
            ret,
            &[
                (&statements_body(ret), Some(true)),
                (&expression_body("  + \" page\""), Some(true)),
                (&statements_body("const t = document.title\nreturn t\n"), Some(true)),
                ("\nconst t = document.title\nreturn t\n\n== 0\n", Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out, None);

        // Chained continuation: `return a\n+ b\n+ c` rejects both split points.
        let chained = "return a\n+ b\n+ c";
        let out = rewrite_with_table(
            chained,
            &[
                (&statements_body(chained), Some(true)),
                (&expression_body("+ c"), Some(true)),
                (&statements_body("return a\n+ b\n"), Some(true)),
                ("\nreturn a\n+ b\n\n== 0\n", Some(true)),
                (&expression_body("+ b\n+ c"), Some(true)),
                (&statements_body("return a\n"), Some(true)),
                ("\nreturn a\n\n== 0\n", Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out, None);

        // #808 assignment repro: skips the `+ "B"` continuation and wraps the whole assignment statement.
        let assign = "const p = \"x\"\ndocument.title = \"A\"\n  + \"B\"";
        let expected = "\nconst p = \"x\"\nreturn (document.title = \"A\"\n  + \"B\"\n)";
        let out = rewrite_with_table(
            assign,
            &[
                (&statements_body(assign), Some(true)),
                (&expression_body("  + \"B\""), Some(true)),
                (&statements_body("const p = \"x\"\ndocument.title = \"A\"\n"), Some(true)),
                ("\nconst p = \"x\"\ndocument.title = \"A\"\n\n== 0\n", Some(true)),
                (&expression_body("document.title = \"A\"\n  + \"B\""), Some(true)),
                (&statements_body("const p = \"x\"\n"), Some(true)),
                (expected, Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.as_deref(), Some(expected));

        // Every continuation token class picks the right probe, including across comments, BOM, and HTML comments.
        for (head, tail, suffix) in [
            ("const x = a\n", "  - b", "== 0"),
            ("return a\n", "  /* c */ + b", "== 0"),
            ("return a\n// c\n", "  + b", "== 0"),
            ("return a\n<!-- c\n", "  + b", "== 0"),
            ("return a\n--> c\n", "  + b", "== 0"),
            ("return a\n", "\u{FEFF}+ b", "== 0"),
            ("a\n", "/b/g", "== 0"),
            ("a\n", "/=b/g", "== 0"),
            ("f\n", "(x)", ".x"),
            ("a\n", "[0]", ".x"),
            ("tag\n", "`x`", ".x"),
            ("new Foo\n", "(1)", ".x"),
            ("let\n", "[a] = b", ".x"),
            ("let\n", "x = 1", "{} = 0"),
            ("let // c\n", "x = 1", "{} = 0"),
            ("let\n", "\\u0078 = 1", "{} = 0"),
            ("return a\r\n", "+ b", "== 0"),
            ("return a\u{2028}", "+ b", "== 0"),
            ("return a\u{2029}", "+ b", "== 0"),
        ] {
            let code = format!("{head}{tail}");
            let probe = format!("\n{head}\n{suffix}\n");
            let out = rewrite_with_table(
                &code,
                &[
                    (&statements_body(&code), Some(true)),
                    (&expression_body(tail), Some(true)),
                    (&statements_body(head), Some(true)),
                    (&probe, Some(true)),
                ],
            )
            .await
            .unwrap();
            assert_eq!(out, None, "must reject continuation {code:?}");
        }
    }

    #[tokio::test]
    async fn last_expression_allows_real_statement_boundaries() {
        // Non-continuing heads with continuation-capable tails (probe returns `Some(false)`).
        for (head, tail, suffix) in [
            ("if (c) { a }\n", "(b)()", ".x"),
            ("function f() {}\n", "(1)", ".x"),
            ("let x = 0; function f() {}\n", "(1)", ".x"),
            ("const f = () => {}\n", "(1)", ".x"),
            ("class C {}\n", "[1]", ".x"),
            ("a++\n", "(1)", ".x"),
            ("do {} while (c)\n", "+ 1", "== 0"),
            ("a;\n", "+ b", "== 0"),
            ("if (c) return\n", "+ 1", "== 0"),
            ("if (c) let\n", "x = 1", "{} = 0"),
        ] {
            let code = format!("{head}{tail}");
            let probe = format!("\n{head}\n{suffix}\n");
            let expected = format!("\n{head}return ({tail}\n)");
            let out = rewrite_with_table(
                &code,
                &[
                    (&statements_body(&code), Some(true)),
                    (&expression_body(tail), Some(true)),
                    (&statements_body(head), Some(true)),
                    (&probe, Some(false)),
                    (&expected, Some(true)),
                ],
            )
            .await
            .unwrap();
            assert_eq!(out.as_deref(), Some(expected.as_str()), "{code:?}");
        }

        // `++`/`--` cannot continue across a newline, `;` never continues, and `let a = 1\n` skips the `let` probe.
        for (head, tail) in [
            ("a\n", "++b"),
            ("a\n", "--b"),
            ("a;", " + b"),
            ("for (const x of y)\n  a;\n", "b"),
            ("let a = 1\n", "a + 2"),
            ("var let = 1; let\n", "true"),
            ("var let = 1; let\n", "import('x').then(() => 1, () => 2)"),
            ("var let = 1;", " /*value*/ let + 2"),
            ("var let = 1;", " let in obj"),
            ("const x = 42;", " /*load*/ import('x').then(() => x, () => x)"),
            ("const a = 1\r\n", "a"),
            ("const a = 1\r", "a"),
            ("const a = 1\u{2028}", "a"),
            ("const a = 1\u{2029}", "a"),
            ("const a = 1\n", "a // trailing"),
        ] {
            let code = format!("{head}{tail}");
            let expected = format!("\n{head}return ({tail}\n)");
            let out = rewrite_with_table(
                &code,
                &[
                    (&statements_body(&code), Some(true)),
                    (&expression_body(tail), Some(true)),
                    (&statements_body(head), Some(true)),
                    (&expected, Some(true)),
                ],
            )
            .await
            .unwrap();
            assert_eq!(out.as_deref(), Some(expected.as_str()), "{code:?}");
        }

        // A `/*` inside a multi-line block comment must not cause the earlier `;` split to be deduplicated away.
        let nested_comment = "const a = 1; /*\n/* */ b";
        let expected = "\nconst a = 1;return ( /*\n/* */ b\n)";
        let out = rewrite_with_table(
            nested_comment,
            &[
                (&statements_body(nested_comment), Some(true)),
                (&expression_body("/* */ b"), Some(true)),
                (&statements_body("const a = 1; /*\n"), Some(false)),
                (&expression_body(" /*\n/* */ b"), Some(true)),
                (&statements_body("const a = 1;"), Some(true)),
                (expected, Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.as_deref(), Some(expected));
    }

    #[tokio::test]
    async fn last_expression_skips_non_expression_statements_without_probing() {
        for code in [
            "const x = 1; {a: 1}",
            "const x = 1; { a: 1 }",
            "const x = 1; /* c */ {a: 1}",
            "f(); /* c */ function f() {}",
            "f(); async   function f() {}",
            "f(); async /* c */ function f() {}",
            "f(); async\u{FEFF}function* f() {}",
            "const x = 1; class C {}",
            "const x = 1; let [a] = b",
            "const x = 1; /* c */ let /* d */ [a] = b",
            "const x = 1; with (o) x",
            "const x = 1; return x",
            "if (c) a\nelse b",
            "const x = 1\n// only a comment",
            "const x = 1\n<!-- only a comment",
            "const x = 1\n--> only a comment",
            "while (true) {}",
        ] {
            let out = last_expression_body_with(code, |body| {
                panic!("should not probe {body:?} for {code:?}");
                #[allow(unreachable_code)]
                std::future::ready(Ok(Some(false)))
            })
            .await
            .unwrap();
            assert_eq!(out, None, "{code:?}");
        }
    }

    #[tokio::test]
    async fn last_expression_fails_safe_on_invalid_code_uncertain_compiles_and_stale_errors() {
        // Invalid code (e.g. `1); (2` breaking out of `return (...)`) is rejected before rewriting.
        let invalid = "const a = 1;\n1); (2";
        assert_eq!(rewrite_with_table(invalid, &[(&statements_body(invalid), Some(false))]).await.unwrap(), None);

        // Any `None` response (CSP / Firefox WebExtension / transient error) aborts without rewriting,
        // including on the negative continuation probe (must require `Some(false)`, never `!= Some(true)`).
        let code = "const a = 1\nreturn a\n+ b";
        for fail_at in 0..4 {
            let mut call = 0usize;
            let out = last_expression_body_with(code, |_| {
                let idx = call;
                call += 1;
                let res = if idx == fail_at { None } else { Some(true) };
                std::future::ready(Ok(res))
            })
            .await
            .unwrap();
            assert_eq!(out, None, "must fail safe when probe {fail_at} returns None");
            assert_eq!(call, fail_at + 1, "must stop probing once compiles returns None");
        }

        // Also when the final rewritten-body probe returns `None`.
        let simple = "const a = 1\na";
        let out = rewrite_with_table(
            simple,
            &[
                (&statements_body(simple), Some(true)),
                (&expression_body("a"), Some(true)),
                (&statements_body("const a = 1\n"), Some(true)),
                ("\nconst a = 1\nreturn (a\n)", None),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out, None);

        // `StaleContext` / driver errors propagate immediately.
        let err = last_expression_body_with(simple, |_| std::future::ready(Err(anyhow::Error::new(StaleContext))))
            .await
            .unwrap_err();
        assert!(is_lost(&err));
    }

    #[tokio::test]
    async fn last_expression_trailing_trivia_does_not_exhaust_probe_budget() {
        let trailing = "// comment\n\n".repeat(40);
        let code = format!("const a = 1;\na\n{trailing}// end");
        let tail = format!("a\n{trailing}// end");
        let expected = format!("\nconst a = 1;\nreturn ({tail}\n)");
        let out = rewrite_with_table(
            &code,
            &[
                (&statements_body(&code), Some(true)),
                (&expression_body(&tail), Some(true)),
                (&statements_body("const a = 1;\n"), Some(true)),
                (&expected, Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.as_deref(), Some(expected.as_str()));

        // Comment/blank lines between a continuation and its head collapse into one probe so the budget still reaches
        // the start of the multi-line expression statement.
        let gap = "// note\n\n".repeat(40);
        let code = format!("const a = 1\nb\n{gap}+ 2");
        let head_plus = format!("const a = 1\nb\n{gap}");
        let tail_full = format!("b\n{gap}+ 2");
        let expected = format!("\nconst a = 1\nreturn ({tail_full}\n)");
        let out = rewrite_with_table(
            &code,
            &[
                (&statements_body(&code), Some(true)),
                (&expression_body("+ 2"), Some(true)),
                (&statements_body(&head_plus), Some(true)),
                (&format!("\n{head_plus}\n== 0\n"), Some(true)),
                (&expression_body(&tail_full), Some(true)),
                (&statements_body("const a = 1\n"), Some(true)),
                (&expected, Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn last_expression_trivia_scan_is_not_quadratic() {
        // Pathological `//;\n` and repeated `/*\n` runs must finish quickly without rescanning trailing comments.
        let semi_comments = "//;\n".repeat(20_000);
        let code = format!("const a = 1; a\n{semi_comments}");
        let tail = format!(" a\n{semi_comments}");
        let expected = format!("\nconst a = 1;return ({tail}\n)");
        let started = std::time::Instant::now();
        let out = rewrite_with_table(
            &code,
            &[
                (&statements_body(&code), Some(true)),
                (&expression_body(&tail), Some(true)),
                (&statements_body("const a = 1;"), Some(true)),
                (&expected, Some(true)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out.as_deref(), Some(expected.as_str()));
        assert!(started.elapsed() < Duration::from_secs(2), "trivia scan too slow: {:?}", started.elapsed());

        let nested_head = format!("const a = 1;\n{}*/\n{}", "let /*\n".repeat(10_000), "//;\n".repeat(10_000));
        let nested_let = format!("{nested_head}[b] = [1]");
        let close_tail = format!("*/\n{}[b] = [1]", "//;\n".repeat(10_000));
        let started = std::time::Instant::now();
        let out = rewrite_with_table(
            &nested_let,
            &[
                (&statements_body(&nested_let), Some(true)),
                (&expression_body("[b] = [1]"), Some(true)),
                (&statements_body(&nested_head), Some(true)),
                (&format!("\n{nested_head}\n.x\n"), Some(true)),
                (&expression_body(&close_tail), Some(false)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(out, None);
        assert!(started.elapsed() < Duration::from_secs(2), "let/block trivia scan too slow: {:?}", started.elapsed());

        let shared_let = format!("{}/* */ let{}[b] = [1]", "/*\n".repeat(10_000), " ".repeat(10_000));
        let started = std::time::Instant::now();
        let out = last_expression_body_with(&shared_let, |_| {
            panic!("all splits land on `let [` and must be skipped without probing");
            #[allow(unreachable_code)]
            std::future::ready(Ok(Some(false)))
        })
        .await
        .unwrap();
        assert_eq!(out, None);
        assert!(started.elapsed() < Duration::from_secs(2), "shared-let scan too slow: {:?}", started.elapsed());
    }
}
