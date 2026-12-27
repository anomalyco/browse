//! Scrubs credential-shaped values out of captured network exchanges (port of cli/src/network-capture/redaction.ts).
//! Scrubbed values are remembered so the same credential is also replaced where it shows up under a name that does not
//! look secret.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What a scrubbed credential is replaced with.
pub const REDACTED: &str = "[redacted]";
/// A URL-safe stand-in while a captured value is being rebuilt, so URL encoding leaves it intact.
const SENTINEL: &str = "__browse_redacted__";
/// Known values shorter than this are not replaced inside unrelated text; short strings collide with ordinary text.
pub const MINIMUM_KNOWN_SUBSTRING_LENGTH: usize = 8;
/// Generic `code` values shorter than this are still masked in place, but are not replaced as substrings across the
/// rest of a capture (so short status/error codes like `0`, `ok`, `US`, or `200` cannot corrupt unrelated output).
const MINIMUM_CODE_SUBSTRING_LENGTH: usize = 4;

// Terms that rarely occur inside ordinary words match anywhere in a name. auth, otp, session and secret are checked
// against each word of the name by `is_secret_word` instead, so `authors`, `spotPrice`, `sessions` and `secretary` stay
// readable.
static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)cookie|credential|csrf|xsrf|token|password|passwd|pwd|passcode|(?:^|[-_.])code(?:$|[-_.])|(?:api|access|refresh)[-_.]?key|signature|(?:^|[-_.])sig(?:$|[-_.])").unwrap()
});
// Passwords, PINs, and explicitly named OTP/MFA/verification/auth-code fields are scrubbed globally at any length.
static EXPLICIT_ONE_TIME_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)pass(?:word|wd|code|phrase)|(?:^|[-_.])pwd(?:$|[-_.])|(?:^|[-_.])(?:mfa|2fa|verification|auth(?:orization)?|one[-_.]?time)[-_.]?code(?:$|[-_.])|(?:^|[-_.])pin(?:$|[-_.])").unwrap()
});
// Other `code` fields (such as `code`, `email_code`, and `challenge_code`) remain one-time codes from
// `MINIMUM_CODE_SUBSTRING_LENGTH`; only clearly non-credential metadata codes skip global replacement below the
// ordinary floor (they stay masked in place via `SECRET_NAME`).
static CODE_FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u)(?:^|[-_.])code(?:$|[-_.])").unwrap());
static NON_CREDENTIAL_CODE_FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^(?:(?:http[-_.]?)?status|http|err(?:or)?|country|postal|zip|currency|lang(?:uage)?|locale|region|state|area|dial|calling|iso|exit|return|reason|color|airport|time[-_.]?zone|tz)[-_.]code$").unwrap()
});
static BOUNDARY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i-u:boundary=)(?:"([^"]+)"|([^; \t\r\n]+))"#).unwrap());
static FILENAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i-u);[ \t]*filename\*?=").unwrap());
static PART_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i-u:;[ \t]*name=")([^"]+)""#).unwrap());

const SECRET_HEADERS: &[&str] =
    &["authorization", "proxy-authorization", "x-api-key", "api-key", "x-csrf-token", "csrf-token", "x-xsrf-token"];
// HTTP/2 pseudo-headers (except :path, protected like a URL) and CORS headers carry routing and policy, not secrets.
const NON_SECRET_HEADERS: &[&str] = &[
    ":authority",
    ":method",
    ":scheme",
    ":status",
    ":protocol",
    "access-control-allow-credentials",
    "access-control-allow-origin",
    "access-control-allow-methods",
    "access-control-allow-headers",
    "access-control-expose-headers",
    "access-control-max-age",
    "access-control-request-method",
    "access-control-request-headers",
    "access-control-allow-private-network",
    "access-control-request-private-network",
];
const COOKIE_ATTRIBUTES: &[&str] =
    &["domain", "path", "expires", "max-age", "samesite", "priority", "partitioned", "secure", "httponly"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

pub fn is_secret_name(name: &str) -> bool {
    SECRET_NAME.is_match(name) || name_words(name).iter().any(|word| is_secret_word(word))
}

fn is_explicit_one_time_field(name: &str) -> bool {
    EXPLICIT_ONE_TIME_FIELD.is_match(name) || name_words(name).iter().any(|word| is_otp_word(word))
}

fn is_one_time_field(name: &str) -> bool {
    is_explicit_one_time_field(name) || (CODE_FIELD.is_match(name) && !NON_CREDENTIAL_CODE_FIELD.is_match(name))
}

/// Lowercase words of a name, split at separators and camelCase humps (`authToken` → auth, token; `APIKey` → api, key).
fn name_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if c.is_uppercase() && !current.is_empty() {
            let previous = chars[index - 1];
            let next_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());
            if previous.is_lowercase() || previous.is_ascii_digit() || (previous.is_uppercase() && next_lower) {
                words.push(std::mem::take(&mut current));
            }
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// `otp`, `otpCode`, `totp`, `hotp`, `smsotp`; not `spotPrice` (split into spot, price) or `hotpink`.
fn is_otp_word(word: &str) -> bool {
    word.starts_with("otp") || word.ends_with("otp")
}

/// One word of a name (see `name_words`) that names a credential.
fn is_secret_word(word: &str) -> bool {
    let prefix = word.strip_prefix("o").unwrap_or(word);
    // `author`, `authors` and `authority` name people and hosts; `authorization` and `authorize` are credentials.
    let auth = word.ends_with("auth")
        || prefix.starts_with("auth")
            && (!prefix.starts_with("author") || prefix.starts_with("authoriz") || prefix.starts_with("authoris"));
    // `session`, `sessionid`, `jsessionid`, `usersession`; not `sessions` (a list, such as talks), `obsession` or
    // `possession`.
    let session = word.find("session").is_some_and(|index| {
        let before = &word[..index];
        let after = &word[index + "session".len()..];
        !before.ends_with("ob")
            && !before.ends_with("os")
            && matches!(after, "" | "id" | "key" | "token" | "secret" | "cookie" | "hash")
    });
    let secret = word.contains("secret") && !word.contains("secretar");
    auth || session || secret || is_otp_word(word)
}

#[derive(Default)]
pub struct SecretRedactor {
    known: HashSet<String>,
    // Values from secret-named URL query and fragment fields: credentials by name, so body strings replace them at the
    // same floor URLs and headers use.
    named_fields: HashSet<String>,
    // Passwords and explicit OTPs (at any length), generic `code` values (from `MINIMUM_CODE_SUBSTRING_LENGTH`), and
    // explicit redaction-only values are replaced below the ordinary substring floor.
    always: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum JsonField {
    Open,
    Secret,
    CodeListing,
    CodeVoice,
}

impl SecretRedactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn protect_headers(&mut self, headers: &[Header]) -> Vec<Header> {
        headers
            .iter()
            .map(|header| Header { name: header.name.clone(), value: restore(&self.protect_header(&header.name, &header.value)) })
            .collect()
    }

    pub fn protect_url(&mut self, raw: &str) -> String {
        let (base, fragment) = match raw.find('#') {
            Some(index) => (&raw[..index], Some(&raw[index + 1..])),
            None => (raw, None),
        };
        let (path, query) = match base.find('?') {
            Some(index) => (&base[..index], Some(&base[index + 1..])),
            None => (base, None),
        };
        // Only hierarchical URLs (scheme://authority/path) and relative URLs have path segments to protect.
        let path = match path.find("://") {
            Some(index) => {
                let after = index + 3;
                match path[after..].find('/') {
                    Some(slash) => format!("{}{}", &path[..after + slash], self.protect_path(&path[after + slash..])),
                    None => path.to_string(),
                }
            }
            None if has_scheme(path) => path.to_string(),
            None => self.protect_path(path),
        };
        let mut result = path;
        if let Some(query) = query {
            let protected = self.protect_query(query);
            if !protected.is_empty() {
                result.push('?');
                result.push_str(&protected);
            }
        }
        let mut result = restore(&result);
        if let Some(fragment) = fragment {
            result.push('#');
            result.push_str(&restore(&self.protect_fragment(fragment)));
        }
        result
    }

    /// The body with secret fields scrubbed, or None when it can't be parsed safely (it is then omitted).
    pub fn protect_body(&mut self, body: &str, content_type: Option<&str>) -> Option<String> {
        let kind = content_type.unwrap_or("").to_ascii_lowercase();
        if kind.contains("json") {
            let value: Value = serde_json::from_str(body).ok()?;
            let protected = self.protect_json(value, JsonField::Open, "");
            return Some(restore(&serde_json::to_string(&protected).ok()?));
        }
        if kind.contains("application/x-www-form-urlencoded") {
            let trimmed = body.trim_start();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                return None;
            }
            for raw_pair in body.strip_prefix('?').unwrap_or(body).split('&').filter(|p| !p.is_empty()) {
                if !raw_pair.contains('=') {
                    let decoded = percent_decode(raw_pair, true).unwrap_or_default();
                    if is_secret_name(&decoded) {
                        return None;
                    }
                }
            }
            return Some(restore(&self.protect_pairs(body, false)));
        }
        if kind.contains("multipart/form-data") {
            return self.protect_multipart(body, content_type.unwrap_or("")).map(|text| restore(&text));
        }
        None
    }

    pub fn redact_text(&self, text: &str) -> String {
        if self.known.contains(text) {
            return REDACTED.to_string();
        }
        self.redact_known_substrings(text, MINIMUM_KNOWN_SUBSTRING_LENGTH)
    }

    pub fn redact_known_substrings(&self, text: &str, minimum: usize) -> String {
        self.redact_known(text, |value| value.chars().count() >= minimum || self.always.contains(value))
    }

    /// The body-string pass. Values from a secret-named URL query or fragment field are credentials by name, so they
    /// are replaced at the ordinary floor even where body strings use a higher one.
    pub fn redact_known_body_substrings(&self, text: &str, minimum: usize) -> String {
        self.redact_known(text, |value| {
            value.chars().count() >= minimum
                || value.chars().count() >= MINIMUM_KNOWN_SUBSTRING_LENGTH && self.named_fields.contains(value)
                || self.always.contains(value)
        })
    }

    fn redact_known(&self, text: &str, include: impl Fn(&str) -> bool) -> String {
        let mut entries: Vec<String> = Vec::new();
        for value in &self.known {
            if !include(value) {
                continue;
            }
            entries.push(value.clone());
            let encoded = encode_uri_component(value);
            if encoded != *value {
                entries.push(encoded);
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.len()));
        let mut output = text.to_string();
        for entry in entries {
            if output.contains(&entry) {
                output = output.replace(&entry, REDACTED);
            }
        }
        output
    }

    /// Redacts a JSON number that equals a known value at the ordinary floor (or any always-redacted value). Booleans
    /// and nulls are never credentials; exact-match numbers use `MINIMUM_KNOWN_SUBSTRING_LENGTH` rather than the higher
    /// body-substring floor so 8–15 digit cookies and header keys are still scrubbed.
    pub fn redact_scalar(&self, value: &Value) -> Value {
        let Value::Number(number) = value else {
            return value.clone();
        };
        let text = number.to_string();
        if self.always.contains(&text) || (text.len() >= MINIMUM_KNOWN_SUBSTRING_LENGTH && self.known.contains(&text)) {
            Value::String(REDACTED.into())
        } else {
            value.clone()
        }
    }

    /// Remember `value` for redaction everywhere.
    pub fn add_redaction_only(&mut self, value: &str) {
        if !value.is_empty() {
            self.always.insert(value.to_string());
            self.known.insert(value.to_string());
        }
    }

    fn scrub(&mut self, value: &str, field: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        self.known.insert(value.to_string());
        if is_explicit_one_time_field(field)
            || (is_one_time_field(field) && value.chars().count() >= MINIMUM_CODE_SUBSTRING_LENGTH)
        {
            self.always.insert(value.to_string());
        }
        SENTINEL.to_string()
    }

    /// A secret-named URL query or fragment field value, remembered for the body-string pass too.
    fn scrub_url_field(&mut self, value: &str, field: &str) -> String {
        if !value.is_empty() {
            self.named_fields.insert(value.to_string());
        }
        self.scrub(value, field)
    }

    fn protect_path(&mut self, path: &str) -> String {
        path.split('/')
            .map(|segment| {
                let decoded = percent_decode(segment, false).unwrap_or_else(|| segment.to_string());
                if looks_like_token_segment(&decoded) { self.scrub(&decoded, "") } else { segment.to_string() }
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    fn protect_query(&mut self, query: &str) -> String {
        self.protect_pairs(query, true)
    }

    /// `from_url` marks values from a URL query or fragment, whose names make them credentials for the body-string
    /// pass; a form body's values are remembered like any other captured value. Only a secret-named pair's value is
    /// replaced: every other part stays byte for byte as sent, so the result still matches the original elsewhere.
    fn protect_pairs(&mut self, text: &str, from_url: bool) -> String {
        // A leading `?` isn't part of the first name (so `?code=1` still matches), but it was sent, so it's kept.
        let (prefix, text) = match text.strip_prefix('?') {
            Some(rest) => ("?", rest),
            None => ("", text),
        };
        let pairs = text
            .split('&')
            .map(|part| {
                let Some((raw_name, raw_value)) = part.split_once('=') else { return part.to_string() };
                let name = percent_decode(raw_name, true).unwrap_or_default();
                let value = percent_decode(raw_value, true).unwrap_or_default();
                if value.is_empty() || !is_secret_name(&name) {
                    return part.to_string();
                }
                let value = if from_url { self.scrub_url_field(&value, &name) } else { self.scrub(&value, &name) };
                format!("{raw_name}={value}")
            })
            .collect::<Vec<_>>()
            .join("&");
        format!("{prefix}{pairs}")
    }

    fn protect_fragment(&mut self, fragment: &str) -> String {
        fragment
            .split('&')
            .map(|part| {
                let Some(separator) = part.find('=').filter(|index| *index >= 1) else { return part.to_string() };
                let Some((name, value)) = parse_form(part).into_iter().next() else { return part.to_string() };
                let plain = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-');
                if !plain || !is_secret_name(&name) || value.is_empty() {
                    return part.to_string();
                }
                format!("{}{}", &part[..separator + 1], self.scrub_url_field(&value, &name))
            })
            .collect::<Vec<_>>()
            .join("&")
    }

    fn protect_header(&mut self, name: &str, value: &str) -> String {
        if value.is_empty() {
            return String::new();
        }
        let lower = name.to_ascii_lowercase();
        if lower == ":path" {
            return self.protect_url(value);
        }
        if NON_SECRET_HEADERS.contains(&lower.as_str()) {
            return value.to_string();
        }
        if lower == "cookie" || lower == "set-cookie" {
            let set = lower == "set-cookie";
            let mut protect_line = |line: &str| -> String {
                split_cookie_parts(line)
                    .into_iter()
                    .enumerate()
                    .map(|(index, part)| {
                        let Some(separator) = part.find('=').filter(|index| *index >= 1) else { return part.to_string() };
                        let cookie_name = part[..separator].trim();
                        let cookie_value = &part[separator + 1..];
                        if set && index > 0 && COOKIE_ATTRIBUTES.iter().any(|attr| attr.eq_ignore_ascii_case(cookie_name)) {
                            return part.to_string();
                        }
                        if cookie_value.is_empty() {
                            return part.to_string();
                        }
                        format!("{cookie_name}={}", self.scrub(cookie_value, ""))
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            return if set { value.split('\n').map(&mut protect_line).collect::<Vec<_>>().join("\n") } else { protect_line(value) };
        }
        if lower == "location" || lower == "referer" || lower == "referrer" {
            return self.protect_url(value);
        }
        if (lower == "authorization" || lower == "proxy-authorization")
            && let Some(index) = value.find(char::is_whitespace).filter(|index| *index > 0) {
                let scheme = &value[..index];
                let credential = value[index..].trim_start();
                if !credential.is_empty() {
                    return format!("{scheme} {}", self.scrub(credential, ""));
                }
            }
        if SECRET_HEADERS.contains(&lower.as_str()) || is_secret_name(&lower) {
            return self.scrub(value, "");
        }
        value.to_string()
    }

    fn protect_json(&mut self, value: Value, field: JsonField, field_name: &str) -> Value {
        match value {
            Value::Array(items) => {
                if field == JsonField::CodeListing {
                    return Value::Array(
                        items
                            .into_iter()
                            .map(|item| if item.is_string() { item } else { self.protect_json(item, JsonField::Secret, field_name) })
                            .collect(),
                    );
                }
                Value::Array(items.into_iter().map(|item| self.protect_json(item, field, field_name)).collect())
            }
            Value::Object(map) => {
                // DocC content never reaches nested objects: everything below a `code` object is secret.
                let inherited =
                    if field == JsonField::CodeListing || field == JsonField::CodeVoice { JsonField::Secret } else { field };
                let kind = map.get("type").cloned();
                Value::Object(
                    map.into_iter()
                        .map(|(key, item)| {
                            let child = json_field(&key, inherited, kind.as_ref(), &item);
                            let protected = self.protect_json(item, child, &key);
                            (key, protected)
                        })
                        .collect(),
                )
            }
            Value::Null => Value::Null,
            Value::String(text) if text.is_empty() => Value::String(text),
            other if field == JsonField::Open => other,
            Value::String(text) if field == JsonField::CodeVoice => Value::String(text),
            Value::String(text) => Value::String(self.scrub(&text, field_name)),
            // Booleans and tiny numbers (such as `{"code": 0}`) are masked in place without being harvested as
            // credentials that could match unrelated values elsewhere.
            Value::Bool(_) => Value::String(SENTINEL.to_string()),
            Value::Number(number) => {
                let text = number.to_string();
                if is_explicit_one_time_field(field_name) || text.len() >= MINIMUM_CODE_SUBSTRING_LENGTH {
                    Value::String(self.scrub(&text, field_name))
                } else {
                    Value::String(SENTINEL.to_string())
                }
            }
        }
    }

    fn protect_multipart(&mut self, body: &str, content_type: &str) -> Option<String> {
        let captures = BOUNDARY.captures(content_type)?;
        let boundary = captures.get(1).or_else(|| captures.get(2))?.as_str();
        let delimiter = format!("--{boundary}");
        let mut parts: Vec<String> = body.split(delimiter.as_str()).map(str::to_string).collect();
        if parts.len() < 3 {
            return None;
        }
        let last = parts.len() - 1;
        for part in parts.iter_mut().take(last).skip(1) {
            if !part.starts_with("\r\n") {
                return None;
            }
            let header_end = part.find("\r\n\r\n")?;
            if !part.ends_with("\r\n") {
                return None;
            }
            let headers = &part[2..header_end];
            let disposition =
                headers.split("\r\n").find(|line| line.to_ascii_lowercase().starts_with("content-disposition:"))?;
            if FILENAME.is_match(disposition) {
                return None;
            }
            let name = PART_NAME.captures(disposition)?.get(1)?.as_str().to_string();
            let value_start = header_end + 4;
            let value_end = part.len() - 2;
            if value_start > value_end {
                return None;
            }
            let value = part[value_start..value_end].to_string();
            if value.is_empty() || !is_secret_name(&name) {
                continue;
            }
            let replaced = format!("{}{}{}", &part[..value_start], self.scrub(&value, &name), &part[value_end..]);
            *part = replaced;
        }
        Some(parts.join(delimiter.as_str()))
    }
}

/// Only a DocC codeListing/codeVoice `code` value is content; every other secret-looking key stays secret.
fn json_field(key: &str, inherited: JsonField, kind: Option<&Value>, value: &Value) -> JsonField {
    if inherited == JsonField::Secret {
        return JsonField::Secret;
    }
    if !is_secret_name(key) {
        return inherited;
    }
    if key != "code" {
        return JsonField::Secret;
    }
    match kind.and_then(Value::as_str) {
        Some("codeListing") if value.is_array() => JsonField::CodeListing,
        Some("codeVoice") if value.is_string() => JsonField::CodeVoice,
        _ => JsonField::Secret,
    }
}

fn restore(value: &str) -> String {
    value.replace(SENTINEL, REDACTED)
}

fn has_scheme(text: &str) -> bool {
    match text.find(':') {
        Some(index) if index > 0 => {
            let scheme = &text[..index];
            scheme.as_bytes()[0].is_ascii_alphabetic()
                && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
        }
        _ => false,
    }
}

/// Splits a cookie line on `;` followed by optional whitespace.
fn split_cookie_parts(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = line;
    while let Some(index) = rest.find(';') {
        parts.push(&rest[..index]);
        rest = rest[index + 1..].trim_start();
    }
    parts.push(rest);
    parts
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, b)| match index {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Path segments that look like credentials: JWTs, long hex, and long high-entropy base64/base64url.
pub fn looks_like_token_segment(segment: &str) -> bool {
    if segment.len() < 24 || is_uuid(segment) || segment.contains("${") {
        return false;
    }
    if let Some(rest) = segment.strip_prefix("eyJ") {
        let parts: Vec<&str> = rest.split('.').collect();
        if parts.len() == 3
            && !parts[0].is_empty()
            && !parts[1].is_empty()
            && parts.iter().all(|part| part.bytes().all(is_word))
        {
            return true;
        }
    }
    if segment.len() >= 32 && segment.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    let body = segment.trim_end_matches('=');
    if segment.len() - body.len() > 2
        || body.is_empty()
        || !body.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'~' | b'+' | b'/' | b'-'))
    {
        return false;
    }
    // Slugs such as "how-to-install-the-extension" or "top-10-javascript-frameworks-to-learn-in-2026" are words, not
    // tokens.
    if is_slug(segment) {
        return false;
    }
    let distinct = segment.chars().collect::<HashSet<_>>().len();
    let digit = segment.bytes().any(|b| b.is_ascii_digit());
    let lower = segment.bytes().any(|b| b.is_ascii_lowercase());
    let upper = segment.bytes().any(|b| b.is_ascii_uppercase());
    distinct >= 12 && digit && (lower || upper) && ((lower && upper) || segment.len() >= 32)
}

const TOKEN_PREFIXES: &[&str] = &[
    "sk", "pk", "rk", "ak", "ghp", "gho", "ghu", "ghs", "ghr", "glpat", "xoxb", "xoxp", "xoxa", "xoxr", "xoxs", "xapp",
    "pat", "whsec", "tok", "pypi", "akia", "ya29", "eyj", "hvs", "sbp", "dapi", "dop", "doo",
];

// Top 300 lowercase English letter bigrams (covering >97% of dictionary-word bigrams), indexed by first byte - b'a'.
const COMMON_BIGRAMS: [&[u8]; 26] = [
    /* a */ b"bcdefghiklmnprstuvwxyz", /* b */ b"abeilorsu", /* c */ b"acehiklortuy", /* d */ b"adeilnoruy",
    /* e */ b"abcdefghilmnoprstuvwxy", /* f */ b"aefilortu", /* g */ b"aeghilnoruy", /* h */ b"aeilnortuy",
    /* i */ b"abcdefgklmnoprstuvz", /* j */ b"au", /* k */ b"aeil", /* l */ b"acdeilmnoptuvy",
    /* m */ b"abeimnopuy", /* n */ b"abcdefghiklmnoprstuvy", /* o */ b"abcdefgiklmnoprstuvwx", /* p */ b"aehiloprstuy",
    /* q */ b"u", /* r */ b"abcdefghiklmnoprstuvy", /* s */ b"acehiklmnopstuwy", /* t */ b"acehilorstuy",
    /* u */ b"abcdegilmnprst", /* v */ b"aeio", /* w */ b"aehio", /* x */ b"ait",
    /* y */ b"acdeglmnoprst", /* z */ b"aeo",
];

/// Lowercase word slugs with optional short numbers or simple unit/model words (`10`, `2026`, `256gb`, `oauth2`),
/// while rejecting random, hex, mixed-case, prefixed, and fixed-width grouped tokens.
fn is_slug(segment: &str) -> bool {
    let has_dash = segment.contains('-');
    let has_underscore = segment.contains('_');
    if has_dash == has_underscore {
        return false;
    }
    let separator = if has_dash { '-' } else { '_' };
    let parts: Vec<&str> = segment.split(separator).collect();
    // Fixed-width groups (such as `abcd-efgh-ijkl-mnop-qrst-uvwx-1234`) look like keys or recovery codes, not prose.
    if parts.len() < 3 || parts.iter().all(|part| part.len() == parts[0].len()) {
        return false;
    }
    if TOKEN_PREFIXES.contains(&parts[0])
        || matches!((parts[0], parts[1]), ("api" | "secret" | "access", "key") | ("github", "pat") | ("npm" | "auth", "token"))
    {
        return false;
    }
    let mut alpha_words = 0usize;
    let mut alpha_word_len: Option<usize> = None;
    let mut same_alpha_len = true;
    let mut digits = 0usize;
    let mut letters = 0usize;
    let mut total_bigrams = 0usize;
    let mut total_good = 0usize;
    let mut has_non_hex = false;
    for part in &parts {
        if part.is_empty() {
            return false;
        }
        let mut part_digits = 0usize;
        let mut part_letters = 0usize;
        let mut part_vowels = 0usize;
        let mut consonant_run = 0usize;
        let mut max_consonant_run = 0usize;
        for b in part.bytes() {
            if b.is_ascii_digit() {
                part_digits += 1;
                consonant_run = 0;
            } else if b.is_ascii_lowercase() {
                part_letters += 1;
                has_non_hex |= b > b'f';
                if matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y') {
                    part_vowels += 1;
                    consonant_run = 0;
                } else {
                    consonant_run += 1;
                    max_consonant_run = max_consonant_run.max(consonant_run);
                }
            } else {
                return false;
            }
        }
        digits += part_digits;
        letters += part_letters;
        if part_digits == 0 {
            if part.len() > 20 || (part.len() >= 6 && (part_vowels == 0 || max_consonant_run > 4)) {
                return false;
            }
            if part.len() >= 2 {
                let bigrams = part.len() - 1;
                let good = part
                    .as_bytes()
                    .windows(2)
                    .filter(|pair| COMMON_BIGRAMS[(pair[0] - b'a') as usize].contains(&pair[1]))
                    .count();
                if part.len() >= 6 && bigrams - good > 1 {
                    return false;
                }
                total_bigrams += bigrams;
                total_good += good;
                if part_vowels > 0 {
                    alpha_words += 1;
                    match alpha_word_len {
                        None => alpha_word_len = Some(part.len()),
                        Some(len) if len != part.len() => same_alpha_len = false,
                        Some(_) => {}
                    }
                }
            }
        } else if part_letters == 0 {
            if part.len() > 4 {
                return false;
            }
        } else {
            // Allow a single letter/digit boundary (`256gb`, `oauth2`, `m4`), not interleaved chunks (`a8f3`).
            let transitions =
                part.as_bytes().windows(2).filter(|pair| pair[0].is_ascii_digit() != pair[1].is_ascii_digit()).count();
            if part.len() > 8 || transitions != 1 {
                return false;
            }
        }
    }
    if same_alpha_len && alpha_words >= 2 && alpha_word_len.is_some_and(|len| len >= 5) {
        return false;
    }
    has_non_hex
        && alpha_words >= 2
        && alpha_words * 2 >= parts.len()
        && digits * 2 <= letters
        && total_bigrams > 0
        && total_good * 20 >= total_bigrams * 17
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// decodeURIComponent (strict: None on a malformed escape or invalid UTF-8), or form decoding with `plus`.
fn percent_decode(text: &str, plus: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let decoded = bytes.get(index + 1).and_then(|h| hex(*h)).zip(bytes.get(index + 2).and_then(|l| hex(*l)));
                match decoded {
                    Some((high, low)) => {
                        out.push(high * 16 + low);
                        index += 3;
                        continue;
                    }
                    None if plus => out.push(b'%'),
                    None => return None,
                }
            }
            b'+' if plus => out.push(b' '),
            other => out.push(other),
        }
        index += 1;
    }
    if plus { Some(String::from_utf8_lossy(&out).into_owned()) } else { String::from_utf8(out).ok() }
}

/// URLSearchParams parsing: `&`-separated pairs, `+` as space, percent-decoding, empty pairs skipped.
pub(crate) fn parse_form(text: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('?').unwrap_or(text);
    text.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name, true).unwrap_or_default(), percent_decode(value, true).unwrap_or_default())
        })
        .collect()
}

pub(crate) fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: &str, value: &str) -> Header {
        Header { name: name.into(), value: value.into() }
    }

    #[test]
    fn headers_scrub_credentials_and_cookies() {
        let mut redactor = SecretRedactor::new();
        let protected = redactor.protect_headers(&[
            header("Authorization", "Bearer abc.def.ghi-1234567890"),
            header("Cookie", "sid=s3cr3tvalue; theme=dark"),
            header("Set-Cookie", "sid=s3cr3tvalue; Path=/; HttpOnly\nother=1"),
            header("X-Api-Key", "k-123"),
            header("Content-Type", "application/json"),
            header("Access-Control-Allow-Credentials", "true"),
            header("Location", "https://x.test/cb?code=abc&state=ok"),
        ]);
        assert_eq!(protected[0].value, "Bearer [redacted]");
        assert_eq!(protected[1].value, "sid=[redacted]; theme=[redacted]");
        assert_eq!(protected[2].value, "sid=[redacted]; Path=/; HttpOnly\nother=[redacted]");
        assert_eq!(protected[3].value, "[redacted]");
        assert_eq!(protected[4].value, "application/json");
        assert_eq!(protected[5].value, "true");
        assert_eq!(protected[6].value, "https://x.test/cb?code=[redacted]&state=ok");
    }

    #[test]
    fn urls_scrub_query_path_tokens_and_fragments() {
        let mut redactor = SecretRedactor::new();
        assert_eq!(
            redactor.protect_url("https://api.test/v1/items?access_token=xyz&page=2#id_token=abc&tab=1"),
            "https://api.test/v1/items?access_token=[redacted]&page=2#id_token=[redacted]&tab=1"
        );
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl";
        assert_eq!(redactor.protect_url(&format!("https://x.test/reset/{jwt}/done")), "https://x.test/reset/[redacted]/done");
        assert_eq!(
            redactor.protect_url("https://x.test/docs/how-to-install-the-extension-now"),
            "https://x.test/docs/how-to-install-the-extension-now"
        );
        assert_eq!(redactor.protect_url("/relative?session=1"), "/relative?session=[redacted]");
    }

    #[test]
    fn query_and_form_pairs_keep_their_bytes_as_sent() {
        let mut redactor = SecretRedactor::new();
        for url in [
            "http://x.test/search?flag",
            "http://x.test/search?q=caf%E9",
            "http://x.test/search?from=2026-12-25T10:00:00Z&ids=1,2",
            "http://x.test/search?a=1&&b=two+words",
        ] {
            assert_eq!(redactor.protect_url(url), url);
        }
        assert_eq!(
            redactor.protect_url("http://x.test/s?q=caf%E9&token=abc%E9&flag&t=10:00"),
            "http://x.test/s?q=caf%E9&token=[redacted]&flag&t=10:00"
        );
        assert_eq!(
            redactor.protect_body("name=caf%E9&flag&password=p%40ss", Some("application/x-www-form-urlencoded")).unwrap(),
            "name=caf%E9&flag&password=[redacted]"
        );
        assert_eq!(redactor.protect_url("http://x.test/s??a=1&token=abc"), "http://x.test/s??a=1&token=[redacted]");
        assert_eq!(redactor.protect_url("http://x.test/s??code=123456&a=1"), "http://x.test/s??code=[redacted]&a=1");
        assert_eq!(
            redactor.protect_body("?code=123456&a=1", Some("application/x-www-form-urlencoded")).unwrap(),
            "?code=[redacted]&a=1"
        );
    }

    #[test]
    fn bodies_scrub_structured_fields() {
        let mut redactor = SecretRedactor::new();
        assert_eq!(
            redactor.protect_body(r#"{"user":"dax","password":"hunter2","nested":{"refresh_token":"r-1"},"n":1}"#, Some("application/json")).unwrap(),
            r#"{"user":"dax","password":"[redacted]","nested":{"refresh_token":"[redacted]"},"n":1}"#
        );
        assert_eq!(
            redactor.protect_body("user=dax&password=hunter2", Some("application/x-www-form-urlencoded")).unwrap(),
            "user=dax&password=[redacted]"
        );
        let multipart = "--b\r\nContent-Disposition: form-data; name=\"otp\"\r\n\r\n123456\r\n--b\r\nContent-Disposition: form-data; name=\"q\"\r\n\r\nhi\r\n--b--\r\n";
        assert_eq!(
            redactor.protect_body(multipart, Some("multipart/form-data; boundary=b")).unwrap(),
            multipart.replace("123456", "[redacted]")
        );
        assert!(redactor.protect_body("not json", Some("application/json")).is_none());
        assert!(redactor.protect_body("<html>", Some("text/html")).is_none());
        // DocC code listings are content, not secrets.
        assert_eq!(
            redactor.protect_body(r#"{"type":"codeListing","code":["let x = 1"]}"#, Some("application/json")).unwrap(),
            r#"{"type":"codeListing","code":["let x = 1"]}"#
        );
    }

    #[test]
    fn secret_terms_inside_ordinary_words_are_not_secret() {
        for name in [
            "authors", "author", "authority", "spotPrice", "footprint", "screenshotPath", "hotpink", "secretary", "sessions",
            "obsession", "possession",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
        for name in [
            "auth", "authToken", "userOtp", "otp_code", "totp", "OAuth", "authorization", "x-goog-authuser", "sessionId",
            "session_id", "JSESSIONID", "clientSecret", "client_secret", "csrftoken", "APIKey", "WWW-Authenticate",
            "userotp", "smsotp", "emailotp", "basicauth", "xauth", "usersession", "sessionStorage",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["userotp", "smsotp", "emailotp", "userOtp", "totp"] {
            assert!(is_one_time_field(name), "{name}");
        }
        let mut sessions = SecretRedactor::new();
        assert_eq!(
            sessions.protect_body(r#"{"sessions":[{"city":"Oslo"}]}"#, Some("application/json")).unwrap(),
            r#"{"sessions":[{"city":"Oslo"}]}"#
        );
        let mut redactor = SecretRedactor::new();
        let body = r#"{"authors":[{"id":3,"name":"Jane Doe"}],"spotPrice":5,"note":"5 of 15 items","userOtp":"4821"}"#;
        assert_eq!(
            redactor.protect_body(body, Some("application/json")).unwrap(),
            r#"{"authors":[{"id":3,"name":"Jane Doe"}],"spotPrice":5,"note":"5 of 15 items","userOtp":"[redacted]"}"#
        );
        assert_eq!(redactor.redact_text("5 of 15 items, code 4821"), "5 of 15 items, code [redacted]");
        assert_eq!(redactor.protect_url("/posts?author=jane"), "/posts?author=jane");
    }

    #[test]
    fn known_values_are_redacted_elsewhere() {
        let mut redactor = SecretRedactor::new();
        redactor.protect_headers(&[header("Authorization", "Bearer longsecretvalue123")]);
        redactor.protect_body(r#"{"otp":"4821"}"#, Some("application/json"));
        assert_eq!(redactor.redact_text("echo longsecretvalue123 and 4821"), "echo [redacted] and [redacted]");
        assert_eq!(redactor.redact_text("longsecretvalue123"), "[redacted]");
        redactor.protect_headers(&[header("X-Token", "short")]);
        assert_eq!(redactor.redact_text("a short word"), "a short word");
    }

    #[test]
    fn form_body_rejects_json_masquerading_as_urlencoded() {
        let mut redactor = SecretRedactor::new();
        assert!(
            redactor
                .protect_body(r#"{"username":["alice"],"password":["hunter2"]}"#, Some("application/x-www-form-urlencoded"))
                .is_none(),
            "JSON serialized under form MIME type must fail closed instead of leaking credentials"
        );
        assert_eq!(
            redactor
                .protect_body("username=alice&password=hunter2&note=hello+world", Some("application/x-www-form-urlencoded"))
                .unwrap(),
            "username=alice&password=[redacted]&note=hello+world"
        );
    }

    #[test]
    fn short_codes_and_non_credential_code_fields_do_not_scrub_unrelated_text() {
        let mut redactor = SecretRedactor::new();
        let body = r#"{"code":0,"country_code":"US","status_code":200,"error_code":"E1001","postal_code":"90210","has_password":true}"#;
        assert_eq!(
            redactor.protect_body(body, Some("application/json")).unwrap(),
            r#"{"code":"[redacted]","country_code":"[redacted]","status_code":"[redacted]","error_code":"[redacted]","postal_code":"[redacted]","has_password":"[redacted]"}"#
        );
        for short in [r#"{"code":"0"}"#, r#"{"code":"ok"}"#, r#"{"code":"US"}"#, r#"{"code":"200"}"#] {
            assert_eq!(redactor.protect_body(short, Some("application/json")).unwrap(), r#"{"code":"[redacted]"}"#);
        }
        let sample = "http://127.0.0.1:8000/orders?page=10&limit=100 USD SUSPENDED 200 ok E1001 90210 true 2026-10-01";
        assert_eq!(redactor.redact_known_substrings(sample, MINIMUM_KNOWN_SUBSTRING_LENGTH), sample);
        assert_eq!(redactor.redact_known_body_substrings(sample, 16), sample);
        // Numeric 0 and boolean true were never harvested, so even exact-match redact_text leaves them alone.
        let mut numeric = SecretRedactor::new();
        numeric.protect_body(r#"{"code":0,"has_password":true}"#, Some("application/json"));
        assert_eq!(numeric.redact_text("0"), "0");
        assert_eq!(numeric.redact_text("true"), "true");

        // Real OTPs (including `email_code`, `challenge_code`, and short explicit OTPs), short passwords, and OAuth
        // authorization codes are still redacted in place and elsewhere.
        let mut secrets = SecretRedactor::new();
        secrets.protect_body(
            r#"{"code":"492817","email_code":"319402","challenge_code":"804519","mfa_code":"7319","verification_code":"845210","password":"p@ss","auth_code":"4/0AX4XfWi6abcDEF789","authorizationCode":"269048"}"#,
            Some("application/json"),
        );
        secrets.protect_body(r#"{"code":654321,"password":"q9!","otp":"73","totp":84,"mfa_code":"51"}"#, Some("application/json"));
        assert_eq!(
            secrets.redact_known_substrings(
                "492817 319402 804519 7319 845210 p@ss 654321 4/0AX4XfWi6abcDEF789 269048 q9! 73 84 51",
                MINIMUM_KNOWN_SUBSTRING_LENGTH,
            ),
            "[redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted]"
        );
        assert_eq!(
            secrets.redact_known_body_substrings("echo 492817 319402 804519 269048 q9! 73 84 51 and 4/0AX4XfWi6abcDEF789", 16),
            "echo [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] [redacted] and [redacted]"
        );
        assert_eq!(secrets.redact_scalar(&serde_json::json!(84)), Value::String(REDACTED.into()));
    }

    #[test]
    fn url_slugs_with_digits_stay_readable_while_tokens_stay_masked() {
        for slug in [
            "how-to-install-the-extension-now",
            "top-ten-javascript-frameworks-to-learn-this-year",
            "top-10-javascript-frameworks-to-learn-in-2026",
            "iphone-16-pro-max-256gb",
            "iphone-16-pro-max-256gb-natural-titanium",
            "iphone-17-pro-max-256gb-desert-titanium",
            "2026-12-27-release-notes-for-version-2",
            "getting-started-with-oauth2-and-http3-in-rust",
            "macbook-pro-14-inch-m4-max-36gb-1tb-space-black",
            "best-4k-oled-gaming-monitors-under-500-dollars",
            "my_blog_post_about_rust_2024_edition_notes",
            // Standard UUIDs remain intentionally unmasked by `is_uuid`.
            "123e4567-e89b-12d3-a456-426614174000",
        ] {
            assert!(!looks_like_token_segment(slug), "slug masked as token: {slug}");
        }
        for token in [
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl",
            "0123456789abcdef0123456789abcdef",
            "01234567-89ab-cdef-0123-456789abcdef-9876",
            "deadbeef-cafe-babe-1234-567890abcdef-01",
            "dGhpc2lzYXNlY3JldHRva2VuMTIzNDU2",
            "AbCdEf-GhIjKl-123456-MnOpQr-7890",
            "a8f3-9k2m-x7q1-b4n6-c2p8-d5r9-e1t7",
            "ab12-cd34-ef56-gh78-ij90-kl12-mn34",
            "abcd-1234-efgh-5678-ijkl-9012-mnop",
            "abcd-efgh-ijkl-mnop-qrst-uvwx-1234",
            concat!("sk_", "live_51h7x9k2m4n6p8q0r2s4t6v8w0"),
            concat!("sk_", "test_abcdefghijklmnop1234567890"),
            concat!("sk-", "proj-abc123def456ghi789jkl012mno"),
            concat!("sk-", "proj-qexurvazpkyf-wojibntgdlhm-4829"),
            concat!("sk-", "proj-alpha-bravo-charlie-4829"),
            "proj-qexurvazpkyf-wojibntgdlhm-4829",
            "my-article-qexurvazpkyf-wojib-4829",
            "baxer-mipol-vunet-qazok-dorin-4829",
            concat!("gh", "p_abcdefghijklmnopqrstuvwxyz123456"),
            concat!("xox", "b-123456789012-1234567890123-abcdefghijklmnopqrstuvwx"),
            concat!("pat-", "na1-12345678-90ab-cdef-1234-567890abcdef"),
            "api-key-123456789012345678901234",
            "user-session-a1b2c3d4e5f6g7h8i9j0",
        ] {
            assert!(looks_like_token_segment(token), "token leaked: {token}");
        }
        let mut redactor = SecretRedactor::new();
        let slug = "top-10-javascript-frameworks-to-learn-in-2026";
        assert_eq!(redactor.protect_url(&format!("https://x.test/blog/{slug}")), format!("https://x.test/blog/{slug}"));
        assert_eq!(redactor.redact_known_body_substrings(slug, 16), slug);
        let synthetic = concat!("sk-", "proj-qexurvazpkyf-wojibntgdlhm-4829");
        assert_eq!(redactor.protect_url(&format!("https://x.test/v1/{synthetic}")), "https://x.test/v1/[redacted]");
        assert_eq!(redactor.redact_known_body_substrings(&format!("echo {synthetic}"), 16), "echo [redacted]");
    }
}
