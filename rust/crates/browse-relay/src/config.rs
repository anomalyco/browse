//! Relay-wide configuration in `config.json` (`Paths::relay_config`), shared by the relay and CLI:
//! - `hostname`: where the relay listens (`127.0.0.1` or `0.0.0.0`).
//! - `preferredBrowser`: the browser id or name to require when opening a tab without a `browser` argument.

use std::io::ErrorKind;

use anyhow::bail;
use serde_json::{Value, json};

use crate::paths::{Paths, read_json, write_private_json};

/// Where the relay listens (`127.0.0.1` unless `config.json` sets `0.0.0.0`).
pub fn read_hostname(paths: &Paths) -> String {
    match read_json::<Value>(&paths.relay_config())
        .and_then(|v| v["hostname"].as_str().map(|s| s.trim().to_string()))
        .as_deref()
    {
        Some("0.0.0.0") => "0.0.0.0".into(),
        _ => "127.0.0.1".into(),
    }
}

/// The browser id of an OpenCode Desktop session's in-app browser, the name it shows, and its keys' prefix.
pub const IN_APP: &str = "in-app";
pub const IN_APP_NAME: &str = "OpenCode Desktop (in-app)";
pub const IN_APP_KEY: &str = "driver:in-app";
pub const IN_APP_NOT_PREFERRED: &str =
    "\"in-app\" is scoped to OpenCode Desktop sessions and cannot be set as the relay-wide preferredBrowser; use Desktop's setting instead.";

/// Whether `name` is reserved for the in-app browser, which no external browser may answer to.
pub fn is_reserved_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == IN_APP || lower.eq_ignore_ascii_case(IN_APP_NAME) || lower.starts_with(IN_APP_KEY)
}

/// The preferred browser id or name from `config.json`, or `None` when unset (or a reserved name).
pub fn read_preferred_browser(paths: &Paths) -> Option<String> {
    normalize_preferred_browser(read_json::<Value>(&paths.relay_config())?["preferredBrowser"].as_str()).filter(|name| !is_reserved_name(name))
}

/// Whether a value asks to clear the preferred browser.
pub fn is_clear_preferred(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "" | "none" | "clear" | "default" | "unset")
}

/// Normalizes a preferred browser value: trims whitespace and recognizes requests to clear it.
pub fn normalize_preferred_browser(browser: Option<&str>) -> Option<String> {
    browser.map(str::trim).filter(|s| !is_clear_preferred(s)).map(str::to_owned)
}

/// Loads `config.json` as a JSON object for read-modify-write updates: missing or blank files start empty, while
/// unreadable or malformed existing files fail instead of silently wiping other settings like `hostname`.
fn load_config_object(paths: &Paths) -> anyhow::Result<Value> {
    let file = paths.relay_config();
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(json!({})),
        Err(error) => return Err(error.into()),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|error| anyhow::anyhow!("{} is not valid JSON: {error}", file.display()))?;
    if !parsed.is_object() {
        bail!("{} must contain a JSON object", file.display());
    }
    Ok(parsed)
}

/// Persists `hostname` in `config.json`, preserving all other keys.
pub fn write_hostname(paths: &Paths, hostname: &str) -> anyhow::Result<()> {
    let file = paths.relay_config();
    let mut config = load_config_object(paths)?;
    if let Some(map) = config.as_object_mut() {
        map.insert("hostname".into(), json!(hostname));
    }
    write_private_json(&file, &config)?;
    Ok(())
}

/// Persists `preferredBrowser` in `config.json` (removing the key when `None`), preserving all other keys.
pub fn write_preferred_browser(paths: &Paths, browser: Option<&str>) -> anyhow::Result<Option<String>> {
    let file = paths.relay_config();
    let mut config = load_config_object(paths)?;
    let normalized = normalize_preferred_browser(browser);
    if normalized.as_deref().is_some_and(is_reserved_name) {
        bail!(IN_APP_NOT_PREFERRED);
    }
    if let Some(map) = config.as_object_mut() {
        match &normalized {
            Some(value) => {
                map.insert("preferredBrowser".into(), json!(value));
            }
            None => {
                map.remove("preferredBrowser");
            }
        }
    }
    write_private_json(&file, &config)?;
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(name: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!("browse-config-{name}-{}", browse_core::rand::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        Paths::rooted(dir)
    }

    #[test]
    fn preferred_browser_round_trips_and_preserves_hostname() {
        let paths = temp_paths("roundtrip");
        assert_eq!(read_preferred_browser(&paths), None);
        assert_eq!(read_hostname(&paths), "127.0.0.1");

        write_hostname(&paths, "0.0.0.0").unwrap();
        assert_eq!(read_hostname(&paths), "0.0.0.0");

        let saved = write_preferred_browser(&paths, Some("  brave-laptop  ")).unwrap();
        assert_eq!(saved.as_deref(), Some("brave-laptop"));
        assert_eq!(read_preferred_browser(&paths).as_deref(), Some("brave-laptop"));
        assert_eq!(read_hostname(&paths), "0.0.0.0", "hostname is preserved");

        let cleared = write_preferred_browser(&paths, None).unwrap();
        assert_eq!(cleared, None);
        assert_eq!(read_preferred_browser(&paths), None);
        assert_eq!(read_hostname(&paths), "0.0.0.0", "hostname stays after clearing preferredBrowser");

        let blank = write_preferred_browser(&paths, Some("   ")).unwrap();
        assert_eq!(blank, None);
        assert_eq!(read_preferred_browser(&paths), None);

        let _ = std::fs::remove_dir_all(&paths.config);
    }

    #[test]
    fn refuses_to_clobber_corrupt_or_non_object_config_json() {
        let paths = temp_paths("corrupt");
        let file = paths.relay_config();
        std::fs::write(&file, "{ \"hostname\": \"0.0.0.0\", invalid").unwrap();
        assert!(write_preferred_browser(&paths, Some("brave")).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ \"hostname\": \"0.0.0.0\", invalid");

        std::fs::write(&file, "[]").unwrap();
        assert!(write_preferred_browser(&paths, Some("brave")).is_err());
        assert!(write_hostname(&paths, "127.0.0.1").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[]");

        let _ = std::fs::remove_dir_all(&paths.config);
    }

    #[test]
    fn legacy_clear_values_on_disk_leave_the_browser_unpinned() {
        let paths = temp_paths("legacy-clear");
        for value in ["none", " CLEAR ", "Default", "unset"] {
            write_private_json(&paths.relay_config(), &json!({ "preferredBrowser": value })).unwrap();
            assert_eq!(read_preferred_browser(&paths), None, "{value}");
        }
        let _ = std::fs::remove_dir_all(&paths.config);
    }

    #[test]
    fn clear_keywords_are_recognized_case_insensitively() {
        for word in ["", " ", "none", "None", "CLEAR", "default", "unset"] {
            assert!(is_clear_preferred(word), "{word:?} should clear");
        }
        for word in ["chrome", "brave-laptop", "firefox"] {
            assert!(!is_clear_preferred(word), "{word:?} should not clear");
        }
    }
}