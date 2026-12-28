//! Another program's server on the relay port isn't a browse relay, even when its `/version` has a string `version`:
//! Playwriter's relay also defaults to 19988 and answered `{"version":"0.12.0",…}`, which browse took for an older
//! browse relay and refused to run beside (#332).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serves `body` as every request's 200 JSON reply, on a free loopback port, for the rest of the test process.
fn serve(body: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    port
}

#[test]
fn a_playwriter_relay_on_the_pinned_port_is_another_program() {
    let port = serve(r#"{"version":"0.12.0","pid":75049,"activeExecutes":0}"#);
    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let home = std::env::temp_dir().join(format!("browse-foreign-relay-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    // Pinned, so the relay may not move to a fallback port and the command stops at the probe's verdict.
    let output = Command::new(env!("CARGO_BIN_EXE_browse"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("XDG_STATE_HOME", home.join("xdg-state"))
        .env("XDG_CACHE_HOME", home.join("xdg-cache"))
        .env("OPENCODE_BROWSER_HOME", home.join("browse-home"))
        .env("OPENCODE_BROWSER_PORT", port.to_string())
        .env("OPENCODE_BROWSER_AUTO_UPDATE", "off")
        .env("OPENCODE_BROWSER_UPDATE_CHECK", "0")
        .args(["navigate", "about:blank"])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains(&format!("port {port} is in use by another program")), "{stderr}");
    assert!(!stderr.contains("older browse relay"), "{stderr}");
}

#[test]
fn an_unrecorded_rust_relay_is_probed_without_sending_the_token() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap_or(0);
                if read == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..read]);
            }
            let request = String::from_utf8_lossy(&raw).into_owned();
            let (status, body) = if request.starts_with("GET /version ") {
                (
                    "200 OK",
                    r#"{"version":"0.5.2","buildId":"x","instanceId":"theirs","startedAt":"2026-12-01T00:00:00.000Z","pid":1,"managed":true,"shutdownProtocol":2,"runtime":"rust"}"#,
                )
            } else {
                ("401 Unauthorized", r#"{"error":"no","code":"unauthorized"}"#)
            };
            // Record before replying so the request is visible once the CLI exits.
            seen.lock().unwrap().push(request);
            let reply = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(reply.as_bytes());
        }
    });

    let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let home = std::env::temp_dir().join(format!("browse-unrecorded-relay-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let browse_home = home.join("browse-home");
    let paths = browse_relay::paths::Paths::rooted(browse_home.clone());
    let token = browse_relay::secrets::relay_token(&paths).unwrap();
    assert!(paths.relay_token().is_file());

    let output = Command::new(env!("CARGO_BIN_EXE_browse"))
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("xdg-data"))
        .env("XDG_STATE_HOME", home.join("xdg-state"))
        .env("XDG_CACHE_HOME", home.join("xdg-cache"))
        .env("OPENCODE_BROWSER_HOME", &browse_home)
        .env("OPENCODE_BROWSER_PORT", port.to_string())
        .env("OPENCODE_BROWSER_AUTOSTART", "0")
        .env("OPENCODE_BROWSER_AUTO_UPDATE", "off")
        .env("OPENCODE_BROWSER_UPDATE_CHECK", "0")
        .arg("runtime-switch")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&home);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let recorded = requests.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1, "unexpected requests: {recorded:?}");
    assert!(recorded[0].starts_with("GET /version "), "unexpected request: {:?}", recorded[0]);
    for request in &recorded {
        let lower = request.to_ascii_lowercase();
        assert!(!lower.contains("authorization:"), "sent Authorization header: {request:?}");
        assert!(!lower.contains("/instructions"), "requested /instructions: {request:?}");
        assert!(!request.contains(&token), "leaked relay token: {request:?}");
    }
}
