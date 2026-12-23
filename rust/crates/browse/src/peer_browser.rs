//! Name a local Chromium connection from its client socket. Only the display name leaves this module.

use std::net::SocketAddr;

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(windows, test))]
mod windows;

#[cfg(target_os = "linux")]
use linux::peer_executable_excluding;
#[cfg(target_os = "macos")]
use macos::peer_executable_excluding;
#[cfg(windows)]
use windows::peer_executable_excluding;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn peer_executable_excluding(_: SocketAddr, _: u16, _: Option<u32>) -> Option<std::path::PathBuf> {
    None
}

pub(crate) fn lookup(peer: SocketAddr, relay_port: u16) -> Option<String> {
    let path = peer_executable_excluding(peer, relay_port, Some(std::process::id()))?;
    browser_from_path(path.to_str()?)
}

/// The relay sees the other end of the connection; the client can use an IPv4-mapped socket.
#[cfg(any(target_os = "macos", target_os = "linux", windows, test))]
fn matches_peer(peer: SocketAddr, relay_port: u16, local: SocketAddr, remote: SocketAddr) -> bool {
    local.port() == peer.port() && remote.port() == relay_port
        && local.ip().to_canonical() == peer.ip().to_canonical() && remote.ip().to_canonical().is_loopback()
}

fn strip_suffix<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
    let (stem, end) = text.split_at_checked(text.len().checked_sub(suffix.len())?)?;
    end.eq_ignore_ascii_case(suffix).then_some(stem)
}

pub(crate) fn browser_from_path(path: &str) -> Option<String> {
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    let mut parts = path.split(['/', '\\']).filter(|s| !s.is_empty());
    // A Chromium network service can live inside several nested helper bundles.
    if let Some(bundle) = parts.clone().find_map(|part| strip_suffix(part, ".app")) {
        return display_name(bundle);
    }

    let file = parts.next_back()?;
    let mut stem = strip_suffix(file, ".exe").unwrap_or(file);
    for suffix in ["-bin", "-stable", "-browser", "_browser", ".bin"] {
        stem = strip_suffix(stem, suffix).unwrap_or(stem);
    }
    let lower = stem.to_ascii_lowercase();
    if matches!(lower.as_str(), "chrome" | "browser" | "application" | "msedge") {
        let parent = parts.rfind(|dir| {
            !dir.ends_with(':') && !matches!(
                dir.to_ascii_lowercase().as_str(),
                "application" | "bin" | "opt" | "usr" | "local" | "program files" | "program files (x86)"
                    | "programs" | "current" | "lib" | "lib64" | "share" | "appdata" | "roaming"
            )
        });
        if lower == "msedge" {
            return parent.filter(|dir| dir.eq_ignore_ascii_case("edge")).map(|_| "Edge".into());
        }
        if lower == "chrome" && parent.is_none_or(|dir| dir.to_ascii_lowercase().starts_with("chrome")) {
            return Some("Chrome".into());
        }
        stem = parent?;
    }
    display_name(stem)
}

fn display_name(raw: &str) -> Option<String> {
    let mut name = raw.to_owned();
    if !name.bytes().any(|b| b.is_ascii_uppercase()) {
        name = name.replace(['_', '-'], " ");
        name = name.split_whitespace().map(|word| {
            let mut word = word.to_owned();
            if let Some(first) = word.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            word
        }).collect::<Vec<_>>().join(" ");
    }
    let name = name.strip_prefix("Google ").or_else(|| name.strip_prefix("Microsoft ")).unwrap_or(&name);
    let name = name.strip_suffix("Browser").filter(|s| !s.trim().is_empty()).unwrap_or(name);
    browse_relay::protocol::browser_brand(name).filter(|s| !s.eq_ignore_ascii_case("browse"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_names() {
        for (path, expected) in [
            ("/Applications/Helium.app/Contents/Frameworks/Helium Framework.framework/Helpers/Helium Helper (Aperitif).app/Contents/MacOS/Helium Helper", "Helium"),
            ("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "Chrome"),
            ("/Applications/Google Chrome for Testing.APP/Contents/MacOS/Google Chrome for Testing", "Chrome for Testing"),
            ("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge", "Edge"),
            ("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser", "Brave"),
            ("/Applications/Arc.app/Contents/MacOS/Arc", "Arc"),
            ("/usr/lib/chromium/chromium (deleted)", "Chromium"),
            ("/opt/vivaldi/vivaldi-bin", "Vivaldi"),
            ("/opt/google/chrome/chrome", "Chrome"),
            ("/opt/chrome-linux64/chrome", "Chrome"),
            ("/opt/imput/helium/chrome", "Helium"),
            ("/opt/brave/brave-browser-stable", "Brave"),
            ("/usr/bin/yandex_browser", "Yandex"),
            ("/usr/bin/future-fork.bin", "Future Fork"),
            (r"C:\Users\me\AppData\Local\imput\Helium\Application\chrome.exe", "Helium"),
            (r"C:\Users\me\AppData\Local\Yandex\YandexBrowser\Application\browser.exe", "Yandex"),
            (r"C:\Program Files\Microsoft\Edge\Application\msedge.EXE", "Edge"),
            (r"C:\Program Files\Google\Chrome\Application\chrome.exe", "Chrome"),
            (r"C:\Program Files\Yandex Browser\bin\Application.exe", "Yandex"),
            ("  Co\u{0}met   Beta  .app/Contents/MacOS/Comet", "Comet Beta"),
        ] {
            assert_eq!(browser_from_path(path).as_deref(), Some(expected), "{path}");
        }
        for path in ["", "/", ".app", "/opt/microsoft/msedge/msedge", "/bin/browse", r"C:\bin\Browse.exe", "/usr/bin/browser", "\0"] {
            assert_eq!(browser_from_path(path), None, "{path}");
        }
        assert_eq!(browser_from_path(&"É".repeat(50)), Some("É".repeat(40)));
    }

    #[test]
    fn proc_tcp_matches_the_established_client_and_decodes_host_order_words() {
        use linux::parse_proc_net_tcp;
        let v4 = "127.0.0.1:12345".parse().unwrap();
        let v6 = "[::1]:12345".parse().unwrap();
        let mapped = "[::ffff:127.0.0.1]:12345".parse().unwrap();
        let row = |local: &str, remote: &str| format!(
            "  sl local_address rem_address st\n  1: {local}:3039 {remote}:1F90 01 00000000:00000000 00:00000000 00000000 501 0 9876543210 1\n"
        );
        let ipv4 = format!("{:08X}", u32::from_ne_bytes([127, 0, 0, 1]));
        let ipv6 = format!("{:024}{:08X}", 0, u32::from_ne_bytes([0, 0, 0, 1]));
        let mapped_ip = format!("{:016}{:08X}{ipv4}", 0, u32::from_ne_bytes([0, 0, 255, 255]));
        let tcp = row(&ipv4, &ipv4);
        let tcp6 = row(&mapped_ip, &mapped_ip);
        let inode = Some(9876543210);
        assert_eq!(parse_proc_net_tcp(&tcp, v4, 8080, false), inode);
        assert_eq!(parse_proc_net_tcp(&tcp, mapped, 8080, false), inode);
        assert_eq!(parse_proc_net_tcp(&row(&ipv6, &ipv6), v6, 8080, true), inode);
        assert_eq!(parse_proc_net_tcp(&tcp6, mapped, 8080, true), inode);
        assert_eq!(parse_proc_net_tcp(&tcp6, v4, 8080, true), inode);
        assert_eq!(parse_proc_net_tcp(&tcp.replace(" 01 ", " 0A "), v4, 8080, false), None);
        assert_eq!(parse_proc_net_tcp(&tcp, v4, 8081, false), None);
        assert_eq!(parse_proc_net_tcp(&tcp.replace(":3039", ":303A"), v4, 8080, false), None);
        assert_eq!(parse_proc_net_tcp(&row(&ipv4, "01010101"), v4, 8080, false), None);
        assert_eq!(parse_proc_net_tcp(&row("01010101", &ipv4), v4, 8080, false), None);
        assert_eq!(parse_proc_net_tcp(&tcp, v4, 8080, true), None);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[test]
    fn finds_the_live_loopback_client() {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (_accepted, peer) = listener.accept().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        let path = peer_executable_excluding(peer, addr.port(), None).expect("loopback client process");
        assert_eq!(path.canonicalize().unwrap(), std::env::current_exe().unwrap().canonicalize().unwrap());
        assert_eq!(peer_executable_excluding(peer, addr.port(), Some(std::process::id())), None);
    }
}
