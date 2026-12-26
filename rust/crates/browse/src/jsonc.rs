//! Just enough JSONC to read OpenCode's config and change one entry in place, keeping comments and formatting.

use anyhow::{Context, bail};
use serde_json::Value;

const BOM: char = '\u{feff}';

/// Parses JSONC (comments, trailing commas) into a value.
pub fn parse(text: &str) -> anyhow::Result<Value> {
    let text = text.strip_prefix(BOM).unwrap_or(text);
    if text.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    let bytes = text.as_bytes();
    let mut plain = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let end = string_end(bytes, i)?;
                plain.extend_from_slice(&bytes[i..end]);
                i = end;
            }
            b'/' if bytes.get(i + 1).is_some_and(|b| matches!(b, b'/' | b'*')) => i = comment_end(bytes, i)?,
            b',' => {
                let next = skip(bytes, i + 1)?;
                if !matches!(bytes.get(next), Some(b'}' | b']')) {
                    plain.push(b',');
                }
                i += 1;
            }
            byte => {
                plain.push(byte);
                i += 1;
            }
        }
    }
    serde_json::from_slice(&plain).context("invalid JSON")
}

fn string_end(bytes: &[u8], start: usize) -> anyhow::Result<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    bail!("unterminated string")
}

fn comment_end(bytes: &[u8], start: usize) -> anyhow::Result<usize> {
    if bytes[start + 1] == b'/' {
        return Ok(bytes[start..].iter().position(|b| *b == b'\n').map_or(bytes.len(), |p| start + p));
    }
    bytes[start + 2..].windows(2).position(|w| w == b"*/").map(|p| start + 2 + p + 2).context("unterminated comment")
}

/// The next index that isn't whitespace or a comment.
fn skip(bytes: &[u8], mut i: usize) -> anyhow::Result<usize> {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if bytes.get(i + 1).is_some_and(|b| matches!(b, b'/' | b'*')) => i = comment_end(bytes, i)?,
            _ => break,
        }
    }
    Ok(i)
}

struct Prop {
    key: String,
    start: usize,
    value: Node,
}

struct Node {
    start: usize,
    end: usize,
    /// Properties when the node is an object.
    props: Option<Vec<Prop>>,
}

fn node(bytes: &[u8], at: usize) -> anyhow::Result<Node> {
    let start = skip(bytes, at)?;
    match bytes.get(start) {
        Some(b'{') => {
            let mut props = Vec::new();
            let mut i = skip(bytes, start + 1)?;
            while bytes.get(i) != Some(&b'}') {
                if bytes.get(i) != Some(&b'"') {
                    bail!("expected a property name at byte {i}");
                }
                let key_end = string_end(bytes, i)?;
                let key: String = serde_json::from_slice(&bytes[i..key_end])?;
                let colon = skip(bytes, key_end)?;
                if bytes.get(colon) != Some(&b':') {
                    bail!("expected ':' at byte {colon}");
                }
                let value = node(bytes, colon + 1)?;
                props.push(Prop { key, start: i, value });
                i = skip(bytes, props.last().unwrap().value.end)?;
                if bytes.get(i) == Some(&b',') {
                    i = skip(bytes, i + 1)?;
                }
            }
            Ok(Node { start, end: i + 1, props: Some(props) })
        }
        Some(b'[') => {
            let mut i = skip(bytes, start + 1)?;
            while bytes.get(i) != Some(&b']') {
                i = skip(bytes, node(bytes, i)?.end)?;
                if bytes.get(i) == Some(&b',') {
                    i = skip(bytes, i + 1)?;
                } else if bytes.get(i) != Some(&b']') {
                    bail!("expected ',' or ']' at byte {i}");
                }
            }
            Ok(Node { start, end: i + 1, props: None })
        }
        Some(b'"') => Ok(Node { start, end: string_end(bytes, start)?, props: None }),
        Some(_) => {
            let len = bytes[start..].iter().position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))).unwrap_or(bytes.len() - start);
            if len == 0 {
                bail!("unexpected character at byte {start}");
            }
            Ok(Node { start, end: start + len, props: None })
        }
        None => bail!("unexpected end of input"),
    }
}

fn indent_of(text: &str, at: usize) -> String {
    let line = text[..at].rfind('\n').map_or(0, |p| p + 1);
    text[line..].chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

fn render(value: &Value, indent: &str) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default().replace('\n', &format!("\n{indent}"))
}

/// `at` (a line break or the end), moved before a `\r` of a CRLF line break.
fn line_end(bytes: &[u8], at: usize) -> usize {
    if at > 0 && bytes.get(at - 1) == Some(&b'\r') && bytes.get(at) == Some(&b'\n') { at - 1 } else { at }
}

/// When only a comma, spaces and comments follow `at` up to the end of its line: whether there is a comma, and where
/// the line ends.
fn line_tail(bytes: &[u8], at: usize) -> anyhow::Result<Option<(bool, usize)>> {
    let (mut i, mut comma) = (at, false);
    loop {
        match bytes.get(i) {
            Some(b' ' | b'\t' | b'\r') => i += 1,
            Some(b',') if !comma => (comma, i) = (true, i + 1),
            Some(b'/') if bytes.get(i + 1) == Some(&b'/') => return Ok(Some((comma, line_end(bytes, comment_end(bytes, i)?)))),
            Some(b'/') if bytes.get(i + 1) == Some(&b'*') => {
                let end = comment_end(bytes, i)?;
                if bytes[i..end].contains(&b'\n') {
                    return Ok(None);
                }
                i = end;
            }
            Some(b'\n') | None => return Ok(Some((comma, line_end(bytes, i)))),
            _ => return Ok(None),
        }
    }
}

/// Removes property `i` with its comma, leaving comments around it (which may describe its neighbours) in place.
fn remove(source: &str, object: &Node, props: &[Prop], i: usize) -> anyhow::Result<String> {
    let bytes = source.as_bytes();
    let prop = &props[i];
    let line = source[..prop.start].rfind('\n').map_or(0, |p| p + 1);
    let own_line = source[line..prop.start].trim().is_empty();
    let end = prop.value.end;
    let next = skip(bytes, end)?;
    let comma = (bytes.get(next) == Some(&b',')).then_some(next);
    let mut cuts = Vec::new();
    // A comment between the value and its comma stays; only the comma goes.
    let mut to = match comma {
        Some(c) if source[end..c].trim().is_empty() => c + 1,
        Some(c) => {
            cuts.push((c, c + 1));
            end
        }
        None => end,
    };
    let from = if own_line {
        let mut after = to;
        while matches!(bytes.get(after), Some(b' ' | b'\t' | b'\r')) {
            after += 1;
        }
        match bytes.get(after) {
            // The whole line goes when nothing else is on it.
            Some(b'\n') => {
                to = after + 1;
                line
            }
            // `"browse": 1 }`: the closing brace moves up to the line before, or after a line comment, onto a line
            // of its own.
            Some(b'}') => {
                let previous = i.checked_sub(1).map_or(object.start + 1, |p| props[p].value.end);
                if source[previous..prop.start].contains("//") {
                    to = after;
                    line
                } else {
                    source[..prop.start].trim_end().len()
                }
            }
            _ => prop.start,
        }
    } else {
        source[..prop.start].trim_end_matches([' ', '\t']).len()
    };
    // The last property also takes the comma before it, keeping the file valid JSON.
    if comma.is_none() && i > 0 {
        let c = skip(bytes, props[i - 1].value.end)?;
        if c < from && bytes.get(c) == Some(&b',') {
            cuts.push((c, c + 1));
        }
    }
    cuts.push((from, to));
    cuts.sort();
    let (mut out, mut at) = (String::with_capacity(source.len()), 0);
    for (start, stop) in cuts {
        out.push_str(&source[at..start]);
        at = stop;
    }
    out.push_str(&source[at..]);
    Ok(out)
}

/// The previous way to remove property `i`: a wider cut that can take nearby comments, but always leaves valid JSONC.
fn cut(source: &str, bytes: &[u8], object: &Node, props: &[Prop], i: usize) -> anyhow::Result<String> {
    let (from, to) = match (i.checked_sub(1).map(|p| &props[p]), props.get(i + 1)) {
        (Some(previous), _) => (previous.value.end, props[i].value.end),
        (None, Some(next)) => (props[i].start, next.start),
        (None, None) => (object.start + 1, skip(bytes, props[i].value.end)?.min(object.end - 1)),
    };
    let to = if i == 0 && props.len() == 1 && bytes.get(to) == Some(&b',') { to + 1 } else { to };
    Ok(format!("{}{}", &source[..from], &source[to..]))
}

/// Whether `out` holds exactly what `source` does, minus the value at `path`.
fn removed_only(source: &str, out: &str, path: &[&str]) -> bool {
    let (Ok(mut expected), Ok(actual)) = (parse(source), parse(out)) else { return false };
    let (last, parents) = path.split_last().expect("non-empty path");
    let mut object = &mut expected;
    for key in parents {
        let Some(inner) = object.get_mut(*key) else { return false };
        object = inner;
    }
    object.as_object_mut().is_some_and(|o| o.remove(*last).is_some()) && expected == actual
}

/// Sets (or with `None`, removes) the value at `path`, creating missing objects on the way.
pub fn modify(text: &str, path: &[&str], value: Option<&Value>) -> anyhow::Result<String> {
    // A byte order mark (some Windows editors write one) stays where it was.
    if let Some(rest) = text.strip_prefix(BOM) {
        return Ok(format!("{BOM}{}", modify(rest, path, value)?));
    }
    let source = if text.trim().is_empty() { "{}" } else { text };
    let bytes = source.as_bytes();
    let mut current = node(bytes, 0)?;
    if skip(bytes, current.end)? != bytes.len() {
        bail!("unexpected content after the JSON value");
    }
    for (depth, key) in path.iter().enumerate() {
        let Some(props) = current.props.take() else { bail!("{} is not an object", path[..depth].join(".")) };
        let index = props.iter().position(|p| p.key == *key);
        let last = depth + 1 == path.len();
        match (index, value) {
            (Some(i), _) if !last => current = props.into_iter().nth(i).unwrap().value,
            (Some(i), Some(value)) => {
                let target = &props[i].value;
                let indent = indent_of(source, props[i].start);
                return Ok(format!("{}{}{}", &source[..target.start], render(value, &indent), &source[target.end..]));
            }
            (Some(i), None) => {
                // A layout `remove` gets wrong falls back to the wider cut rather than writing a broken config.
                let out = remove(source, &current, &props, i)?;
                return if removed_only(source, &out, path) { Ok(out) } else { cut(source, bytes, &current, &props, i) };
            }
            (None, None) => return Ok(text.to_owned()),
            (None, Some(value)) => {
                let nested = path[depth + 1..].iter().rev().fold(value.clone(), |inner, k| serde_json::json!({ *k: inner }));
                let base = indent_of(source, current.start);
                let inner = props.first().map_or_else(|| format!("{base}  "), |p| indent_of(source, p.start));
                let entry = format!("{}: {}", serde_json::to_string(key)?, render(&nested, &inner));
                return Ok(match props.last() {
                    Some(last) => {
                        // After a comment on the last entry's line, so the comment stays with its entry.
                        let end = last.value.end;
                        let (comma, eol) = line_tail(bytes, end)?.unwrap_or((false, end));
                        // A trailing comma stays a trailing comma, after browse.
                        let (comma, trailing) = if comma { ("", ",") } else { (",", "") };
                        let nl = if source.contains("\r\n") { "\r\n" } else { "\n" };
                        let entry = entry.replace('\n', nl);
                        format!("{}{comma}{}{nl}{inner}{entry}{trailing}{}", &source[..end], &source[end..eol], &source[eol..])
                    }
                    None if source[current.start + 1..current.end - 1].trim().is_empty() => {
                        format!("{}{{\n{inner}{entry}\n{base}}}{}", &source[..current.start], &source[current.end..])
                    }
                    None => format!("{}\n{inner}{entry}{}", &source[..current.start + 1], &source[current.start + 1..]),
                });
            }
        }
    }
    bail!("empty path")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edits_keep_comments() {
        let text = "{\n  // mine\n  \"theme\": \"x\", /* keep */\n  \"mcp\": { \"servers\": { \"other\": {\"a\": 1} } },\n}\n";
        let added = modify(text, &["mcp", "servers", "browse"], Some(&json!({"type": "local"}))).unwrap();
        assert!(added.contains("// mine") && added.contains("/* keep */"));
        assert_eq!(parse(&added).unwrap()["mcp"]["servers"]["browse"]["type"], "local");
        let replaced = modify(&added, &["mcp", "servers", "browse"], Some(&json!({"type": "remote"}))).unwrap();
        assert_eq!(parse(&replaced).unwrap()["mcp"]["servers"]["browse"]["type"], "remote");
        let removed = modify(&replaced, &["mcp", "servers", "browse"], None).unwrap();
        assert_eq!(parse(&removed).unwrap(), parse(text).unwrap());
        let removed = modify(&removed, &["mcp", "servers", "other"], None).unwrap();
        assert_eq!(parse(&removed).unwrap()["mcp"]["servers"], json!({}));
    }

    #[test]
    fn creates_missing_objects() {
        for text in ["", "{}", "{\n}\n", "{ \"$schema\": \"s\" }"] {
            let out = modify(text, &["mcp", "servers", "browse"], Some(&json!({"command": ["browse", "mcp"]}))).unwrap();
            assert_eq!(parse(&out).unwrap()["mcp"]["servers"]["browse"]["command"][1], "mcp", "{out}");
        }
    }
    #[test]
    fn neighbours_keep_their_comments() {
        let path = ["servers", "browse"];
        let pg = "  \"pg\": { \"command\": \"pg-mcp\" }";
        let wrap = |inner: &str| format!("{{\n\"servers\": {{\n{inner}\n}}\n}}");
        // Removing browse leaves a comment above or beside another server where it was, and the file stays valid.
        for (before, after) in [
            (wrap(&format!("  \"browse\": 1,\n  // pg note\n{pg}")), wrap(&format!("  // pg note\n{pg}"))),
            (wrap(&format!("{pg}, // pg note\n  \"browse\": 1")), wrap(&format!("{pg} // pg note"))),
            (wrap(&format!("{pg}, // pg note\n  \"browse\": 1,")), wrap(&format!("{pg}, // pg note"))),
            (wrap(&format!("  // pg note\n{pg},\n  \"browse\": 1")), wrap(&format!("  // pg note\n{pg}"))),
            (wrap("  \"browse\": 1 /* x */,\n  \"pg\": 2"), wrap("   /* x */\n  \"pg\": 2")),
            ("{\"servers\": {\n  \"pg\": 1,\n  // note\n  \"browse\": 1 }\n}".into(), "{\"servers\": {\n  \"pg\": 1\n  // note\n}\n}".into()),
            ("{\"servers\": {\n  // note\n  \"browse\": 1 }\n}".into(), "{\"servers\": {\n  // note\n}\n}".into()),
            ("{ \"servers\": { \"browse\": 1, \"pg\": 2 } }".into(), "{ \"servers\": { \"pg\": 2 } }".into()),
            ("{ \"servers\": { \"pg\": 2, \"browse\": 1 } }".into(), "{ \"servers\": { \"pg\": 2 } }".into()),
            ("{ \"servers\": { \"browse\": 1 } }".into(), "{ \"servers\": { } }".into()),
        ] {
            let out = modify(&before, &path, None).unwrap();
            assert_eq!(out, after);
            let mut expected = parse(&before).unwrap();
            expected["servers"].as_object_mut().unwrap().remove("browse");
            assert_eq!(parse(&out).unwrap(), expected, "{out}");
        }
        // Adding browse goes after a comment at the end of the last server's line, and removing it restores the file.
        for (before, after) in [
            (wrap(&format!("{pg} // pg note")), wrap(&format!("{pg}, // pg note\n  \"browse\": 1"))),
            (wrap(&format!("{pg}, // pg note")), wrap(&format!("{pg}, // pg note\n  \"browse\": 1,"))),
            (wrap(&format!("{pg} /* pg */")), wrap(&format!("{pg}, /* pg */\n  \"browse\": 1"))),
            (wrap(&format!("{pg} // pg note")).replace('\n', "\r\n"), wrap(&format!("{pg}, // pg note\n  \"browse\": 1")).replace('\n', "\r\n")),
            ("{ \"servers\": { \"pg\": 2 } }".into(), "{ \"servers\": { \"pg\": 2,\n\"browse\": 1 } }".into()),
        ] {
            let added = modify(&before, &path, Some(&json!(1))).unwrap();
            assert_eq!(added, after);
            assert_eq!(parse(&added).unwrap()["servers"]["browse"], 1);
            assert_eq!(modify(&added, &path, None).unwrap(), before);
        }
    }

    #[test]
    fn removal_never_writes_a_broken_file() {
        // Whatever the layout, the result parses and holds everything but browse.
        let text = "{\"servers\": {\"pg\": 1 /* a */ , /* b */ \"browse\" /* c */ : /* d */ 1 /* e */ }}";
        let out = modify(text, &["servers", "browse"], None).unwrap();
        assert_eq!(parse(&out).unwrap(), json!({"servers": {"pg": 1}}), "{out}");
    }
}
