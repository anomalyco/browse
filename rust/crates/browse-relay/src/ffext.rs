//! Authenticated Firefox WebExtension driver registration and revocation.
//!
//! After `handshake::run_route(..., Route::FirefoxWebExt)` verifies the extension's pairing proof,
//! it hands the WebSocket transport here to register a `DriverEntry` (`protocol = "firefox-webext"`)
//! alongside `cdp-extension` links and `webdriver-bidi` drivers.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use browse_core::BrowserDriver;
use browse_ffext::{FfExtBrowserDriver, FfExtTransport, HelloInfo};
use serde_json::{Value, json};

use crate::pairing::{self, BrowserPairing};
use crate::protocol::{FIREFOX_EXTENSION_ROUTE, str_field};
use crate::relay::{DriverEntry, Relay};
use crate::rlog;

pub const KEY_PREFIX: &str = "driver:ffext:";

static TRANSPORTS: LazyLock<Mutex<HashMap<String, Weak<FfExtTransport>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn driver_key(profile_id: &str) -> String {
    format!("{KEY_PREFIX}{profile_id}")
}

pub fn profile_key(key: &str) -> Option<&str> {
    key.strip_prefix(KEY_PREFIX)
}

fn remember_transport(key: &str, transport: &Arc<FfExtTransport>) {
    let mut map = TRANSPORTS.lock().unwrap_or_else(|p| p.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(key.to_string(), Arc::downgrade(transport));
}

fn close_transport(key: &str, code: u16, reason: &str) {
    let transport = TRANSPORTS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(key)
        .and_then(|weak| weak.upgrade());
    if let Some(transport) = transport {
        transport.close(code, reason);
    }
}

/// Registers an authenticated Firefox WebExtension connection as a direct driver, replacing any
/// prior connection for the same `profile_id`.
pub async fn register(
    relay: &Arc<Relay>,
    transport: Arc<FfExtTransport>,
    hello: &Value,
    profile_id: String,
    name: String,
    local: bool,
) -> anyhow::Result<Arc<DriverEntry>> {
    let params = &hello["params"];
    let browser = str_field(params, "browser")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("Firefox")
        .to_string();
    let browser_version = str_field(params, "browserVersion")
        .or_else(|| str_field(params, "version"))
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let key = driver_key(&profile_id);

    let existing = relay.st().drivers.iter().find(|d| d.key == key).cloned();
    if let Some(existing) = existing {
        close_transport(&key, 4001, "Extension replaced");
        relay.disconnect_driver(&existing, false).await;
    }

    let version = (!browser_version.is_empty()).then_some(browser_version.clone());
    let driver = FfExtBrowserDriver::from_transport(transport.clone(), HelloInfo { browser, version: browser_version });
    let driver_trait: Arc<dyn BrowserDriver> = driver;
    let endpoint = Some(format!("ws://127.0.0.1:{}{FIREFOX_EXTENSION_ROUTE}", relay.port));
    let entry = relay.register_driver(driver_trait, key.clone(), name, version, endpoint, local).await?;
    remember_transport(&key, &transport);

    let paths = relay.paths.clone();
    let id = entry.id.clone();
    let display_name = entry.name.clone();
    let _ = tokio::task::spawn_blocking(move || pairing::touch_browser_pairing(&paths, &profile_id, &id, &display_name)).await;

    transport.send_raw(&json!({
        "type": "event",
        "event": "relay.ready",
        "params": {
            "browserId": entry.id,
            "browserName": entry.name,
        }
    }));
    Ok(entry)
}

/// Drops a connected Firefox WebExtension driver when its pairing is revoked via `POST /extension/revoke`.
pub async fn revoke(relay: &Arc<Relay>, key_or_profile: &str) -> bool {
    let prefixed = driver_key(key_or_profile);
    let matches: Vec<Arc<DriverEntry>> = relay
        .st()
        .drivers
        .iter()
        .filter(|d| d.protocol == "firefox-webext" && (d.key == prefixed || d.key == key_or_profile))
        .cloned()
        .collect();
    if matches.is_empty() {
        return false;
    }
    for entry in matches {
        rlog!("extension.revoked", browser = entry.id.clone());
        close_transport(&entry.key, 4006, "Pairing revoked: run `pair` and enter the code to pair again");
        relay.disconnect_driver(&entry, false).await;
    }
    true
}

/// Drops any connected Firefox WebExtension drivers whose `profileId` is no longer in `browser-tokens.json`.
pub async fn drop_revoked(relay: &Arc<Relay>, pairings: &BTreeMap<String, BrowserPairing>) {
    let revoked: Vec<Arc<DriverEntry>> = relay
        .st()
        .drivers
        .iter()
        .filter(|d| d.protocol == "firefox-webext")
        .filter(|d| profile_key(&d.key).is_some_and(|profile| !pairings.contains_key(profile)))
        .cloned()
        .collect();
    for entry in revoked {
        rlog!("extension.revoked", browser = entry.id.clone());
        close_transport(&entry.key, 4006, "Pairing revoked: run `pair` and enter the code to pair again");
        relay.disconnect_driver(&entry, false).await;
    }
}