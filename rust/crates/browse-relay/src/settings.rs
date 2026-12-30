//! The user's browse settings (cli/src/relay/user-settings.ts): the extension's options page owns them; the relay
//! reads and writes them through it (`settings.get`, `settings.set`). Environment variables on the relay override some.

use std::sync::OnceLock;

use browse_core::features_gen::SETTINGS;
pub use browse_core::features_gen::{AGENT_KEYS, LAB_ACTIONS, LAB_ARGS, LAB_TOOLS, LABS};
use serde_json::{Map, Value, json};

pub struct Spec {
    pub label: &'static str,
    pub values: &'static [&'static str],
    pub default: &'static str,
}

pub fn spec(key: &str) -> Option<Spec> {
    SETTINGS.iter().find(|s| s.id == key).map(|s| Spec { label: s.label, values: s.values, default: s.default })
}

pub const SECURITY_VARIABLES: [&str; 6] = [
    "OPENCODE_BROWSER_ALLOW_ALL_COOKIES",
    "OPENCODE_BROWSER_ALLOW_REMOTE_DRIVERS",
    "OPENCODE_BROWSER_ALLOW_FOREGROUND",
    "OPENCODE_BROWSER_ALLOW_ALL_STORAGE",
    "OPENCODE_BROWSER_ALLOW_FILE_URLS",
    "OPENCODE_BROWSER_UPDATE_CHECK",
];

/// A setting value as the tool shows it: idleMinutes is a number or "never", the rest strings.
fn shown(key: &str, raw: &str) -> Value {
    if key == "idleMinutes" { raw.parse::<u64>().map(Value::from).unwrap_or_else(|_| raw.into()) } else { raw.into() }
}

pub fn agent_window_override() -> Option<&'static str> {
    match std::env::var("OPENCODE_BROWSER_AGENT_WINDOW").ok()?.trim().to_lowercase().as_str() {
        "current" => Some("current"),
        "separate" => Some("separate"),
        _ => None,
    }
}

pub fn human_input_override() -> Option<bool> {
    let value = std::env::var("OPENCODE_BROWSER_HUMAN_INPUT").ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| !matches!(value.to_lowercase().as_str(), "0" | "false" | "off" | "no"))
}

/// Labs features the relay's environment turns on in every connected browser, whatever their options pages say:
/// OPENCODE_BROWSER_LABS, a comma-separated list of `LABS` names (any case) or `all`. Unknown names are left out.
pub fn labs_override() -> &'static [&'static str] {
    static CACHED: OnceLock<Vec<&'static str>> = OnceLock::new();
    CACHED.get_or_init(|| std::env::var("OPENCODE_BROWSER_LABS").map(|raw| parse_labs(&raw).0).unwrap_or_default())
}

/// Splits an OPENCODE_BROWSER_LABS value into the known Labs features it names, in `LABS` order, and the unknown names.
pub fn parse_labs(raw: &str) -> (Vec<&'static str>, Vec<String>) {
    let names: Vec<&str> = raw.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
    if names.iter().any(|n| n.eq_ignore_ascii_case("all")) {
        let unknown = names.iter().filter(|n| !n.eq_ignore_ascii_case("all") && !LABS.iter().any(|lab| lab.eq_ignore_ascii_case(n))).map(|n| n.to_string()).collect();
        return (LABS.to_vec(), unknown);
    }
    let known = LABS.iter().copied().filter(|lab| names.iter().any(|n| n.eq_ignore_ascii_case(lab))).collect();
    let unknown = names.iter().filter(|n| !LABS.iter().any(|lab| lab.eq_ignore_ascii_case(n))).map(|n| n.to_string()).collect();
    (known, unknown)
}

/// Logs the Labs environment once at start: what it turns on, and the names it ignores.
pub fn log_labs_override() {
    let Ok(raw) = std::env::var("OPENCODE_BROWSER_LABS") else { return };
    let (known, unknown) = parse_labs(&raw);
    if !known.is_empty() {
        crate::rlog!("settings.labs.env", labs = known.join(","));
    }
    if !unknown.is_empty() {
        crate::rlog!("settings.labs.env.unknown", ignored = unknown.join(","), known = LABS.join(","));
    }
}

/// The settings the relay's environment fixes: key -> (variable, value).
pub fn overrides() -> Vec<(&'static str, &'static str, String)> {
    let mut out = Vec::new();
    if let Some(window) = agent_window_override() {
        out.push(("window", "OPENCODE_BROWSER_AGENT_WINDOW", window.to_string()));
    }
    if let Some(human) = human_input_override() {
        out.push(("humanInput", "OPENCODE_BROWSER_HUMAN_INPUT", if human { "on" } else { "off" }.to_string()));
    }
    out
}

/// What the extension's status page shows as fixed by the relay (`relay.settings` overrides).
pub fn extension_overrides() -> Value {
    let mut map = Map::new();
    if let Some(window) = agent_window_override() {
        map.insert("agentWindow".into(), window.into());
    }
    if let Some(human) = human_input_override() {
        map.insert("humanInput".into(), if human { "on" } else { "off" }.into());
    }
    let labs = labs_override();
    if !labs.is_empty() {
        map.insert("labs".into(), json!(labs));
    }
    Value::Object(map)
}

/// Strictly parses requested changes into the setting's canonical strings; every problem at once.
pub fn parse_changes(input: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(object) = input.as_object() else { return Err("Pass the settings to change as an object, for example { \"grouping\": \"shared\" }.".into()) };
    let mut problems = Vec::new();
    let mut changes = Vec::new();
    for (key, raw) in object {
        if key == "autoUpdate" {
            problems.push("autoUpdate can't be read or changed here. The user changes it with `browse update --mode <on|notify|off>` or the extension's options page.".to_string());
            continue;
        }
        let Some(spec) = spec(key) else {
            problems.push(if ["allow", "security", "cookie", "foreground", "storage", "file"].iter().any(|w| key.to_lowercase().contains(w)) {
                format!("\"{key}\" is not a setting: security switches ({}) are set only in the relay's environment, never here.", SECURITY_VARIABLES.join(", "))
            } else {
                format!("Unknown setting \"{key}\". Settings: {}.", AGENT_KEYS.join(", "))
            });
            continue;
        };
        let value = match (key.as_str(), raw) {
            ("idleMinutes", Value::Number(n)) if n.as_u64() == Some(0) => Some("never".to_string()),
            ("idleMinutes", Value::String(s)) if s == "0" => Some("never".to_string()),
            ("idleMinutes", Value::Number(n)) => n.as_u64().map(|n| n.to_string()),
            (_, Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        match value.filter(|v| spec.values.contains(&v.as_str())) {
            Some(value) => changes.push((key.clone(), value)),
            None => problems.push(format!("{key} must be one of {} (got {raw}).", spec.values.join(", "))),
        }
    }
    if !problems.is_empty() {
        return Err(problems.join(" "));
    }
    if changes.is_empty() {
        return Err(format!("Nothing to change. Settings: {}.", AGENT_KEYS.join(", ")));
    }
    Ok(changes)
}

/// The extension's settings.get / settings.set answer, as canonical strings.
pub fn from_extension(answer: &Value) -> Result<Vec<(String, String)>, String> {
    let values = answer.get("settings").and_then(Value::as_object).ok_or("The extension answered settings without them")?;
    Ok(AGENT_KEYS
        .iter()
        .map(|key| {
            let s = spec(key).unwrap();
            let value = values.get(*key);
            let text = match (*key, value) {
                ("idleMinutes", Some(Value::Number(n))) if n.as_u64() == Some(0) => "never".to_string(),
                ("idleMinutes", Some(Value::Number(n))) => n.to_string(),
                // Only exactly "on" mutes; missing or unknown values fall back to the setting's default ("off").
                ("muteTabs", Some(Value::String(v))) if v == "on" => "on".to_string(),
                ("idleMinutes" | "muteTabs", _) => s.default.to_string(),
                (_, Some(Value::String(v))) => v.clone(),
                _ => s.default.to_string(),
            };
            (key.to_string(), text)
        })
        .collect())
}

/// Changes in the extension's terms (idleMinutes a number, 0 for never).
pub fn to_extension(changes: &[(String, String)]) -> Value {
    let mut map = Map::new();
    for (key, value) in changes {
        let wire = if key == "idleMinutes" {
            let minutes = if value == "never" {
                0
            } else {
                value.parse::<u64>().unwrap_or_else(|_| spec("idleMinutes").unwrap().default.parse::<u64>().unwrap_or(0))
            };
            json!(minutes)
        } else {
            json!(value)
        };
        map.insert(key.clone(), wire);
    }
    Value::Object(map)
}

fn lookup<'a>(settings: &'a [(String, String)], key: &str) -> &'a str {
    settings.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("")
}

/// Idle timeout parsed from canonical settings (`"never"` / `0` -> `None`).
pub fn idle_ttl(stored: &[(String, String)]) -> Option<std::time::Duration> {
    let minutes = lookup(stored, "idleMinutes").parse::<u64>().ok()?;
    (minutes > 0).then(|| std::time::Duration::from_secs(minutes.saturating_mul(60)))
}

pub fn report(stored: &[(String, String)]) -> Value {
    let fixed = overrides();
    let mut map = Map::new();
    for key in AGENT_KEYS {
        let spec = spec(key).unwrap();
        let value = lookup(stored, key);
        let over = fixed.iter().find(|(k, _, _)| *k == key);
        let mut entry = json!({
            "value": shown(key, value),
            "effective": shown(key, over.map(|(_, _, v)| v.as_str()).unwrap_or(value)),
            "allowed": spec.values.iter().map(|v| shown(key, v)).collect::<Vec<_>>(),
            "description": spec.label,
        });
        if let Some((_, variable, _)) = over {
            entry["overriddenBy"] = (*variable).into();
        }
        map.insert(key.into(), entry);
    }
    Value::Object(map)
}

pub fn security_note() -> String {
    format!("Security switches ({}) are environment-only and can't be read or changed here.", SECURITY_VARIABLES.join(", "))
}

pub fn describe_changes(before: &[(String, String)], after: &[(String, String)], requested: &[(String, String)]) -> Value {
    let fixed = overrides();
    let (mut changed, mut unchanged, mut overridden, mut lines) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (key, value) in requested {
        if let Some((_, variable, effective)) = fixed.iter().find(|(k, _, _)| k == key) {
            overridden.push(json!({ "key": key, "requested": shown(key, value), "variable": variable, "effective": shown(key, effective) }));
            lines.push(format!("Not changed: {key} is fixed to {effective} by {variable} in the relay's environment, so this setting has no effect. Tell the user; to change it they remove or edit {variable} where opencode starts, then restart the relay."));
        } else if lookup(before, key) == lookup(after, key) {
            unchanged.push(key.clone());
        } else {
            changed.push(json!({ "key": key, "from": shown(key, lookup(before, key)), "to": shown(key, lookup(after, key)) }));
        }
    }
    if !changed.is_empty() {
        let text = changed.iter().map(|c| format!("{} from {} to {}", c["key"].as_str().unwrap_or(""), c["from"], c["to"])).collect::<Vec<_>>().join(", ");
        lines.insert(0, format!("Changed {}. Tell the user what you changed; they can change it back on the extension's options page.", text.replace('"', "")));
    }
    if !unchanged.is_empty() {
        let text = unchanged.iter().map(|k| format!("{k} is {}", lookup(after, k))).collect::<Vec<_>>().join(", ");
        lines.push(format!("Already set: {text}."));
    }
    json!({ "changed": changed, "unchanged": unchanged, "overridden": overridden, "settings": report(after), "message": lines.join(" ") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strictly() {
        let changes = parse_changes(&json!({ "grouping": "session", "idleMinutes": 0 })).unwrap();
        assert_eq!(changes, vec![("grouping".to_string(), "session".to_string()), ("idleMinutes".to_string(), "never".to_string())]);
        assert!(parse_changes(&json!({ "grouping": "x" })).is_err());
        assert!(parse_changes(&json!({ "allowCookies": true })).unwrap_err().contains("security"));
        assert_eq!(to_extension(&changes), json!({ "grouping": "session", "idleMinutes": 0 }));
        let toggles = parse_changes(&json!({ "groupCollapse": "auto", "muteTabs": "on" })).unwrap();
        assert_eq!(toggles, vec![("groupCollapse".to_string(), "auto".to_string()), ("muteTabs".to_string(), "on".to_string())]);
        assert_eq!(to_extension(&toggles), json!({ "groupCollapse": "auto", "muteTabs": "on" }));
        assert!(parse_changes(&json!({ "groupCollapse": "on" })).unwrap_err().contains("auto, off"));
        assert!(parse_changes(&json!({ "muteTabs": "sometimes" })).unwrap_err().contains("on, off"));
    }

    #[test]
    fn round_trips_every_setting() {
        let answer = json!({ "settings": { "window": "separate", "grouping": "session", "groupCollapse": "off", "idleMinutes": 0, "humanInput": "off", "muteTabs": "on", "handoffNotifications": "always" } });
        let stored = from_extension(&answer).unwrap();
        assert_eq!(
            stored,
            vec![
                ("window".to_string(), "separate".to_string()),
                ("grouping".to_string(), "session".to_string()),
                ("groupCollapse".to_string(), "off".to_string()),
                ("idleMinutes".to_string(), "never".to_string()),
                ("humanInput".to_string(), "off".to_string()),
                ("muteTabs".to_string(), "on".to_string()),
                ("handoffNotifications".to_string(), "always".to_string()),
            ]
        );
        assert_eq!(to_extension(&stored), answer["settings"]);
        let reported = report(&stored);
        for (key, value) in &stored {
            assert_eq!(reported[key]["value"], shown(key, value), "{key} reports its value");
        }
        assert_eq!(reported["groupCollapse"]["allowed"], json!(["auto", "off"]));
        assert_eq!(reported["muteTabs"]["allowed"], json!(["on", "off"]));
    }

    #[test]
    fn defaults_what_an_older_extension_does_not_send() {
        let stored = from_extension(&json!({ "settings": { "window": "current", "grouping": "shared", "idleMinutes": 10, "humanInput": "on", "handoffNotifications": "recording" } })).unwrap();
        assert_eq!(lookup(&stored, "groupCollapse"), "auto");
        assert_eq!(lookup(&stored, "muteTabs"), "off", "muteTabs defaults off, though on is listed first");
        // Only exactly "on" mutes; any other value the extension might send reads as off, as in the extension.
        let odd = from_extension(&json!({ "settings": { "muteTabs": "sometimes" } })).unwrap();
        assert_eq!(lookup(&odd, "muteTabs"), "off", "only on is on");
    }

    #[test]
    fn empty_extension_settings_use_spec_defaults() {
        let stored = from_extension(&json!({ "settings": {} })).unwrap();
        let expected: Vec<(String, String)> = SETTINGS.iter().map(|s| (s.id.to_string(), s.default.to_string())).collect();
        assert_eq!(stored, expected);
        assert_eq!(lookup(&stored, "idleMinutes"), "10");
        assert_eq!(lookup(&stored, "muteTabs"), "off");
        assert_ne!(spec("muteTabs").unwrap().default, spec("muteTabs").unwrap().values[0]);
    }

    #[test]
    fn parses_the_labs_environment() {
        assert_eq!(parse_labs("hold, staleSnapshot,inputframe,,pageInResults"), (vec!["hold", "staleSnapshot", "inputFrame", "pageInResults"], vec![]));
        assert_eq!(parse_labs("pdf,nope"), (vec!["pdf"], vec!["nope".to_string()]));
        assert_eq!(parse_labs("ALL,typo"), (LABS.to_vec(), vec!["typo".to_string()]));
        assert_eq!(parse_labs(" "), (vec![], vec![]));
    }
}
