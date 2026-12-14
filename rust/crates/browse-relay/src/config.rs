//! Relay-wide configuration in `config.json` (`Paths::relay_config`), shared by the relay and CLI:
//! - `hostname`: where the relay listens (`127.0.0.1` or `0.0.0.0`).
//! - `preferredBrowser`: browser id or name that receives unnamed new tabs whenever it is connected,
//!   falling back to another connected browser while offline and returning automatically on reconnect.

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

/// The preferred browser id or name from `config.json`, or `None` when unset.
pub fn read_preferred_browser(paths: &Paths) -> Option<String> {
    read_json::<Value>(&paths.relay_config())?
        .get("preferredBrowser")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Whether a CLI value asks to clear the preferred browser.
pub fn is_clear_preferred(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "" | "none" | "clear" | "default" | "unset")
}

/// Normalizes a preferred browser value: trims whitespace and turns blank/clear values into `None`.
pub fn normalize_preferred_browser(browser: Option<&str>) -> Option<String> {
    browser.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Persists `preferredBrowser` in `config.json` (removing the key when `None`), preserving all other keys.
pub fn write_preferred_browser(paths: &Paths, browser: Option<&str>) -> anyhow::Result<Option<String>> {
    let file = paths.relay_config();
    let mut config = read_json::<Value>(&file).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let normalized = normalize_preferred_browser(browser);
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

        write_private_json(&paths.relay_config(), &json!({ "hostname": "0.0.0.0" })).unwrap();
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
    fn clear_keywords_are_recognized_case_insensitively() {
        for word in ["", " ", "none", "None", "CLEAR", "default", "unset"] {
            assert!(is_clear_preferred(word), "{word:?} should clear");
        }
        for word in ["chrome", "brave-laptop", "firefox"] {
            assert!(!is_clear_preferred(word), "{word:?} should not clear");
        }
    }
}