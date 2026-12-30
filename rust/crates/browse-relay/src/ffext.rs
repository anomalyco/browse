//! Authenticated Firefox WebExtension driver registration and revocation.
//!
//! After `handshake::run_route(..., Route::FirefoxWebExt)` verifies the extension's pairing proof,
//! it hands the WebSocket transport here to register a `DriverEntry` (`protocol = "firefox-webext"`)
//! alongside `cdp-extension` links and `webdriver-bidi` drivers.

use std::collections::BTreeMap;
use std::sync::Arc;

use browse_core::BrowserDriver;
use browse_ffext::{FfExtBrowserDriver, FfExtTransport, HelloInfo};
use serde_json::{Value, json};

use crate::pairing::{self, BrowserPairing};
use crate::protocol::{
    CAPABILITY_FFEXT_HELPERS, CLOSE_INCOMPATIBLE, CLOSE_PAIRING_FAILED, CLOSE_REPLACED,
    CLOSE_USER_DISCONNECT, FIREFOX_EXTENSION_ROUTE, str_field,
};
use crate::relay::{DriverEntry, Relay};
use crate::rlog;

pub const KEY_PREFIX: &str = "driver:ffext:";

pub fn driver_key(profile_id: &str) -> String {
    format!("{KEY_PREFIX}{profile_id}")
}

pub fn profile_key(key: &str) -> Option<&str> {
    key.strip_prefix(KEY_PREFIX)
}

fn profile_lock(relay: &Relay, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    relay
        .ffext_profile_locks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn remember_transport(relay: &Relay, reg_id: u64, transport: &Arc<FfExtTransport>) {
    let mut map = relay.ffext_transports.lock().unwrap_or_else(|p| p.into_inner());
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(reg_id, Arc::downgrade(transport));
}

fn take_bound_transport(relay: &Relay, reg_id: u64) -> Option<Arc<FfExtTransport>> {
    let mut map = relay.ffext_transports.lock().unwrap_or_else(|p| p.into_inner());
    map.remove(&reg_id).and_then(|weak| weak.upgrade())
}

fn close_bound_transport(relay: &Relay, reg_id: u64, code: u16, reason: &str) {
    if let Some(transport) = take_bound_transport(relay, reg_id) {
        transport.close(code, reason);
    }
}

/// Closes ONLY the transport bound to this exact `DriverEntry` under the profile lock with close code 4007,
/// so a stale disconnect can never terminate a replacement connection for the same profile.
pub async fn close_for_user_disconnect(relay: &Relay, entry: &DriverEntry) {
    let lock = profile_lock(relay, &entry.key);
    let _guard = lock.lock().await;
    close_bound_transport(relay, entry.reg_id, CLOSE_USER_DISCONNECT, "Disconnected by user");
}

fn has_compatible_helpers(params: &Value) -> bool {
    params
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some(CAPABILITY_FFEXT_HELPERS)))
}

/// Registers an authenticated Firefox WebExtension connection as a direct driver, serializing
/// replacement per profile so concurrent reconnects cannot race or clobber transport bindings.
pub async fn register(
    relay: &Arc<Relay>,
    transport: Arc<FfExtTransport>,
    hello: &Value,
    profile_id: String,
    name: String,
    local: bool,
) -> anyhow::Result<Arc<DriverEntry>> {
    let params = &hello["params"];
    if !has_compatible_helpers(params) {
        transport.close(CLOSE_INCOMPATIBLE, "Extension helper bundle incompatible: update the Firefox extension");
        anyhow::bail!("Firefox extension missing required helper capability {CAPABILITY_FFEXT_HELPERS}");
    }

    let browser = str_field(params, "browser")
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("Firefox")
        .to_string();
    let browser_version = str_field(params, "browserVersion")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("")
        .to_string();
    let key = driver_key(&profile_id);

    let lock = profile_lock(relay, &key);
    let _guard = lock.lock().await;

    let existing = relay.st().drivers.iter().find(|d| d.key == key).cloned();
    if let Some(existing) = existing {
        close_bound_transport(relay, existing.reg_id, CLOSE_REPLACED, "Extension replaced");
        relay.disconnect_driver_after_transport_close(&existing, false).await;
    }

    let version = (!browser_version.is_empty()).then_some(browser_version.clone());
    let driver = FfExtBrowserDriver::from_transport(transport.clone(), HelloInfo { browser, version: browser_version });
    let driver_trait: Arc<dyn BrowserDriver> = driver;
    let endpoint = Some(format!("ws://127.0.0.1:{}{FIREFOX_EXTENSION_ROUTE}", relay.port));
    let events = driver_trait.events();
    let entry = relay
        .register_driver_inner(driver_trait, events, key.clone(), name, version, endpoint, local, crate::relay::DriverKind::FirefoxWebExt, |_| Ok(()))
        .await?;
    remember_transport(relay, entry.reg_id, &transport);

    let paths = relay.paths.clone();
    let id = entry.id.clone();
    let display_name = entry.name.clone();
    let _ = tokio::task::spawn_blocking(move || {
        pairing::touch_browser_pairing_for_driver(&paths, &profile_id, &id, &display_name, Some("firefox-webext"))
    })
    .await;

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
        let lock = profile_lock(relay, &entry.key);
        let _guard = lock.lock().await;
        rlog!("extension.revoked", browser = entry.id.clone());
        close_bound_transport(
            relay,
            entry.reg_id,
            CLOSE_PAIRING_FAILED,
            "Pairing revoked: run `pair` and enter the code to pair again",
        );
        relay.disconnect_driver_after_transport_close(&entry, false).await;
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
        let lock = profile_lock(relay, &entry.key);
        let _guard = lock.lock().await;
        rlog!("extension.revoked", browser = entry.id.clone());
        close_bound_transport(
            relay,
            entry.reg_id,
            CLOSE_PAIRING_FAILED,
            "Pairing revoked: run `pair` and enter the code to pair again",
        );
        relay.disconnect_driver_after_transport_close(&entry, false).await;
    }
}