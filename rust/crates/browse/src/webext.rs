//! `browse firefox --webext`: pairs a Firefox WebExtension (loaded via `about:debugging` or installed XPI)
//! with the local relay using the same single-use pairing code flow as `browse pair`, and opens the non-secret
//! loopback `/pair` launch URL in Firefox so the user confirms pairing with the printed code (or private `--ext-dir`
//! `relay-pairing.json`) without ever exposing credentials in process arguments or browser history.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context;
use browse_relay::firefox::{App, AppKind, Discovery};
use browse_relay::pairing;

use crate::{relay, relay_api, session};

const WAIT_SECONDS: u64 = 180;

/// Builds the non-secret loopback pairing launch URL. Never carries the pairing code so no live credential
/// is exposed via launcher/browser process arguments (argv) or retained in browser history.
pub fn pairing_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/pair")
}

fn should_auto_open_with(no_open: bool, ext_dir_present: bool, env_no_open: Option<&str>, is_test: bool) -> bool {
    if no_open || ext_dir_present || is_test {
        return false;
    }
    !matches!(env_no_open.map(str::trim), Some("1" | "true" | "yes" | "on"))
}

fn should_auto_open(no_open: bool, ext_dir: Option<&Path>) -> bool {
    let env_val = std::env::var("OPENCODE_BROWSER_NO_OPEN").ok();
    should_auto_open_with(no_open, ext_dir.is_some(), env_val.as_deref(), cfg!(test))
}

/// Picks the best installed Firefox-family browser to open the auto-pair tab (preferring standard Firefox).
fn pick_firefox_app(apps: &[App]) -> Option<&App> {
    apps.iter().find(|a| a.kind == AppKind::Firefox).or_else(|| apps.first())
}

/// Best-effort launch of a non-secret `url` in Firefox. Refuses URLs carrying query strings or fragments
/// so credentials are never passed through launcher/browser argv.
fn open_in_firefox(url: &str) -> bool {
    if cfg!(test) || url.contains('#') || url.contains('?') {
        return false;
    }
    let apps = Discovery::system().apps();
    let app = pick_firefox_app(&apps);

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("open");
        if let Some(bundle) = app.and_then(|a| a.bundle.as_ref()) {
            cmd.arg("-a").arg(bundle);
        } else {
            cmd.arg("-a").arg("Firefox");
        }
        cmd.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        cmd.status().is_ok_and(|s| s.success())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let Some(app) = app else {
            return false;
        };
        Command::new(&app.exe)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }
}

pub fn connect(ext_dir: Option<&Path>, no_open: bool) -> anyhow::Result<i32> {
    relay::ensure()?;
    let paths = relay_api::paths();
    let receipt = format!("{:016x}", session::random_u64());
    let ttl = if ext_dir.is_some() { pairing::BUNDLED_PAIRING_CODE_TTL_MS } else { pairing::PAIRING_CODE_TTL_MS };
    let code = pairing::mint_pairing_code(&paths, ttl, Some(&receipt)).context("minting a pairing code")?;
    let port = relay_api::port();
    if let Some(dir) = ext_dir {
        pairing::write_extension_pairing(dir, &code, Some(port))
            .with_context(|| format!("writing relay-pairing.json into {}", dir.display()))?;
    }

    let formatted = pairing::format_pairing_code(&code);
    let pair_url = pairing_url(port);
    println!("Pairing code: {formatted}");
    println!("Pairing URL:  {pair_url}");

    let opened = should_auto_open(no_open, ext_dir) && open_in_firefox(&pair_url);
    if ext_dir.is_some() {
        println!("Wrote relay-pairing.json into the extension folder; reload the add-on or click Reconnect.");
    } else if opened {
        println!("Opened the pairing page in Firefox. Enter the pairing code above in OpenCode Browse to confirm.");
        println!("If the OpenCode Browse extension isn't loaded yet:");
        println!("  about:debugging#/runtime/this-firefox → Load Temporary Add-on → dist-firefox/manifest.json");
    } else {
        println!("Open {pair_url} in Firefox (with OpenCode Browse loaded) or click the OpenCode Browse toolbar icon,");
        println!("then enter the pairing code above (relay: 127.0.0.1:{port}) to confirm pairing.");
    }
    println!("Waiting up to {WAIT_SECONDS}s for Firefox WebExtension to connect…");

    let deadline = Instant::now() + Duration::from_secs(WAIT_SECONDS);
    while Instant::now() < deadline {
        let pairings = pairing::read_browser_pairings(&paths);
        if let Some((key, browser)) = pairings
            .into_iter()
            .find(|(_, b)| b.receipt.as_deref() == Some(&receipt) && b.last_seen.is_some() && b.driver.as_deref() == Some("firefox-webext"))
        {
            println!("✓ Paired {}.", browser.name.or(browser.id).unwrap_or(key));
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("! Pairing not confirmed within {WAIT_SECONDS}s. Run `browse firefox --webext` or `browse pair` for a new code.");
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pairing_url_is_non_secret_loopback_without_code() {
        let url = pairing_url(19988);
        assert_eq!(url, "http://127.0.0.1:19988/pair");
        assert!(!url.contains('#'), "launch URL must never carry credentials in a fragment");
        assert!(!url.contains('?'), "launch URL must never carry credentials in a query string");
    }

    #[test]
    fn auto_open_respects_no_open_ext_dir_env_and_test_mode() {
        assert!(should_auto_open_with(false, false, None, false));
        assert!(!should_auto_open_with(true, false, None, false));
        assert!(!should_auto_open_with(false, true, None, false));
        assert!(!should_auto_open_with(false, false, Some("1"), false));
        assert!(!should_auto_open_with(false, false, Some("true"), false));
        assert!(!should_auto_open_with(false, false, None, true));
        // Always false inside `cargo test` so unit tests never launch a GUI browser window.
        assert!(!should_auto_open(false, None));
        assert!(!open_in_firefox("http://127.0.0.1:19988/pair"));
        assert!(!open_in_firefox("http://127.0.0.1:19988/pair#code=ABCD-1234"));
    }

    #[test]
    fn pick_firefox_app_prefers_standard_firefox() {
        let dev = App { kind: AppKind::Dev, name: "Dev".into(), exe: PathBuf::from("/dev"), bundle: None };
        let ff = App { kind: AppKind::Firefox, name: "Firefox".into(), exe: PathBuf::from("/ff"), bundle: None };
        assert_eq!(pick_firefox_app(&[dev.clone(), ff.clone()]).map(|a| a.kind), Some(AppKind::Firefox));
        assert_eq!(pick_firefox_app(&[dev]).map(|a| a.kind), Some(AppKind::Dev));
        assert_eq!(pick_firefox_app(&[]), None);
    }
}