//! The user's browse settings (cli/src/relay/user-settings.ts): the extension's options page owns them; the relay
//! reads and writes them through it (`settings.get`, `settings.set`). Environment variables on the relay override some.

use serde_json::{Map, Value, json};

pub const AGENT_KEYS: [&str; 7] = ["window", "grouping", "groupCollapse", "idleMinutes", "humanInput", "muteTabs", "handoffNotifications"];

/// Labs features: off unless the user turns them on in the extension's options page (the `labs` of its `settings`
/// event) or the relay's environment does (OPENCODE_BROWSER_LABS). Their tools are left out of tool lists, and refuse, while off in every connected browser. `staleSnapshot`
/// has no tool or argument: with it on, a page tool that refuses a stale ref also returns a fresh snapshot. Nor has
/// `pageInResults`: with it on, navigate and the input tools return `page`, and target errors end with the outline. Nor
/// has `keyLayouts`: with it on, typing sends Cyrillic and Greek letters as keys on their layout's keys.
pub const LABS: [&str; 8] = ["pdf", "hold", "staleSnapshot", "restrictTabs", "inputFrame", "pageInResults", "keyLayouts", "shiftEnter"];

/// Labs features that add an argument to a tool rather than a tool: (tool, argument, lab). Tool lists leave the
/// argument out while the lab is off in every connected browser, and the tool refuses it.
pub const LAB_ARGS: [(&str, &str, &str); 8] = [
    ("click", "hold", "hold"),
    ("type", "shiftEnter", "shiftEnter"),
    ("click", "frame", "inputFrame"),
    ("fill", "frame", "inputFrame"),
    ("type", "frame", "inputFrame"),
    ("press", "frame", "inputFrame"),
    ("select", "frame", "inputFrame"),
    ("hover", "frame", "inputFrame"),
];

/// Labs features that add an `action` to a tool: (tool, action, lab). Tool lists leave the action out of the enum, and
/// the tool description's paragraph that starts with it, while the lab is off in every connected browser; the tool
/// refuses it.
pub const LAB_ACTIONS: [(&str, &str, &str); 1] = [("tabs", "restrict", "restrictTabs")];

pub struct Spec {
    pub label: &'static str,
    pub values: &'static [&'static str],
}

pub fn spec(key: &str) -> Option<Spec> {
    Some(match key {
        "window" => Spec { label: "Where agents open their tabs (current: the user's window; separate: an unfocused window of their own)", values: &["current", "separate"] },
        "grouping" => Spec { label: "How agent tabs are grouped (one shared group, one group per agent group label, or none)", values: &["shared", "session", "none"] },
        "groupCollapse" => Spec { label: "Whether browse collapses agent groups by itself (auto: fold them away unless the user is on one; off: leave each group as the user set it)", values: &["auto", "off"] },
        "idleMinutes" => Spec { label: "Close agent tabs untouched for this many minutes", values: &["10", "30", "60", "never"] },
        "humanInput" => Spec { label: "Human-like input (off is faster, but easier for sites to flag)", values: &["on", "off"] },
        "muteTabs" => Spec { label: "Mute the tabs agents open (on keeps them quiet)", values: &["on", "off"] },
        "handoffNotifications" => Spec { label: "System notification on a handoff (only while recorded, or every handoff)", values: &["recording", "always"] },
        _ => return None,
    })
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
pub fn labs_override() -> Vec<&'static str> {
    std::env::var("OPENCODE_BROWSER_LABS").map(|raw| parse_labs(&raw).0).unwrap_or_default()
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
        map.insert("labs".into(), labs.into());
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
            let value = values.get(*key);
            let text = match (*key, value) {
                ("idleMinutes", Some(Value::Number(n))) if n.as_u64() == Some(0) => "never".to_string(),
                ("idleMinutes", Some(Value::Number(n))) => n.to_string(),
                ("idleMinutes", _) => "10".to_string(),
                // Only exactly "on" mutes. An older extension doesn't send muteTabs at all, and its default is off,
                // not its first listed value; the same goes for a value this relay doesn't know.
                ("muteTabs", Some(Value::String(s))) if s == "on" => "on".to_string(),
                ("muteTabs", _) => "off".to_string(),
                (_, Some(Value::String(s))) => s.clone(),
                _ => spec(key).unwrap().values[0].to_string(),
            };
            (key.to_string(), text)
        })
        .collect())
}

/// Changes in the extension's terms (idleMinutes a number, 0 for never).
pub fn to_extension(changes: &[(String, String)]) -> Value {
    let mut map = Map::new();
    for (key, value) in changes {
        let wire = if key == "idleMinutes" { json!(if value == "never" { 0 } else { value.parse::<u64>().unwrap_or(10) }) } else { json!(value) };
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
    fn parses_the_labs_environment() {
        assert_eq!(parse_labs("hold, staleSnapshot,inputframe,,pageInResults"), (vec!["hold", "staleSnapshot", "inputFrame", "pageInResults"], vec![]));
        assert_eq!(parse_labs("pdf,nope"), (vec!["pdf"], vec!["nope".to_string()]));
        assert_eq!(parse_labs("ALL,typo"), (LABS.to_vec(), vec!["typo".to_string()]));
        assert_eq!(parse_labs(" "), (vec![], vec![]));
    }
}
