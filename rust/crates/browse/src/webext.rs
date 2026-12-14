//! `browse firefox --webext`: pairs a Firefox WebExtension (loaded via `about:debugging` or installed XPI)
//! with the local relay using the same single-use pairing code flow as `browse pair`.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use browse_relay::pairing;

use crate::{relay, relay_api, session};

const WAIT_SECONDS: u64 = 180;

pub fn connect(ext_dir: Option<&Path>) -> anyhow::Result<i32> {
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

    println!("Pairing code: {}", pairing::format_pairing_code(&code));
    println!("1. Open Firefox → about:debugging#/runtime/this-firefox → Load Temporary Add-on → dist-firefox/manifest.json");
    if ext_dir.is_some() {
        println!("   (Wrote relay-pairing.json into the extension folder; reload the add-on or click Reconnect.)");
    } else {
        println!("2. Click the OpenCode Browse toolbar icon, enter the code above (relay: 127.0.0.1:{port}), and click Pair.");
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