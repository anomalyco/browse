//! Integration tests for `/firefox-extension`: origin checks, pre-auth quarantine, ECDH code pairing,
//! token reconnect, cross-route replay rejection, duplicate replacement, revocation, cold-start target_for,
//! named/unnamed reconnect waits, and multi-relay transport isolation.

use super::*;
use crate::browser::BrowserRef;
use crate::protocol::{EXTENSION_ROUTE, FIREFOX_EXTENSION_ROUTE};

const FF_ORIGIN: &str = "moz-extension://123e4567-e89b-12d3-a456-426614174000";
const SAFARI_ORIGIN: &str = "safari-web-extension://123E4567-E89B-12D3-A456-426614174000";

async fn connect_ff(port: u16, origin: Option<&str>) -> Result<Socket, u16> {
    let mut request = format!("ws://127.0.0.1:{port}{FIREFOX_EXTENSION_ROUTE}")
        .into_client_request()
        .unwrap();
    if let Some(origin) = origin {
        request.headers_mut().insert("Origin", origin.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err(resp.status().as_u16()),
        Err(other) => panic!("unexpected ws connect error: {other}"),
    }
}

fn ff_hello(profile: &str, mode: &str, nonce: &str, ecdh: Option<&str>) -> Value {
    let mut pairing = json!({ "nonce": nonce, "mode": mode });
    if let Some(key) = ecdh {
        pairing["ecdh"] = key.into();
    }
    json!({
        "method": "hello",
        "params": {
            "version": "0.4.0",
            "protocolVersion": 3,
            "capabilities": ["tab-release", "tab-windows", "keep-open", "net-quiet", "ffext-helpers-v1"],
            "profileId": profile,
            "profileName": "browse",
            "browser": "Firefox",
            "browserVersion": "145.0",
            "pairing": pairing,
        }
    })
}

async fn pair_ff_with_code(port: u16, profile: &str, code: &str) -> (Socket, String, Value) {
    pair_webext(port, profile, code, FF_ORIGIN).await
}

async fn pair_webext(port: u16, profile: &str, code: &str, origin: &str) -> (Socket, String, Value) {
    let mut socket = connect_ff(port, Some(origin)).await.expect("extension origin accepted");
    let nonce = b64url(&random_bytes::<32>());
    let secret = loop {
        if let Ok(key) = p256::SecretKey::from_slice(&random_bytes::<32>()) {
            break key;
        }
    };
    let pub_key = b64url(secret.public_key().to_encoded_point(false).as_bytes());
    let mut hello = ff_hello(profile, "code", &nonce, Some(&pub_key));
    if origin == SAFARI_ORIGIN {
        hello["params"]["browser"] = json!("Safari");
        hello["params"]["browserVersion"] = json!("27.2");
        hello["params"]["capabilities"] = json!(["tab-release", "tab-windows", "keep-open", "ffext-helpers-v1"]);
    }
    send(&mut socket, hello).await;

    let challenge = next(&mut socket).await;
    assert_eq!(challenge["method"], "auth.challenge");
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap().to_string();
    let relay_ecdh = challenge["params"]["ecdh"].as_str().unwrap().to_string();
    let peer_bytes = from_b64url(&relay_ecdh).unwrap();
    let peer_pub = p256::PublicKey::from_sec1_bytes(&peer_bytes).unwrap();
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer_pub.as_affine());

    let transcript = pairing::Transcript {
        port,
        extension_nonce: nonce.clone(),
        relay_nonce: relay_nonce.clone(),
        extension_key: pub_key,
        relay_key: relay_ecdh,
    };
    let material = pairing::pairing_code_key(code);
    let secret_bytes: [u8; 32] = (*shared.raw_secret_bytes()).into();
    let session = pairing::pairing_session_key_for(&material, &secret_bytes, &transcript, FIREFOX_EXTENSION_ROUTE);
    send(&mut socket, json!({ "method": "auth.code", "params": { "proof": pairing::session_proof(&session, "extension") } })).await;

    let issued = next(&mut socket).await;
    assert_eq!(issued["method"], "auth.token");
    assert_eq!(issued["params"]["proof"].as_str(), Some(pairing::session_proof(&session, "relay").as_str()));
    let token = pairing::unwrap_token(&session, issued["params"]["wrapped"].as_str().unwrap()).unwrap();

    let proof = pairing::pairing_proof_for(&token, "extension", port, FIREFOX_EXTENSION_ROUTE, &nonce, &relay_nonce);
    send(&mut socket, json!({ "method": "auth.response", "params": { "proof": proof } })).await;

    let ready = next(&mut socket).await;
    assert_eq!(ready["type"], "event");
    assert_eq!(ready["event"], "relay.ready");
    (socket, token, ready)
}

async fn pair_ff_with_token(port: u16, profile: &str, token: &str) -> (Socket, Value) {
    let mut socket = connect_ff(port, Some(FF_ORIGIN)).await.expect("moz-extension origin accepted");
    let nonce = b64url(&random_bytes::<32>());
    send(&mut socket, ff_hello(profile, "token", &nonce, None)).await;

    let challenge = next(&mut socket).await;
    assert_eq!(challenge["method"], "auth.challenge");
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap().to_string();
    let expected_relay = pairing::pairing_proof_for(token, "relay", port, FIREFOX_EXTENSION_ROUTE, &relay_nonce, &nonce);
    assert_eq!(challenge["params"]["proof"].as_str(), Some(expected_relay.as_str()));

    let ext_proof = pairing::pairing_proof_for(token, "extension", port, FIREFOX_EXTENSION_ROUTE, &nonce, &relay_nonce);
    send(&mut socket, json!({ "method": "auth.response", "params": { "proof": ext_proof } })).await;

    let ready = next(&mut socket).await;
    assert_eq!(ready["type"], "event");
    assert_eq!(ready["event"], "relay.ready");
    (socket, ready)
}

#[tokio::test]
async fn safari_requires_a_bare_uuid_origin_and_authenticated_pairing() {
    let h = harness().await;
    let port = h.handle.port();
    for origin in [
        "safari-web-extension://".to_string(),
        "safari-web-extension://not-a-uuid".to_string(),
        "safari-web-extension://123e4567-e89b-12d3-a456-42661417400z".to_string(),
        format!("{SAFARI_ORIGIN}/"),
        format!("{SAFARI_ORIGIN}.example.org"),
        format!("{SAFARI_ORIGIN}:443"),
    ] {
        assert_eq!(connect_ff(port, Some(&origin)).await.unwrap_err(), 403);
    }
    let mut raw = connect_ff(port, Some(SAFARI_ORIGIN)).await.unwrap();
    send(&mut raw, json!({ "id": 1, "method": "tabs.create" })).await;
    assert_eq!(next(&mut raw).await["close"], 4002);
    assert!(h.handle.relay.st().drivers.is_empty());

    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();
    let (_ws, _, ready) = pair_webext(port, "safari-profile", &code, SAFARI_ORIGIN).await;
    let status = h.handle.relay.extension_status();
    let browser = &status["browsers"][0];
    assert_eq!(browser["protocol"], "firefox-webext");
    assert_eq!(browser["version"], "27.2");
    assert!(ready["params"]["browserName"].as_str().unwrap().starts_with("Safari"));
}

#[tokio::test]
async fn firefox_extension_rejects_bad_origins_and_pre_auth_frames() {
    let h = harness().await;
    let port = h.handle.port();

    assert_eq!(connect_ff(port, None).await.unwrap_err(), 403);
    assert_eq!(connect_ff(port, Some("https://evil.example")).await.unwrap_err(), 403);
    assert_eq!(connect_ff(port, Some(&crate::protocol::stable_unpacked_origin())).await.unwrap_err(), 403);
    assert_eq!(connect_ff(port, Some("moz-extension://not-a-uuid")).await.unwrap_err(), 403);

    let mut raw = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
    send(&mut raw, json!({ "type": "hello", "token": "plaintext", "browser": "Firefox" })).await;
    assert_eq!(next(&mut raw).await["close"], 4002);
    assert!(h.handle.relay.st().drivers.is_empty());

    let mut rpc = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
    send(&mut rpc, json!({ "id": 1, "method": "tabs.create", "params": {} })).await;
    assert_eq!(next(&mut rpc).await["close"], 4002);
    assert!(h.handle.relay.st().drivers.is_empty());

    let mut legacy = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
    let nonce = b64url(&random_bytes::<32>());
    send(&mut legacy, ff_hello("ff-legacy", "legacy", &nonce, None)).await;
    assert_eq!(next(&mut legacy).await["close"], 4002);

    let token = pairing::issue_browser_token(&h.paths, "ff-replay", None, None).unwrap();
    let mut replay = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
    let nonce = b64url(&random_bytes::<32>());
    send(&mut replay, ff_hello("ff-replay", "token", &nonce, None)).await;
    let challenge = next(&mut replay).await;
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap().to_string();
    let wrong_route_proof = pairing::pairing_proof_for(&token, "extension", port, EXTENSION_ROUTE, &nonce, &relay_nonce);
    send(&mut replay, json!({ "method": "auth.response", "params": { "proof": wrong_route_proof } })).await;
    assert_eq!(next(&mut replay).await["close"], 4006);
    assert!(h.handle.relay.st().drivers.is_empty());
}

#[tokio::test]
async fn firefox_extension_pairs_reconnects_replaces_revokes_and_routes_without_cold_start_stall() {
    let h = harness().await;
    let port = h.handle.port();

    let (status, _) = crate::drivers::connect(&h.handle.relay, &json!({ "protocol": "firefox-webext", "url": "ws://127.0.0.1:9999" })).await;
    assert_eq!(status, hyper::StatusCode::BAD_REQUEST);

    // 1. Pair via single-use code
    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, Some("rcpt-1")).unwrap();
    let (mut first_ws, token, ready) = pair_ff_with_code(port, "ff-profile-1", &code).await;
    let browser_id = ready["params"]["browserId"].as_str().unwrap().to_string();
    assert!(!browser_id.is_empty());

    // Reports pairingState == "connected" (never false "paired-offline") and target_for(None) returns immediately
    let status = h.handle.relay.extension_status();
    assert_eq!(status["browserConnected"], true);
    assert_eq!(status["pairingState"], "connected");
    let browsers = status["browsers"].as_array().unwrap();
    let ff = browsers.iter().find(|b| b["protocol"] == "firefox-webext").expect("firefox-webext listed");
    assert_eq!(ff["connected"], true);
    assert_eq!(ff["version"], "145.0");

    let t0 = std::time::Instant::now();
    assert!(matches!(h.handle.relay.target_for(None).await.unwrap(), BrowserRef::Direct(e) if e.id == browser_id));
    assert!(t0.elapsed() < Duration::from_secs(1), "target_for(None) must not stall 35s when only Firefox WebExtension is paired");

    let stored = pairing::read_browser_pairings(&h.paths);
    let entry = stored.get("ff-profile-1").expect("paired profile stored");
    assert_eq!(entry.receipt.as_deref(), Some("rcpt-1"));
    assert_eq!(entry.driver.as_deref(), Some("firefox-webext"));
    assert!(entry.last_seen.is_some());

    // 2. Reconnect with token replaces the first socket (4001) cleanly
    let (second_ws, ready2) = pair_ff_with_token(port, "ff-profile-1", &token).await;
    assert_eq!(ready2["params"]["browserId"].as_str(), Some(browser_id.as_str()));
    assert_eq!(next(&mut first_ws).await["close"], 4001);
    assert_eq!(h.handle.relay.st().drivers.len(), 1);

    // 3. Disconnect and verify BOTH unnamed and named target_for wait for reconnect
    drop(second_ws);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !h.handle.relay.st().drivers.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let relay_unnamed = h.handle.relay.clone();
    let wait_unnamed = tokio::spawn(async move { relay_unnamed.target_for(None).await });
    let relay_named = h.handle.relay.clone();
    let named_id = browser_id.clone();
    let wait_named = tokio::spawn(async move { relay_named.target_for(Some(&named_id)).await });

    let (mut third_ws, _) = pair_ff_with_token(port, "ff-profile-1", &token).await;
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), wait_unnamed).await.unwrap().unwrap().unwrap(), BrowserRef::Direct(e) if e.id == browser_id));
    assert!(matches!(tokio::time::timeout(Duration::from_secs(5), wait_named).await.unwrap().unwrap().unwrap(), BrowserRef::Direct(e) if e.id == browser_id));

    // 4. Revoking drops the driver immediately with WebSocket close 4006
    assert!(pairing::revoke_browser_token(&h.paths, "ff-profile-1").unwrap());
    assert!(crate::ffext::revoke(&h.handle.relay, "ff-profile-1").await);
    assert_eq!(next(&mut third_ws).await["close"], 4006);
    assert!(h.handle.relay.st().drivers.is_empty());
    h.handle.relay.set_age_for_test(Duration::from_secs(180));
    let result = tokio::time::timeout(Duration::from_secs(1), h.handle.relay.target_for(Some(&browser_id))).await;
    assert!(result.expect("a revoked Firefox extension cannot reconnect").is_err());
}

#[tokio::test]
async fn concurrent_relays_isolate_ffext_transports_for_same_profile_id() {
    let h1 = harness().await;
    let h2 = harness().await;
    let code1 = pairing::mint_pairing_code(&h1.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();
    let code2 = pairing::mint_pairing_code(&h2.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();

    let (mut ws1, _tok1, _) = pair_ff_with_code(h1.handle.port(), "shared-profile", &code1).await;
    let (mut ws2, _tok2, _) = pair_ff_with_code(h2.handle.port(), "shared-profile", &code2).await;

    // Revoking on h1 must close ONLY h1's socket, leaving h2 untouched
    assert!(crate::ffext::revoke(&h1.handle.relay, "shared-profile").await);
    assert_eq!(next(&mut ws1).await["close"], 4006);
    assert_eq!(h2.handle.relay.st().drivers.len(), 1);

    // Revoking on h2 still cleanly closes h2's socket with 4006
    assert!(crate::ffext::revoke(&h2.handle.relay, "shared-profile").await);
    assert_eq!(next(&mut ws2).await["close"], 4006);
}

#[tokio::test]
async fn firefox_extension_rejects_missing_helper_capability_and_sends_4007_on_user_disconnect() {
    let h = harness().await;
    let port = h.handle.port();

    // 1. Missing ffext-helpers-v1 capability is rejected with 4003 (incompatible) after auth
    let token = pairing::issue_browser_token_for_driver(&h.paths, "ff-old-helpers", None, None, Some("firefox-webext")).unwrap();
    let mut old_ws = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
    let nonce = b64url(&random_bytes::<32>());
    send(&mut old_ws, json!({
        "method": "hello",
        "params": {
            "version": "0.4.0",
            "protocolVersion": 3,
            "capabilities": ["tab-release", "tab-windows", "keep-open", "net-quiet"],
            "profileId": "ff-old-helpers",
            "profileName": "browse",
            "browser": "Firefox",
            "browserVersion": "145.0",
            "pairing": { "nonce": nonce, "mode": "token" },
        }
    })).await;
    let challenge = next(&mut old_ws).await;
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap().to_string();
    let ext_proof = pairing::pairing_proof_for(&token, "extension", port, FIREFOX_EXTENSION_ROUTE, &nonce, &relay_nonce);
    send(&mut old_ws, json!({ "method": "auth.response", "params": { "proof": ext_proof } })).await;
    assert_eq!(next(&mut old_ws).await["close"], 4003);
    assert!(h.handle.relay.st().drivers.is_empty());

    // 2. Deliberate user disconnect (`disconnect_driver(..., false)`) sends 4007 instead of 1000
    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();
    let (mut ws, _tok, _ready) = pair_ff_with_code(port, "ff-disconnect-4007", &code).await;
    let entry = h.handle.relay.st().drivers.first().cloned().expect("driver registered");
    h.handle.relay.disconnect_driver(&entry, false).await;
    assert_eq!(next(&mut ws).await["close"], crate::protocol::CLOSE_USER_DISCONNECT);
    assert!(h.handle.relay.st().drivers.is_empty());
}

#[tokio::test]
async fn firefox_extension_concurrent_code_redemption_only_issues_one_token() {
    let h = harness().await;
    let port = h.handle.port();
    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, Some("rcpt-once")).unwrap();

    let redeem = |profile: &'static str, code: String| async move {
        let mut ws = connect_ff(port, Some(FF_ORIGIN)).await.unwrap();
        let nonce = b64url(&random_bytes::<32>());
        let secret = loop { if let Ok(k) = p256::SecretKey::from_slice(&random_bytes::<32>()) { break k; } };
        let pub_key = b64url(secret.public_key().to_encoded_point(false).as_bytes());
        send(&mut ws, ff_hello(profile, "code", &nonce, Some(&pub_key))).await;
        let ch = next(&mut ws).await;
        let relay_nonce = ch["params"]["nonce"].as_str().unwrap().to_string();
        let relay_ecdh = ch["params"]["ecdh"].as_str().unwrap().to_string();
        let peer_pub = p256::PublicKey::from_sec1_bytes(&from_b64url(&relay_ecdh).unwrap()).unwrap();
        let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer_pub.as_affine());
        let transcript = pairing::Transcript { port, extension_nonce: nonce, relay_nonce, extension_key: pub_key, relay_key: relay_ecdh };
        let mat = pairing::pairing_code_key(&code);
        let secret_bytes: [u8; 32] = (*shared.raw_secret_bytes()).into();
        let session = pairing::pairing_session_key_for(&mat, &secret_bytes, &transcript, FIREFOX_EXTENSION_ROUTE);
        send(&mut ws, json!({ "method": "auth.code", "params": { "proof": pairing::session_proof(&session, "extension") } })).await;
        next(&mut ws).await
    };

    let (r1, r2) = tokio::join!(redeem("ff-race-1", code.clone()), redeem("ff-race-2", code));
    let tokens = [&r1, &r2].iter().filter(|m| m["method"] == "auth.token").count();
    let refused = [&r1, &r2].iter().filter(|m| m["close"] == 4006).count();
    assert_eq!(tokens, 1, "exactly one concurrent redeemer may receive a token: r1={r1}, r2={r2}");
    assert_eq!(refused, 1, "the second concurrent redeemer must be refused with 4006: r1={r1}, r2={r2}");
}

#[tokio::test]
async fn lent_tab_adopts_as_user_owned_and_releases_without_closing_and_stale_disconnect_keeps_replacement() {
    let h = harness().await;
    let port = h.handle.port();
    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();
    let (mut ws1, token, _) = pair_ff_with_code(port, "ff-lent-and-replace", &code).await;
    let entry1 = h.handle.relay.st().drivers.first().cloned().expect("first driver registered");

    // 1. Extension emits an openerless lent tab -> relay adopts with Owner::User and releases via tabs.release (never tabs.close)
    send(
        &mut ws1,
        json!({
            "type": "event",
            "event": "tab.created",
            "params": { "tabId": 77, "openerTabId": null, "windowId": 1, "url": "https://user.personal", "lent": true }
        }),
    )
    .await;

    let attach = next(&mut ws1).await;
    assert_eq!(attach["method"], "tabs.attach");
    assert_eq!(attach["params"]["tabId"], 77);
    send(&mut ws1, json!({ "id": attach["id"], "result": { "tabId": 77, "windowId": 1, "url": "https://user.personal", "helpersVersion": "ffext-helpers-v1" } })).await;
    let frames1 = next(&mut ws1).await;
    assert_eq!(frames1["method"], "tabs.frames");
    send(&mut ws1, json!({ "id": frames1["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://user.personal", "docToken": "dt-77" }] })).await;
    let frames2 = next(&mut ws1).await;
    assert_eq!(frames2["method"], "tabs.frames");
    send(&mut ws1, json!({ "id": frames2["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://user.personal", "docToken": "dt-77" }] })).await;

    let lent_tab_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(id) = h.handle.relay.st().tabs.values().find(|t| t.target_id() == "77").map(|t| t.id()) {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lent tab adopted");
    assert_eq!(h.handle.relay.st().tabs[&lent_tab_id].owner, crate::relay::Owner::User);

    let relay_rel = h.handle.relay.clone();
    let rel_task = tokio::spawn(async move { relay_rel.close_or_release(lent_tab_id).await });
    let rel_cmd = next(&mut ws1).await;
    assert_eq!(rel_cmd["method"], "tabs.release", "lent tab MUST release without closing: {rel_cmd}");
    assert_eq!(rel_cmd["params"]["tabId"], 77);
    send(&mut ws1, json!({ "id": rel_cmd["id"], "result": { "ok": true } })).await;
    assert_eq!(rel_task.await.unwrap().unwrap(), "released");

    // 2. Reconnect with ws2 (replaces entry1 with 4001), then run stale disconnect_driver(&entry1, false):
    // ws2 MUST NOT be closed!
    let (mut ws2, _) = pair_ff_with_token(port, "ff-lent-and-replace", &token).await;
    // Drain any fire-and-forget `tabs.detach` emitted when the released tab driver dropped before the 4001 Close frame.
    let mut closed_code = Value::Null;
    for _ in 0..4 {
        let msg = next(&mut ws1).await;
        if !msg["close"].is_null() {
            closed_code = msg["close"].clone();
            break;
        }
    }
    assert_eq!(closed_code, 4001);
    assert_eq!(h.handle.relay.st().drivers.len(), 1);

    h.handle.relay.disconnect_driver(&entry1, false).await;
    assert_eq!(h.handle.relay.st().drivers.len(), 1, "stale disconnect must not remove replacement driver");
    assert!(
        tokio::time::timeout(Duration::from_millis(120), next(&mut ws2)).await.is_err(),
        "stale disconnect must NEVER close the replacement WebSocket"
    );
}

#[tokio::test]
async fn pair_landing_page_serves_strict_csp_html_on_loopback_and_refuses_remote_peers() {
    let h = harness().await;
    let port = h.handle.port();

    // 1. Loopback GET /pair returns 200 HTML with strict CSP, no-store, no-referrer, and no scripts.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let lower = text.to_ascii_lowercase();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "unexpected status: {text}");
    assert!(lower.contains("content-type: text/html; charset=utf-8\r\n"), "{text}");
    assert!(
        lower.contains("content-security-policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'\r\n"),
        "missing strict CSP: {text}"
    );
    assert!(lower.contains("cache-control: no-store\r\n"), "{text}");
    assert!(lower.contains("referrer-policy: no-referrer\r\n"), "{text}");
    assert!(text.contains("Pairing Firefox with OpenCode Browse"), "{text}");
    assert!(!lower.contains("<script"), "pair landing page must contain zero JavaScript: {text}");

    // 2. Cross-site Sec-Fetch-Site is refused with 403.
    let mut cross = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let cross_req = format!("GET /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n");
    cross.write_all(cross_req.as_bytes()).await.unwrap();
    let mut cross_raw = Vec::new();
    cross.read_to_end(&mut cross_raw).await.unwrap();
    assert!(String::from_utf8_lossy(&cross_raw).starts_with("HTTP/1.1 403 Forbidden\r\n"));

    // 3. Non-GET method on /pair is refused with 405.
    let mut post = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let post_req = format!("POST /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    post.write_all(post_req.as_bytes()).await.unwrap();
    let mut post_raw = Vec::new();
    post.read_to_end(&mut post_raw).await.unwrap();
    assert!(String::from_utf8_lossy(&post_raw).starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

    // 4. Non-loopback peers are refused with 403 Forbidden (both IPv4 and IPv6).
    let remote_v4: std::net::SocketAddr = "203.0.113.10:54321".parse().unwrap();
    let remote_v6: std::net::SocketAddr = "[2001:db8::1]:54321".parse().unwrap();
    assert_eq!(crate::serve::pair_page_response(&remote_v4, &hyper::Method::GET).status(), hyper::StatusCode::FORBIDDEN);
    assert_eq!(crate::serve::pair_page_response(&remote_v6, &hyper::Method::GET).status(), hyper::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn idle_lent_tab_popup_is_not_adopted_and_triggers_extension_release() {
    let h = harness().await;
    let port = h.handle.port();
    let code = pairing::mint_pairing_code(&h.paths, pairing::PAIRING_CODE_TTL_MS, None).unwrap();
    let (mut ws, _token, _) = pair_ff_with_code(port, "ff-idle-lent-popup", &code).await;

    // 1. User lends tab 80.
    send(
        &mut ws,
        json!({
            "type": "event",
            "event": "tab.created",
            "params": { "tabId": 80, "openerTabId": null, "windowId": 1, "url": "https://user.personal", "lent": true }
        }),
    )
    .await;
    let attach = next(&mut ws).await;
    assert_eq!(attach["method"], "tabs.attach");
    send(&mut ws, json!({ "id": attach["id"], "result": { "tabId": 80, "windowId": 1, "url": "https://user.personal", "helpersVersion": "ffext-helpers-v1" } })).await;
    let f1 = next(&mut ws).await;
    send(&mut ws, json!({ "id": f1["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://user.personal", "docToken": "dt-80" }] })).await;
    let f2 = next(&mut ws).await;
    send(&mut ws, json!({ "id": f2["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://user.personal", "docToken": "dt-80" }] })).await;

    let lent_tab_id = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(id) = h.handle.relay.st().tabs.values().find(|t| t.target_id() == "80").map(|t| t.id()) {
                break id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lent tab adopted");
    assert_eq!(h.handle.relay.st().tabs[&lent_tab_id].owner, crate::relay::Owner::User);

    // 2. While lent tab 80 is IDLE, user opens popup 81 from it -> relay MUST NOT adopt and MUST send tabs.release(81).
    send(
        &mut ws,
        json!({
            "type": "event",
            "event": "tab.created",
            "params": { "tabId": 81, "openerTabId": 80, "windowId": 1, "url": "https://personal.popup" }
        }),
    )
    .await;
    let rel_cmd = next(&mut ws).await;
    assert_eq!(rel_cmd["method"], "tabs.release", "idle lent popup must be released back to Firefox: {rel_cmd}");
    assert_eq!(rel_cmd["params"]["tabId"], 81);
    send(&mut ws, json!({ "id": rel_cmd["id"], "result": { "ok": true } })).await;
    assert!(
        h.handle.relay.st().tabs.values().all(|t| t.target_id() != "81"),
        "idle lent popup must never be registered in relay tabs"
    );

    // 3. While lent tab 80 IS busy, popup 82 opened from it IS attached and adopted as an agent tab.
    h.handle.relay.st().tabs.get_mut(&lent_tab_id).unwrap().busy_keys.insert("test".into());
    send(
        &mut ws,
        json!({
            "type": "event",
            "event": "tab.created",
            "params": { "tabId": 82, "openerTabId": 80, "windowId": 1, "url": "https://agent.popup" }
        }),
    )
    .await;
    let popup_attach = next(&mut ws).await;
    assert_eq!(popup_attach["method"], "tabs.attach");
    assert_eq!(popup_attach["params"]["tabId"], 82);
    send(&mut ws, json!({ "id": popup_attach["id"], "result": { "tabId": 82, "windowId": 1, "url": "https://agent.popup", "helpersVersion": "ffext-helpers-v1" } })).await;
    let pf1 = next(&mut ws).await;
    send(&mut ws, json!({ "id": pf1["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://agent.popup", "docToken": "dt-82" }] })).await;
    let pf2 = next(&mut ws).await;
    send(&mut ws, json!({ "id": pf2["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://agent.popup", "docToken": "dt-82" }] })).await;
    let pf3 = next(&mut ws).await;
    send(&mut ws, json!({ "id": pf3["id"], "result": [{ "frameId": 0, "parentFrameId": -1, "url": "https://agent.popup", "docToken": "dt-82" }] })).await;

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if h.handle.relay.st().tabs.values().any(|t| t.target_id() == "82") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("busy lent popup adopted");
}
