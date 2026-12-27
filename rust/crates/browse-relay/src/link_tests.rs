//! Extension WebSocket link transport tests.

use super::*;

#[tokio::test]
async fn stalled_write_drops_link_even_while_extension_sends_keepalives() {
    use crate::handshake::{Route, run_with_write_timeout};
    use crate::link::RpcError;
    use tokio_tungstenite::tungstenite::protocol::Role;

    let h = harness().await;
    let relay = h.handle.relay.clone();
    let port = h.handle.port();
    let profile = "profile-stalled-write";
    let token = pairing::issue_browser_token(&h.paths, profile, None, None).unwrap();
    let (server_io, client_io) = tokio::io::duplex(256);
    let server_ws = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let mut client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let peer: std::net::SocketAddr = "127.0.0.1:42424".parse().unwrap();
    let runner = tokio::spawn(run_with_write_timeout(relay.clone(), server_ws, peer, Some(origin()), Route::Chromium, Duration::from_millis(100)));
    let nonce = b64url(&random_bytes::<32>());
    client.send(Message::Text(hello(profile, "token", &nonce, None).to_string().into())).await.unwrap();
    let challenge: Value = match client.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        other => panic!("expected challenge, got {other:?}"),
    };
    let relay_nonce = challenge["params"]["nonce"].as_str().unwrap();
    let proof = pairing::pairing_proof(&token, "extension", port, &nonce, relay_nonce);
    client.send(Message::Text(json!({ "method": "auth.response", "params": { "proof": proof } }).to_string().into())).await.unwrap();
    client.send(Message::Text(json!({ "method": "ready" }).to_string().into())).await.unwrap();
    eventually("link ready", || relay.st().connected()).await;

    // Peer stops reading while still sending small keepalives on the independent duplex direction.
    let keepalive = tokio::spawn(async move {
        let pong = Message::Text(String::from(r#"{"method":"pong"}"#).into());
        while client.send(pong.clone()).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let link = relay.st().links[0].clone();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        link.call("ping", json!({ "pad": "x".repeat(4096) }), Some(Duration::from_secs(10))),
    )
    .await
    .expect("stalled call must fail promptly");
    assert!(matches!(result, Err(RpcError::Closed { .. })), "expected Closed, got {result:?}");
    eventually("stalled link removed", || relay.st().links.is_empty()).await;
    keepalive.abort();
    tokio::time::timeout(Duration::from_secs(2), runner).await.expect("runner exits").unwrap();
}
