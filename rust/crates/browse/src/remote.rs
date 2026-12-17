//! A browser on another computer (cli/src/setup/remote.ts, `set hostname`): the relay listens on every network, and the
//! user enters this computer's address and a one-time pairing code in browse there.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context;
use serde_json::Value;

use crate::{browsers, relay, relay_api};
use browse_relay::pairing;

pub fn hostname() -> String {
    browse_relay::config::read_hostname(&relay_api::paths())
}

/// Saves where the relay listens and restarts a running relay so it takes effect. Returns false when a running relay
/// couldn't be restarted.
fn set(hostname: &str) -> anyhow::Result<bool> {
    browse_relay::config::write_hostname(&relay_api::paths(), hostname)?;
    relay::restart()
}

fn tailnet(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

/// Whether an interface + IPv4 address is reachable from another computer.
///
/// Tailscale binds its 100.64.0.0/10 CGNAT address to a `utunN` interface on macOS (and `tailscale0` on Linux), so
/// tailnet addresses on `utun`/`tailscale` are kept while non-tailnet tunnels and VM/container bridges stay excluded.
#[cfg(any(unix, test))]
fn include_interface(name: &str, ip: Ipv4Addr) -> bool {
    if ip.is_loopback() || ip.is_link_local() {
        return false;
    }
    if tailnet(&ip) && (name.starts_with("utun") || name.starts_with("tailscale")) {
        return true;
    }
    const VIRTUAL: &[&str] = &["lo", "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "cni", "flannel", "podman", "utun", "awdl", "llw", "bridge"];
    !VIRTUAL.iter().any(|p| name.starts_with(p))
}

/// This computer's IPv4 addresses another computer can reach, by interface name, without loopback, link-local and
/// container or VM bridges.
#[cfg(unix)]
fn interfaces() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a linked list we only read and then free with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut next = list;
        while !next.is_null() {
            let entry = &*next;
            next = entry.ifa_next;
            if entry.ifa_addr.is_null() || i32::from((*entry.ifa_addr).sa_family) != libc::AF_INET {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy();
            let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
            let ip = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
            if include_interface(&name, ip) && !found.contains(&ip) {
                found.push(ip);
            }
        }
        libc::freeifaddrs(list);
    }
    found
}

#[cfg(not(unix))]
fn interfaces() -> Vec<Ipv4Addr> {
    Vec::new()
}

/// This computer's MagicDNS name, from the Tailscale CLI when it's installed.
fn magic_dns() -> Option<String> {
    let mac = PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale");
    let cli = browsers::on_path("tailscale").or_else(|| (cfg!(target_os = "macos") && mac.is_file()).then_some(mac))?;
    let mut command = Command::new(cli);
    command.args(["status", "--json"]);
    let output = browse_core::sys::no_window(&mut command).output().ok()?;
    let status: Value = serde_json::from_slice(&output.stdout).ok()?;
    status.pointer("/Self/DNSName").and_then(Value::as_str).map(|n| n.trim_end_matches('.').to_owned()).filter(|n| !n.is_empty())
}

/// Where a browser on another computer reaches this relay: on a tailnet its MagicDNS name and Tailscale addresses,
/// otherwise the LAN addresses; with the port when it isn't the default.
fn addresses() -> (Vec<String>, bool) {
    let ips = interfaces();
    let tail: Vec<&Ipv4Addr> = ips.iter().filter(|ip| tailnet(ip)).collect();
    let mut hosts: Vec<String> = if tail.is_empty() { ips.iter().map(ToString::to_string).collect() } else { magic_dns().into_iter().chain(tail.iter().map(|ip| ip.to_string())).collect() };
    let port = relay_api::port();
    if port != relay_api::DEFAULT_PORT {
        hosts = hosts.into_iter().map(|h| format!("{h}:{port}")).collect();
    }
    (hosts, !tail.is_empty())
}

/// Prints what to enter in browse on the other computer: this relay's address and a fresh pairing code.
fn print_pairing(agent: bool) -> anyhow::Result<()> {
    relay::ensure()?;
    let (hosts, on_tailnet) = addresses();
    let code = pairing::mint_pairing_code(&relay_api::paths(), pairing::PAIRING_CODE_TTL_MS, Some("remote"))?;
    println!();
    println!("In Chrome on the other computer, open browse, choose \"Connect an agent on another computer\" and enter:");
    println!("  Relay address  {}", hosts.first().map_or("this computer's IP address", String::as_str));
    for host in hosts.iter().skip(1) {
        println!("             or  {host}");
    }
    println!("  Pairing code   {}", pairing::format_pairing_code(&code));
    println!();
    println!("The code works once, within {} minutes. For a new one, run: browse pair", pairing::PAIRING_CODE_TTL_MS / 60_000);
    if !on_tailnet {
        println!("! browse doesn't encrypt this connection: use it on a network you trust, or over Tailscale, not the open internet.");
    }
    if agent {
        println!("Agent: give the user the relay address and pairing code above to enter in browse in their browser. The code works once and expires; `browse pair` prints a new one.");
    }
    Ok(())
}

/// The rest of `browse install --remote`: opens the relay to other computers and prints the address and a code.
pub fn install(agent: bool) -> anyhow::Result<i32> {
    let mut status = 0;
    if hostname() == "0.0.0.0" {
        println!("✓ The relay is open to other computers");
    } else if set("0.0.0.0")? {
        println!("✓ Opened the relay to other computers");
    } else {
        println!("! The relay is still only reachable from this computer: it's busy. Run `browse set hostname 0.0.0.0` again once no agent is using the browser.");
        status = 1;
    }
    print_pairing(agent)?;
    Ok(status)
}

/// Resolves a browser id or display name to its stable browser id when a connected or previously paired browser
/// matches it, otherwise keeps the trimmed input as given (e.g. setting the preference before the browser connects).
/// Exact `id` matches always take precedence over display `name` matches.
fn resolve_browser_id(paths: &browse_relay::paths::Paths, status: Option<&Value>, wanted: &str) -> String {
    let trimmed = wanted.trim();
    let lower = trimmed.to_lowercase();
    let known = browse_relay::paths::read_json::<std::collections::BTreeMap<String, Value>>(&paths.browsers()).unwrap_or_default();
    let listed = status.and_then(|s| s["browsers"].as_array()).into_iter().flatten();
    listed.chain(known.values())
        .filter_map(|entry| {
            let id = entry["id"].as_str()?;
            let exact = id.to_lowercase() == lower;
            let named = entry["name"].as_str().is_some_and(|name| name.to_lowercase() == lower);
            (exact || named).then_some(((!exact, entry["connected"] != true), id))
        })
        .min_by_key(|(rank, _)| *rank)
        .map_or(trimmed, |(_, id)| id)
        .to_owned()
}

fn print_set_usage() {
    eprintln!("Usage:");
    eprintln!("  browse set hostname <127.0.0.1|0.0.0.0>");
    eprintln!("    127.0.0.1  only browsers on this computer can connect (the default)");
    eprintln!("    0.0.0.0    browsers on other computers can connect too, after pairing");
    eprintln!("  browse set browser [<id|name|none>]");
    eprintln!("    <id|name>  require this browser for new tabs unless another is named");
    eprintln!("    none       clear the preference and use the first connected browser");
}

/// `browse set hostname <127.0.0.1|0.0.0.0>` and `browse set browser [<id|name|none>]`.
pub fn command(args: &[String]) -> anyhow::Result<i32> {
    match args {
        [key, value] if key == "hostname" => {
            let Some(value) = (match value.trim() {
                "0.0.0.0" | "all" => Some("0.0.0.0"),
                "127.0.0.1" | "localhost" | "local" => Some("127.0.0.1"),
                _ => None,
            }) else {
                print_set_usage();
                return Ok(2);
            };
            let restarted = set(value).context("couldn't save the relay's hostname")?;
            println!("✓ hostname is {value}");
            if !restarted {
                println!("! The relay is busy, so it keeps listening as before until it restarts. Run this again once no agent is using the browser.");
            }
            if value == "0.0.0.0" {
                print_pairing(false)?;
            }
            Ok(i32::from(!restarted))
        }
        [key] if matches!(key.as_str(), "browser" | "preferred-browser" | "preferredBrowser") => {
            match browse_relay::config::read_preferred_browser(&relay_api::paths()) {
                Some(browser) => println!("preferred browser is {browser}"),
                None => println!("preferred browser is not set (uses first connected)"),
            }
            Ok(0)
        }
        [key, rest @ ..] if !rest.is_empty() && matches!(key.as_str(), "browser" | "preferred-browser" | "preferredBrowser") => {
            if let Some(flag) = rest.iter().find(|arg| arg.trim_start().starts_with('-')) {
                eprintln!("Unknown option {flag} for `browse set browser`. Pass a browser id, name or none.");
                return Ok(2);
            }
            let raw = rest.join(" ");
            let paths = relay_api::paths();
            let target = if browse_relay::config::is_clear_preferred(&raw) {
                None
            } else {
                let status = relay::extension_status(false);
                let id = resolve_browser_id(&paths, status.as_ref(), &raw);
                let connected = status.as_ref().and_then(|s| s["browsers"].as_array()).is_some_and(|browsers| {
                    browsers.iter().any(|b| b["id"] == id && b["connected"] == true)
                });
                if !connected {
                    eprintln!("Warning: \"{id}\" isn't connected. New tabs without a browser will fail until it connects. Check the id with `browse status`.");
                }
                Some(id)
            };
            let (saved, applied_live) = match relay::set_preferred_browser(target.as_deref()) {
                Ok(Some(saved)) => (saved, true),
                Ok(None) => (
                    browse_relay::config::write_preferred_browser(&paths, target.as_deref()).context("couldn't save preferred browser")?,
                    true,
                ),
                Err(error) => {
                    let saved = browse_relay::config::write_preferred_browser(&paths, target.as_deref()).context("couldn't save preferred browser")?;
                    println!("! Saved to config.json, but couldn't notify the running relay ({error:#}); it will take effect after `browse restart`.");
                    (saved, false)
                }
            };
            match saved {
                Some(browser) => println!("✓ preferred browser is {browser}"),
                None => println!("✓ preferred browser cleared (using first connected)"),
            }
            Ok(i32::from(!applied_live))
        }
        _ => {
            print_set_usage();
            Ok(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn includes_tailnet_utun_on_macos_and_excludes_other_tunnels() {
        assert!(include_interface("utun4", Ipv4Addr::new(100, 88, 12, 34)));
        assert!(include_interface("tailscale0", Ipv4Addr::new(100, 64, 0, 1)));
        assert!(!include_interface("utun4", Ipv4Addr::new(10, 0, 0, 2)));
        assert!(!include_interface("utun3", Ipv4Addr::new(169, 254, 1, 1)));
        assert!(include_interface("en0", Ipv4Addr::new(192, 168, 1, 42)));
        assert!(!include_interface("lo0", Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!include_interface("docker0", Ipv4Addr::new(172, 17, 0, 1)));
    }

    #[test]
    fn resolves_browser_name_to_stable_id_from_status_or_known_browsers() {
        let dir = std::env::temp_dir().join(format!("browse-remote-resolve-{}", browse_core::rand::random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = browse_relay::paths::Paths::rooted(dir.clone());
        let status = json!({
            "browsers": [
                { "id": "brave-laptop", "name": "Brave on Laptop" },
                { "id": "chrome-desk", "name": "Chrome" },
                { "id": "chrome", "name": "Google Chrome" },
            ]
        });
        assert_eq!(resolve_browser_id(&paths, Some(&status), "Brave on Laptop"), "brave-laptop");
        assert_eq!(resolve_browser_id(&paths, Some(&status), "BRAVE-LAPTOP"), "brave-laptop");
        // Exact id match wins over an earlier entry's display name.
        assert_eq!(resolve_browser_id(&paths, Some(&status), "chrome"), "chrome");

        browse_core::files::write_private_json(
            &paths.browsers(),
            &json!({ "profile-1": { "id": "brave-home", "name": "Brave on Home" } }),
        )
        .unwrap();
        assert_eq!(resolve_browser_id(&paths, None, "brave on home"), "brave-home");
        let collision = json!({ "browsers": [{ "id": "other", "name": "brave-home", "connected": true }] });
        assert_eq!(resolve_browser_id(&paths, Some(&collision), "brave-home"), "brave-home");
        assert_eq!(resolve_browser_id(&paths, None, "  future-browser  "), "future-browser");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
