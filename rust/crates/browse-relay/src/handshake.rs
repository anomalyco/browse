//! The extension socket (cli/src/relay/extension-handshake.ts). Nothing but the small handshake is accepted until
//! the extension proves it holds this browser's token, or a pending code from `pair`:
//!   extension -> protocol     { protocolVersion, unpaired? }       (an older relay never sees it)
//!   extension -> hello        { profileId, name, pairing: { mode, nonce, ecdh? }, ... }
//!   relay     -> auth.challenge { nonce, proof | ecdh, protocol, capabilities }
//!   extension -> auth.code    { proof }  relay -> auth.token { proof, wrapped }   (code exchange only)
//!   extension -> auth.response { proof }
//! then the extension re-announces its attached tabs (`debugger.attached`) and sends `ready`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use browse_core::ws::{CloseReason as WsCloseReason, WRITE_TIMEOUT, WsActor, WsEvent, WsHandle};
use crate::link::{Link, LinkInfo};
use crate::pairing::{self, Transcript};
use crate::protocol::{
    self, CAPABILITY_TOOLBAR_INTENT, CLOSE_HELLO_OR_LIVENESS, CLOSE_INCOMPATIBLE, CLOSE_PAIRING_FAILED, CLOSE_PAIRING_REQUIRED,
    CLOSE_REPLACED, EVENT_METHODS, EXTENSION_PROTOCOL_VERSION, MIN_EXTENSION_PROTOCOL_VERSION, str_field,
};
use crate::relay::Relay;
use crate::rlog;
use browse_core::rand::{b64url, random_bytes};
use crate::secrets::secrets_equal;

pub const MAX_PRE_AUTH_BYTES: usize = 64 * 1024;
pub const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(10);
pub const UNPAIRED_PRESENCE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Chromium,
    FirefoxWebExt,
}

impl Route {
    pub fn path(self) -> &'static str {
        match self {
            Route::Chromium => protocol::EXTENSION_ROUTE,
            Route::FirefoxWebExt => protocol::FIREFOX_EXTENSION_ROUTE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Token,
    Code,
    Legacy,
    Old,
}

struct Challenge {
    mode: Mode,
    hello: Value,
    key: String,
    extension_nonce: String,
    relay_nonce: String,
    expected: Option<String>,
    code: Option<([u8; 32], Transcript)>,
    issue: Option<String>,
}

struct Closing(u16, String);

fn close<T>(code: u16, reason: impl Into<String>) -> Result<T, Closing> {
    Err(Closing(code, reason.into()))
}

fn valid_nonce(nonce: &str) -> bool {
    (22..=128).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_event(message: &Value) -> bool {
    message.as_object().is_some()
        && message.get("method").and_then(Value::as_str).is_some_and(|m| EVENT_METHODS.contains(&m))
        && message.get("params").is_none_or(Value::is_object)
}

struct Handshake {
    relay: Arc<Relay>,
    peer: SocketAddr,
    origin: Option<String>,
    route: Route,
    saw_protocol: bool,
    challenge: Option<Challenge>,
    out: Vec<Message>,
}

impl Handshake {
    fn phase(&self) -> &'static str {
        match &self.challenge {
            None if self.saw_protocol => "hello",
            None => "protocol",
            Some(c) if c.code.is_some() => "auth.code",
            Some(_) => "auth.response",
        }
    }

    fn send(&mut self, value: Value) {
        self.out.push(Message::Text(value.to_string().into()));
    }

    fn refused(&self) {
        let mut st = self.relay.st();
        st.handshake.pairing_failures += 1;
        st.handshake.last_refused = Some(Instant::now());
    }

    fn refuse<T>(&self, reason: &str, mode: Mode, text: &str) -> Result<T, Closing> {
        self.refused();
        rlog!("extension.rejected", reason = reason, mode = format!("{mode:?}").to_lowercase(), profile = self.profile_name());
        close(CLOSE_PAIRING_FAILED, text)
    }

    fn profile_name(&self) -> Option<String> {
        self.challenge.as_ref().and_then(|c| str_field(&c.hello["params"], "profileName").map(str::to_string))
    }

    /// One pre-pairing message; Ok(Some(hello)) once the extension proved itself.
    fn step(&mut self, message: Value) -> Result<Option<(Value, String)>, Closing> {
        if !is_event(&message) {
            return close(CLOSE_HELLO_OR_LIVENESS, "Extension hello required");
        }
        let method = message["method"].as_str().unwrap_or("").to_string();
        if self.challenge.is_none() {
            if method == "protocol" || method == "hello" {
                let compatibility = protocol::compatibility(message["params"].get("protocolVersion"));
                if !compatibility.compatible {
                    self.relay.st().handshake.mismatch = Some((compatibility.version, self.origin.clone()));
                    let side = if compatibility.version.unwrap_or(0) > EXTENSION_PROTOCOL_VERSION { "extension-newer" } else { "extension-older" };
                    return close(CLOSE_INCOMPATIBLE, format!("Extension protocol incompatible: {side}"));
                }
                self.relay.st().handshake.mismatch = None;
                if method == "protocol" {
                    self.saw_protocol = true;
                    if message["params"]["unpaired"] == true {
                        self.relay.st().handshake.last_unpaired = Some(Instant::now());
                        return close(1000, "Waiting for pairing");
                    }
                    return Ok(None);
                }
            }
            self.challenge = Some(self.challenge_extension(&message)?);
            return Ok(None);
        }
        if self.challenge.as_ref().is_some_and(|c| c.code.is_some()) {
            self.exchange_code(&message)?;
            return Ok(None);
        }
        let challenge = self.challenge.take().expect("checked above");
        let proof = (method == "auth.response").then(|| str_field(&message["params"], "proof")).flatten();
        if !challenge.expected.as_deref().is_some_and(|e| secrets_equal(e, proof)) {
            self.refused();
            rlog!("extension.rejected", reason = "pairing failed", mode = format!("{:?}", challenge.mode).to_lowercase());
            return close(CLOSE_PAIRING_FAILED, "Pairing failed: this browser isn't paired with this relay");
        }
        if let Some(token) = &challenge.issue {
            let _ = pairing::issue_browser_token(&self.relay.paths, &challenge.key, Some(token.clone()), None);
        }
        {
            let mut st = self.relay.st();
            st.handshake.last_unpaired = None;
            st.handshake.last_refused = None;
        }
        Ok(Some((challenge.hello, challenge.key)))
    }

    fn challenge_extension(&mut self, message: &Value) -> Result<Challenge, Closing> {
        let port = self.relay.port;
        if message["method"] != "hello" {
            return close(CLOSE_HELLO_OR_LIVENESS, "Extension hello required");
        }
        let params = &message["params"];
        let pairing = &params["pairing"];
        let Some(extension_nonce) = str_field(pairing, "nonce").map(str::to_string) else {
            self.refused();
            rlog!("extension.rejected", reason = "no pairing (extension too old)", version = str_field(params, "version"));
            return close(CLOSE_PAIRING_REQUIRED, "Pairing required: update browse");
        };
        if !valid_nonce(&extension_nonce) {
            return close(CLOSE_HELLO_OR_LIVENESS, "Invalid pairing nonce");
        }
        let mode = match str_field(pairing, "mode") {
            Some("token") => Mode::Token,
            Some("code") => Mode::Code,
            Some("legacy") => Mode::Legacy,
            _ => Mode::Old,
        };
        if self.route == Route::FirefoxWebExt && matches!(mode, Mode::Legacy | Mode::Old) {
            return close(CLOSE_HELLO_OR_LIVENESS, "Unsupported pairing mode");
        }
        let key = str_field(params, "profileId").map(str::to_string);
        let valid_key = key.as_deref().is_some_and(|k| (1..=64).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
        if mode != Mode::Old && !valid_key {
            return close(CLOSE_HELLO_OR_LIVENESS, "Invalid profile id");
        }
        let relay_nonce = b64url(&random_bytes::<32>());
        let protocol = json!({ "version": EXTENSION_PROTOCOL_VERSION, "min": MIN_EXTENSION_PROTOCOL_VERSION });
        let capabilities = json!([CAPABILITY_TOOLBAR_INTENT]);
        let mut challenge = Challenge {
            mode,
            hello: message.clone(),
            key: key.unwrap_or_default(),
            extension_nonce: extension_nonce.clone(),
            relay_nonce: relay_nonce.clone(),
            expected: None,
            code: None,
            issue: None,
        };
        let paths = &self.relay.paths;
        match mode {
            Mode::Token => {
                let Some(token) = pairing::browser_token(paths, &challenge.key) else {
                    return self.refuse("not paired", mode, "Not paired: run `pair` on the relay's computer and enter the code");
                };
                let route = self.route.path();
                let proof = pairing::pairing_proof_for(&token, "relay", port, route, &relay_nonce, &extension_nonce);
                self.send(json!({ "method": "auth.challenge", "params": { "nonce": relay_nonce, "proof": proof, "protocol": protocol, "capabilities": capabilities } }));
                challenge.expected = Some(pairing::pairing_proof_for(&token, "extension", port, route, &extension_nonce, &relay_nonce));
            }
            Mode::Old => {
                let Some(code) = pairing::legacy_pairing_code(paths) else {
                    return self.refuse("old extension, no shared code", mode, "Pairing failed: update browse, then pair it with the code `pair` prints");
                };
                let proof = pairing::legacy_pairing_proof(&code, "relay", port, &relay_nonce, &extension_nonce);
                self.send(json!({ "method": "auth.challenge", "params": { "nonce": relay_nonce, "proof": proof, "protocol": protocol, "capabilities": capabilities } }));
                challenge.expected = Some(pairing::legacy_pairing_proof(&code, "extension", port, &extension_nonce, &relay_nonce));
            }
            Mode::Code | Mode::Legacy => {
                let extension_key = str_field(pairing, "ecdh").unwrap_or("").to_string();
                let Some(exchange) = pairing::ecdh_exchange(&extension_key) else { return close(CLOSE_HELLO_OR_LIVENESS, "Invalid pairing key") };
                let transcript = Transcript { port, extension_nonce: extension_nonce.clone(), relay_nonce: relay_nonce.clone(), extension_key, relay_key: exchange.public_key.clone() };
                if mode == Mode::Code {
                    self.send(json!({ "method": "auth.challenge", "params": { "nonce": relay_nonce, "ecdh": exchange.public_key, "protocol": protocol, "capabilities": capabilities } }));
                    challenge.code = Some((exchange.secret, transcript));
                } else {
                    let Some(legacy) = pairing::legacy_pairing_code(paths) else {
                        return self.refuse("shared code retired", mode, "The old pairing code is no longer accepted: run `pair` and enter the new code");
                    };
                    let session = pairing::pairing_session_key(&legacy, &exchange.secret, &transcript);
                    let token = pairing::new_browser_token();
                    rlog!("extension.pairing", mode = "legacy");
                    self.send(json!({ "method": "auth.challenge", "params": {
                        "nonce": relay_nonce, "ecdh": exchange.public_key, "proof": pairing::session_proof(&session, "relay"),
                        "wrapped": pairing::wrap_token(&session, &token), "protocol": protocol, "capabilities": capabilities,
                    } }));
                    challenge.expected = Some(pairing::pairing_proof(&token, "extension", port, &extension_nonce, &relay_nonce));
                    challenge.issue = Some(token);
                }
            }
        }
        Ok(challenge)
    }

    fn exchange_code(&mut self, message: &Value) -> Result<(), Closing> {
        let paths = self.relay.paths.clone();
        let challenge = self.challenge.as_mut().expect("a code challenge is pending");
        let (secret, transcript) = challenge.code.take().expect("checked by the caller");
        let proof = (message["method"] == "auth.code").then(|| str_field(&message["params"], "proof")).flatten();
        let route = self.route.path();
        let found = proof.and_then(|proof| {
            pairing::pending_code_keys(&paths)
                .into_iter()
                .map(|key| {
                    let session = pairing::pairing_session_key_for(&key, &secret, &transcript, route);
                    (key, session)
                })
                .find(|(_, session)| secrets_equal(&pairing::session_proof(session, "extension"), Some(proof)))
        });
        let Some((code_key, session)) = found else {
            self.refused();
            let exhausted = pairing::record_pairing_failure(&paths);
            rlog!("extension.rejected", reason = "wrong pairing code", exhausted = exhausted, profile = self.profile_name());
            return close(CLOSE_PAIRING_FAILED, if exhausted { "Too many wrong codes: run `pair` for a new one" } else { "Pairing failed: that code is wrong, used or expired" });
        };
        let receipt = match pairing::consume_pairing_code(&paths, &code_key) {
            Ok(receipt) => receipt,
            Err(pairing::ConsumeCodeError::Absent) => {
                self.refused();
                rlog!("extension.rejected", reason = "pairing code already used or expired", profile = self.profile_name());
                return close(CLOSE_PAIRING_FAILED, "Pairing failed: that code is wrong, used or expired");
            }
            Err(pairing::ConsumeCodeError::Io(e)) => {
                rlog!("extension.error", reason = "pairing code persistence failed", error = e.to_string());
                return close(1011, format!("Could not consume pairing code: {e}"));
            }
        };
        let challenge = self.challenge.as_mut().expect("still pending");
        let driver = (self.route == Route::FirefoxWebExt).then_some("firefox-webext");
        let token = pairing::issue_browser_token_for_driver(&paths, &challenge.key, None, receipt, driver).map_err(|e| Closing(1011, format!("Could not store the token: {e}")))?;
        rlog!("extension.paired", profile = str_field(&challenge.hello["params"], "profileName"));
        let wrapped = pairing::wrap_token(&session, &token);
        let proof = pairing::session_proof(&session, "relay");
        challenge.expected = Some(pairing::pairing_proof_for(&token, "extension", transcript.port, route, &challenge.extension_nonce, &challenge.relay_nonce));
        self.send(json!({ "method": "auth.token", "params": { "proof": proof, "wrapped": wrapped } }));
        Ok(())
    }

    /// `computer`: the name of the computer the browser runs on, and whether it is only its address. `brand`: what the
    /// relay makes of the browser the hello names (`local_brand`). `profile`: the name of its profile on this computer,
    /// when the user turned on the Labs feature (`local_profile`).
    fn accept(&self, hello: &Value, key: String, computer: (String, bool), brand: Brand, profile: Option<String>, ws: WsHandle) -> Arc<Link> {
        let relay = &self.relay;
        let params = &hello["params"];
        let local = crate::origins::is_local_peer(&self.peer);
        let named: String = str_field(params, "name").map(str::trim).unwrap_or("").chars().take(60).collect();
        let said = str_field(params, "browser").map(str::trim).filter(|b| !b.is_empty()).unwrap_or("Browser");
        let previous = relay.st().known.get(&key).map(|known| known.name.clone());
        let browser = browser_label(&brand, said, previous.as_deref(), &computer.0);
        let (name, fallback) = match (named.is_empty(), profile) {
            (false, _) => (named, false),
            (true, Some(profile)) => (profile_label(browser, &profile), false),
            (true, None) => (format!("{browser} on {}", computer.0), computer.1),
        };
        let capabilities: HashSet<String> = params["capabilities"]
            .as_array()
            .map(|list| list.iter().filter_map(Value::as_str).filter(|c| c.len() <= 64).map(str::to_string).collect())
            .unwrap_or_default();
        let (link, replaced) = {
            let mut st = relay.st();
            let (id, name) = st.identify(&relay.paths, &key, &name, fallback);
            st.generation += 1;
            let link = Arc::new(Link::new(
                LinkInfo {
                    key: key.clone(),
                    id,
                    name,
                    generation: st.generation,
                    version: str_field(params, "version").map(str::to_string),
                    build: str_field(params, "build").map(str::to_string),
                    origin: self.origin.clone(),
                    protocol: protocol::compatibility(params.get("protocolVersion")),
                    capabilities,
                    local,
                },
                ws,
                relay.timeouts.clone(),
            ));
            // Swap link, mark the old link closed, and detach its tabs under one lock so concurrent callers never see
            // 0 or 2 links, old tabs paired with the new socket, or new RPCs queued on a superseded socket.
            let replaced = st.links.iter().find(|l| l.key == key).cloned().map(|old| {
                let closing = old.begin_close(CLOSE_REPLACED, "Extension replaced");
                let detached = crate::tabs::detach_link_locked(&mut st, &old).unwrap_or_default();
                (old, closing, detached)
            });
            st.links.push(link.clone());
            (link, replaced)
        };
        if let Some((replaced, (first, waiting), detached)) = replaced {
            replaced.finish_close(first, waiting, CLOSE_REPLACED, "Extension replaced");
            relay.finish_link_closed(&replaced, detached, "Extension replaced");
        }
        rlog!(
            "extension.connected",
            browser = link.id.clone(),
            name = link.name.clone(),
            version = link.version.clone(),
            build = link.build.clone(),
            protocol = link.protocol.version,
            generation = link.generation,
        );
        link
    }
}

async fn send_pre_auth<S>(ws: &mut WebSocketStream<S>, msg: Message, write_timeout: Duration) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    matches!(tokio::time::timeout(write_timeout, ws.send(msg)).await, Ok(Ok(())))
}

fn format_close_reason(reason: WsCloseReason) -> String {
    match reason {
        WsCloseReason::Requested => "closed by the relay".into(),
        WsCloseReason::PeerClosed(Some(code)) => format!("closed ({code})"),
        WsCloseReason::PeerClosed(None) => "closed".into(),
        WsCloseReason::ReadError => "read error".into(),
        WsCloseReason::WriteError => "write error".into(),
        WsCloseReason::WriteTimeout => "write timeout".into(),
        WsCloseReason::InboundOverflow => "inbound queue overflow".into(),
        WsCloseReason::TransportGone => "transport gone".into(),
    }
}

/// Serves one extension WebSocket on `route` until it closes (or hands off to `FfExtTransport`).
pub async fn run<S>(relay: Arc<Relay>, ws: WebSocketStream<S>, peer: SocketAddr, origin: Option<String>, route: Route)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_with_write_timeout(relay, ws, peer, origin, route, WRITE_TIMEOUT).await;
}

pub(crate) async fn run_with_write_timeout<S>(
    relay: Arc<Relay>,
    mut ws: WebSocketStream<S>,
    peer: SocketAddr,
    origin: Option<String>,
    route: Route,
    write_timeout: Duration,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut lookup = Some(tokio::spawn(computer_name(peer)));
    let mut handshake = Handshake { relay: relay.clone(), peer, origin, route, saw_protocol: false, challenge: None, out: Vec::new() };
    let deadline = tokio::time::sleep(PRE_AUTH_TIMEOUT);
    tokio::pin!(deadline);
    let stopped = relay.stopped.notified();
    tokio::pin!(stopped);
    stopped.as_mut().enable();
    let (hello, key) = loop {
        let next = tokio::select! {
            next = ws.next() => next,
            _ = &mut deadline => {
                rlog!("extension.rejected", reason = "handshake timeout", phase = handshake.phase());
                let _ = send_pre_auth(&mut ws, close_frame(1008, "Handshake timed out"), write_timeout).await;
                return;
            }
            _ = &mut stopped => {
                let _ = send_pre_auth(&mut ws, close_frame(1001, "Relay closed"), write_timeout).await;
                return;
            }
        };
        let Some(Ok(message)) = next else { return };
        match message {
            Message::Text(text) => {
                if text.len() > MAX_PRE_AUTH_BYTES {
                    rlog!("extension.rejected", reason = "message too large before pairing", bytes = text.len());
                    let _ = send_pre_auth(&mut ws, close_frame(1009, "Message too large before pairing"), write_timeout).await;
                    return;
                }
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    let _ = send_pre_auth(&mut ws, close_frame(CLOSE_HELLO_OR_LIVENESS, "Extension hello required"), write_timeout).await;
                    return;
                };
                match handshake.step(message) {
                    Ok(None) => {
                        for outgoing in std::mem::take(&mut handshake.out) {
                            if !send_pre_auth(&mut ws, outgoing, write_timeout).await {
                                return;
                            }
                        }
                    }
                    Ok(Some(authed)) => break authed,
                    Err(Closing(code, reason)) => {
                        let _ = send_pre_auth(&mut ws, close_frame(code, &reason), write_timeout).await;
                        return;
                    }
                }
            }
            Message::Binary(bytes) => {
                let reason = if bytes.len() > MAX_PRE_AUTH_BYTES { (1009, "Message too large before pairing") } else { (CLOSE_HELLO_OR_LIVENESS, "Extension hello required") };
                let _ = send_pre_auth(&mut ws, close_frame(reason.0, reason.1), write_timeout).await;
                return;
            }
            Message::Ping(_) => {
                if !matches!(tokio::time::timeout(write_timeout, ws.flush()).await, Ok(Ok(()))) {
                    return;
                }
            }
            Message::Close(_) => return,
            _ => {}
        }
    };
    for outgoing in std::mem::take(&mut handshake.out) {
        if !send_pre_auth(&mut ws, outgoing, write_timeout).await {
            return;
        }
    }
    let computer = match lookup.take() {
        Some(lookup) => lookup.await.unwrap_or_else(|_| (peer.ip().to_string(), true)),
        None => (peer.ip().to_string(), true),
    };
    if route == Route::FirefoxWebExt {
        let params = &hello["params"];
        let named: String = str_field(params, "name").map(str::trim).unwrap_or("").chars().take(60).collect();
        let said = str_field(params, "browser").map(str::trim).filter(|b| !b.is_empty()).unwrap_or("Firefox");
        let name = if named.is_empty() { format!("{said} on {}", computer.0) } else { named };
        let local = crate::origins::is_local_peer(&peer);
        drop(handshake);
        let transport = browse_ffext::FfExtTransport::from_ws(ws);
        if let Err(err) = crate::ffext::register(&relay, transport.clone(), &hello, key, name, local).await {
            rlog!("extension.rejected", reason = err.to_string());
            transport.close(1011, &err.to_string());
        }
        return;
    }
    let brand = local_brand(&relay, &peer, &hello).await;
    let profile = local_profile(&relay, &peer, &hello).await;
    let (handle, mut events) = WsActor::spawn(ws, write_timeout);
    let link = handshake.accept(&hello, key.clone(), computer, brand, profile, handle);
    drop(handshake);
    let paths = relay.paths.clone();
    let id = link.id.clone();
    let name = link.name.clone();
    // File sync (FlushFileBuffers on Windows) runs off the async worker thread.
    let _ = tokio::task::spawn_blocking(move || pairing::touch_browser_pairing(&paths, &key, &id, &name)).await;
    relay.browsers_changed();

    let close_reason = loop {
        tokio::select! {
            next = events.recv() => match next {
                Some(WsEvent::Text(text)) => crate::extension::handle(&relay, &link, &text),
                Some(WsEvent::Pong) => link.pong.notify_one(),
                Some(WsEvent::Closed(reason)) => break format_close_reason(reason),
                None => break String::from("closed"),
            },
            _ = &mut stopped => {
                link.close(1001, "Relay closed");
                break String::from("closed by the relay");
            }
        }
    };
    relay.link_closed(&link, &close_reason);
}

/// How long the name of another computer may take to look up.
const LOOKUP_TIMEOUT: Duration = Duration::from_millis(1500);

/// The computer a browser runs on (cli/src/relay/browser-links.ts computerName): this machine's hostname for a
/// browser here, else the name the network gives the peer's address (Tailscale's MagicDNS answers for its peers),
/// else the address, flagged as a fallback.
async fn computer_name(peer: SocketAddr) -> (String, bool) {
    if crate::origins::is_local_peer(&peer) {
        return (crate::host::short_hostname(), false);
    }
    let ip = peer.ip().to_canonical();
    let lookup = tokio::task::spawn_blocking(move || crate::host::reverse_lookup(ip));
    match tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await {
        Ok(Ok(Some(host))) => match host.trim_end_matches('.').split('.').next().filter(|s| !s.is_empty()) {
            Some(short) => (short.to_string(), false),
            None => (ip.to_string(), true),
        },
        _ => {
            rlog!("extension.name_lookup_failed", address = ip.to_string());
            (ip.to_string(), true)
        }
    }
}

/// What the relay makes of the browser a hello names (`local_brand`).
#[derive(Debug, PartialEq)]
pub(crate) enum Brand {
    /// The hello's own word.
    Hello,
    /// This browser instead.
    Is(String),
    /// Can't tell (the lookup failed, or Helium and another browser that says "Chrome" both have browse): keep the
    /// name this browser already had if it was Helium's, else the hello's word.
    Unsure,
}

/// Helium tells extensions it is Google Chrome, on purpose, so a hello's "Chrome" may be Helium. For a browser on
/// this computer with no name of its own, the browsers here with browse enabled settle it (`helium_among`).
pub(crate) async fn local_brand(relay: &Relay, peer: &SocketAddr, hello: &Value) -> Brand {
    let params = &hello["params"];
    let named = str_field(params, "name").is_some_and(|name| !name.trim().is_empty());
    if named || str_field(params, "browser").map(str::trim) != Some("Chrome") || !crate::origins::is_local_peer(peer) {
        return Brand::Hello;
    }
    let Some(installed) = relay.installed.clone() else { return Brand::Hello };
    match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::task::spawn_blocking(move || installed())).await {
        Ok(Ok(names)) => helium_among(&names),
        _ => {
            rlog!("extension.brand_lookup_failed");
            Brand::Unsure
        }
    }
}

/// From the names of the browsers here with browse enabled: Helium when it's the only one that could say "Chrome".
/// Only Helium is known to send Chrome's brand; Edge, Brave, Opera and Chromium send their own. A Chrome the list
/// can't see (a custom profile folder, say) next to Helium is named Helium too; a name set in settings fixes that.
pub(crate) fn helium_among(installed: &[String]) -> Brand {
    const OWN_BRAND: [&str; 4] = ["Microsoft Edge", "Brave", "Opera", "Chromium"];
    if !installed.iter().any(|name| name == "Helium") {
        return Brand::Hello;
    }
    if installed.iter().all(|name| name == "Helium" || OWN_BRAND.contains(&name.as_str())) { Brand::Is("Helium".into()) } else { Brand::Unsure }
}

/// The Labs feature that names a local browser after its profile; the extension says in its hello that it's on.
pub(crate) const PROFILE_NAMES_LAB: &str = browse_core::features_gen::LAB_PROFILE_NAMES;

/// For a browser on this computer with no name of its own, and the Labs feature on: the name of its profile ("Work"),
/// found by the browse key the hello carries. None when it can't be found in time, and the usual name applies.
pub(crate) async fn local_profile(relay: &Relay, peer: &SocketAddr, hello: &Value) -> Option<String> {
    let params = &hello["params"];
    let named = str_field(params, "name").is_some_and(|name| !name.trim().is_empty());
    let on = params["labs"][PROFILE_NAMES_LAB].as_str() == Some("on");
    if named || !on || !crate::origins::is_local_peer(peer) {
        return None;
    }
    let key = str_field(params, "profileId")?.to_string();
    let lookup = relay.profile_names.clone()?;
    match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::task::spawn_blocking(move || lookup(&key))).await {
        Ok(Ok(Some(profile))) => {
            let profile: String = profile.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(40).collect();
            (!profile.is_empty()).then_some(profile)
        }
        Ok(Ok(None)) => {
            rlog!("extension.profile_not_found");
            None
        }
        _ => {
            rlog!("extension.profile_lookup_failed");
            None
        }
    }
}

/// "Chrome – Work": a local browser named after its profile.
pub(crate) fn profile_label(browser: &str, profile: &str) -> String {
    format!("{browser} – {profile}")
}

/// The browser half of "<browser> on <computer>": `previous` is the name this browser's key already has.
pub(crate) fn browser_label<'a>(brand: &'a Brand, hello: &'a str, previous: Option<&str>, computer: &str) -> &'a str {
    match brand {
        Brand::Hello => hello,
        Brand::Is(name) => name,
        Brand::Unsure if previous == Some(format!("Helium on {computer}").as_str()) => "Helium",
        Brand::Unsure => hello,
    }
}

fn close_frame(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame { code: CloseCode::from(code), reason: reason.to_string().into() }))
}

#[cfg(test)]
mod tests {
    use super::{local_profile, profile_label};
    use crate::paths::Paths;
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[tokio::test]
    async fn only_a_local_unnamed_hello_with_the_lab_on_is_named_after_its_profile() {
        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-profile-{}", browse_core::rand::random_hex(6))));
        let relay = crate::relay::Relay::new(crate::relay::RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: Some(Arc::new(|key: &str| (key == "key-work").then(|| " Work\n".to_string()))),
        })
        .unwrap();
        let local: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let remote: std::net::SocketAddr = "192.0.2.1:1".parse().unwrap();
        let hello = |extra: Value| {
            let mut params = json!({ "browser": "Chrome", "profileId": "key-work", "labs": { "profileNames": "on" } });
            params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({ "method": "hello", "params": params })
        };
        assert_eq!(local_profile(&relay, &local, &hello(json!({}))).await.as_deref(), Some("Work"));
        assert_eq!(local_profile(&relay, &local, &hello(json!({ "labs": {} }))).await, None, "the lab is off");
        assert_eq!(local_profile(&relay, &local, &hello(json!({ "name": "Mine" }))).await, None, "its own name");
        assert_eq!(local_profile(&relay, &remote, &hello(json!({}))).await, None, "another computer");
        assert_eq!(local_profile(&relay, &local, &hello(json!({ "profileId": "other" }))).await, None, "not found");
        assert_eq!(profile_label("Chrome", "Work"), "Chrome – Work");
        assert_eq!(relay.st().identify(&paths, "k", &profile_label("Chrome", "Work"), false).0, "chrome-work");
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn replacing_link_detaches_old_tabs_atomically_and_ignores_stale_close() {
        use super::{Brand, Handshake, Route};
        use crate::relay::{Handoff, TabInit, TabKey, TabTable};
        use browse_core::ws::{WRITE_TIMEOUT, WsActor, WsEvents, WsHandle};
        use std::collections::HashSet;
        use std::sync::OnceLock;
        use tokio::io::DuplexStream;
        use tokio::sync::oneshot;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::protocol::Role;

        async fn handle() -> (WsHandle, WsEvents, DuplexStream) {
            let (server, client) = tokio::io::duplex(256);
            let (ws, events) = WsActor::spawn(WebSocketStream::from_raw_socket(server, Role::Server, None).await, WRITE_TIMEOUT);
            (ws, events, client)
        }

        fn publish_tab(tabs: &mut TabTable, id: i64, key: &str, target: &str) {
            tabs.publish(TabKey { id, link_key: key.into(), target_id: target.into(), chosen: None }, TabInit::test_extension(target, 1));
        }

        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-replace-{}", browse_core::rand::random_hex(6))));
        let relay = crate::relay::Relay::new(crate::relay::RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();
        let local: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let hello = json!({ "method": "hello", "params": { "browser": "Chrome", "profileId": "key-1" } });
        let hs = Handshake { relay: relay.clone(), peer: local, origin: None, route: Route::Chromium, saw_protocol: false, challenge: None, out: Vec::new() };

        let (ws1, _ev1, _c1) = handle().await;
        let link1 = hs.accept(&hello, "key-1".into(), ("host".into(), false), Brand::Hello, None, ws1);
        let (done_tx, mut done_rx) = oneshot::channel();
        {
            let mut st = relay.st();
            publish_tab(&mut st.tabs, 10, "key-1", "T10");
            st.tabs.presented_mut(10).unwrap().epoch = 1;
            st.tabs.start_handoff(10, Handoff {
                id: "h1".into(),
                tab: 10,
                target_id: "T10".into(),
                message: String::new(),
                started_at: String::new(),
                pid: None,
                done: Some(done_tx),
                terminal: Arc::new(OnceLock::new()),
            }).unwrap();
        }

        let (ws2, _ev2, _c2) = handle().await;
        let link2 = hs.accept(&hello, "key-1".into(), ("host".into(), false), Brand::Hello, None, ws2);
        {
            let st = relay.st();
            assert_eq!(st.links.len(), 1);
            assert!(Arc::ptr_eq(&st.links[0], &link2));
            assert!(!st.tabs.contains_key(&10));
            assert!(st.tabs.presented(10).is_none());
            assert!(st.tabs.has_handoff(10));
            assert!(st.tabs.reconnect_owner("key-1", "T10").is_some());
        }
        assert_eq!(done_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));

        publish_tab(&mut relay.st().tabs, 10, "key-1", "T10-v2");
        assert!(!relay.st().tabs.has_handoff(10));
        assert_eq!(done_rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        let (ws3, _ev3, _c3) = handle().await;
        let link3 = Arc::new(crate::link::Link::new(
            crate::link::LinkInfo {
                key: "key-1".into(),
                id: link2.id.clone(),
                name: link2.name.clone(),
                generation: link2.generation + 1,
                version: None,
                build: None,
                origin: None,
                protocol: crate::protocol::compatibility(Some(&json!(crate::protocol::EXTENSION_PROTOCOL_VERSION))),
                capabilities: HashSet::new(),
                local: true,
            },
            ws3,
            relay.timeouts.clone(),
        ));
        let detached2 = {
            let mut st = relay.st();
            let detached = crate::tabs::detach_link_locked(&mut st, &link2).expect("link2 active");
            st.links.push(link3.clone());
            assert!(!st.tabs.contains_key(&10), "old tab must be gone before lock is released");
            detached
        };
        publish_tab(&mut relay.st().tabs, 10, "key-1", "T10-v3");
        relay.finish_link_closed(&link2, detached2, "Extension replaced");
        relay.link_closed(&link2, "late");
        relay.link_closed(&link1, "late");
        {
            let st = relay.st();
            assert_eq!(st.links.len(), 1);
            assert!(Arc::ptr_eq(&st.links[0], &link3));
            assert_eq!(st.tabs.get(&10).map(|t| t.target_id()), Some("T10-v3"));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[tokio::test]
    async fn stale_inventory_link_ready_and_ext_best_effort_do_not_cross_replacement() {
        use super::{Brand, Handshake, Route};
        use crate::relay::{KnownOwner, Owner, Tab, TabInit, TabKey, TabTable};
        use browse_core::ws::{WRITE_TIMEOUT, WsActor, WsEvents, WsHandle};
        use browse_core::{TabOptions, TabState};
        use futures_util::StreamExt as _;
        use std::time::Duration;
        use tokio::io::DuplexStream;
        use tokio::sync::oneshot;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::protocol::Role;

        async fn pair() -> (WsHandle, WsEvents, WebSocketStream<DuplexStream>) {
            let (server, client) = tokio::io::duplex(4096);
            let server_ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let client_ws = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
            let (ws, events) = WsActor::spawn(server_ws, WRITE_TIMEOUT);
            (ws, events, client_ws)
        }

        fn publish_tab(tabs: &mut TabTable, id: i64, key: &str, target: &str) {
            tabs.publish(TabKey { id, link_key: key.into(), target_id: target.into(), chosen: None }, TabInit::test_extension(target, 1));
        }

        let paths = Paths::rooted(std::env::temp_dir().join(format!("browse-relay-stale-{}", browse_core::rand::random_hex(6))));
        let relay = crate::relay::Relay::new(crate::relay::RelayConfig {
            paths: paths.clone(),
            configured_port: 0,
            port: 0,
            host: "127.0.0.1".into(),
            version: "0".into(),
            build_id: String::new(),
            auto_update: None,
            firefox: None,
            installed: None,
            profile_names: None,
        })
        .unwrap();
        let local: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        let hello = json!({
            "method": "hello",
            "params": {
                "browser": "Chrome",
                "profileId": "key-1",
                "protocolVersion": crate::protocol::EXTENSION_PROTOCOL_VERSION,
            }
        });
        let hs = Handshake { relay: relay.clone(), peer: local, origin: None, route: Route::Chromium, saw_protocol: false, challenge: None, out: Vec::new() };

        // 1. Hold link1's link_ready behind an inventory handle, queue ext_best_effort and queue_inventory, then replace with link2.
        let (ws1, _ev1, _peer1) = pair().await;
        let link1 = hs.accept(&hello, "key-1".into(), ("host".into(), false), Brand::Hello, None, ws1);
        let tab = relay.st().relay_tab_id("key-1", 10);
        publish_tab(&mut relay.st().tabs, tab, "key-1", "T10");
        assert!(relay.st().tabs.tombstone("key-1", "T-keep"));
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        link1.announced.lock().unwrap().insert(tab);
        link1.inventory.lock().unwrap().push(tokio::spawn(async move { let _ = gate_rx.await; }));
        let ready1 = tokio::spawn({
            let relay = relay.clone();
            let link1 = link1.clone();
            async move { relay.link_ready(link1).await }
        });
        tokio::task::yield_now().await;

        let (ws2, _ev2, mut peer2) = pair().await;
        // Spawn ext_best_effort and debugger.detached while link1 is active, then replace before the spawned tasks run.
        relay.ext_best_effort(tab, "tabs.remove", json!({}));
        crate::extension::handle(
            &relay,
            &link1,
            &json!({ "method": "debugger.detached", "params": { "tabId": 10, "reason": "canceled_by_user" } }).to_string(),
        );
        let link2 = hs.accept(&hello, "key-1".into(), ("host".into(), false), Brand::Hello, None, ws2);
        // Restore tab 10 under link2 and keep a restorable/reconnect entry that stale link1 must not wipe.
        {
            let mut st = relay.st();
            publish_tab(&mut st.tabs, tab, "key-1", "T10-v2");
            let seeded = crate::registry::PersistedTab {
                tab: 20,
                local_tab: Some(20),
                target_id: "T20".into(),
                browser_key: "key-1".into(),
                opener: None,
                options: TabOptions::default(),
                created_at: String::new(),
                chosen: None,
                lent: false,
            };
            st.load_restorable(vec![seeded]);
            assert!(st.tabs.insert_reconnect("T-pending".into(), KnownOwner {
                tab: 30,
                owner: Owner::Relay,
                browser: "key-1".into(),
                options: TabOptions::default(),
                opener: None,
                state: Arc::new(TabState::default()),
                created_at: String::new(),
                chosen: None,
            }));
        }
        // Release link1's link_ready and also run a stale queue_inventory on a ready link1 targeting seeded tab 20.
        let _ = gate_tx.send(());
        ready1.await.unwrap();
        assert!(!link1.is_ready(), "superseded link must not be marked ready");
        link1.mark_ready();
        relay.queue_inventory(&link1, 20, true);
        let handles: Vec<_> = std::mem::take(&mut *link1.inventory.lock().unwrap());
        for handle in handles {
            handle.await.unwrap();
        }
        // Stale tabs.removed and debugger_detached from link1 must also be ignored.
        crate::extension::handle(&relay, &link1, &json!({ "method": "tabs.removed", "params": { "tabId": 10 } }).to_string());
        relay.debugger_detached(&link1, tab, &json!({ "reason": "replaced_with_devtools" })).await;
        relay.debugger_detached(&link1, tab, &json!({ "reason": "target_closed", "blocked": true, "protectedUi": true })).await;
        relay.debugger_detached(&link1, tab, &json!({ "reason": "target_closed", "reattached": true })).await;
        // Let any spawned ext_best_effort and debugger.detached tasks run against the now-superseded link1.
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link2));
            assert_eq!(st.tabs.get(&tab).map(|t| t.target_id()), Some("T10-v2"), "stale link1 must not remove link2's restored tab");
            let ext = st.tabs.get(&tab).and_then(Tab::extension).expect("extension tab");
            assert!(!ext.attach.is_detached() && !ext.attach.is_protected_ui() && !ext.attach.is_reattaching(), "stale debugger_detached must not mutate link2's restored tab");
            assert!(st.tabs.is_tombstoned("key-1", "T-keep"), "stale link_ready must not clear link2's tombstones");
            assert!(st.tabs.reconnect_owner("key-1", "T-pending").is_some(), "stale link_ready must not clear link2's reconnect_owners");
            assert!(st.tabs.restorable("key-1", "T20").is_some() && st.local_tab_for(&link2, 20).is_some(), "stale queue_inventory must not release seeded tab 20");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(40), peer2.next()).await.is_err(),
            "peer2 must not receive RPCs from stale link1"
        );

        // 2. link2 completes link_ready with a lost tab, then link3 replaces link2 before the spawned reattach runs.
        assert_eq!(relay.st().relay_tab_id("key-1", 30), 30);
        let (ws3, _ev3, mut peer3) = pair().await;
        relay.link_ready(link2.clone()).await;
        let link3 = hs.accept(&hello, "key-1".into(), ("host".into(), false), Brand::Hello, None, ws3);
        publish_tab(&mut relay.st().tabs, tab, "key-1", "T10-v3");
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let st = relay.st();
            assert!(st.is_current_link(&link3));
            assert_eq!(st.tabs.get(&tab).map(|t| t.target_id()), Some("T10-v3"));
            assert_eq!(
                st.tabs.reconnect_owner("key-1", "T-pending").map(|k| (k.tab, k.owner)),
                Some((30, Owner::Relay)),
                "rapid replacement must retain tab 30's reconnect ownership for link3",
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(40), peer3.next()).await.is_err(),
            "peer3 must not receive RPCs from stale link2 lost-tab reattach"
        );

        // 3. link3 recovers tab 30 with its preserved ownership, and drops a record that fails definitively.
        assert_eq!(relay.st().relay_tab_id("key-1", 31), 31);
        assert!(relay.st().tabs.insert_reconnect("T-gone".into(), KnownOwner {
            tab: 31,
            owner: Owner::Relay,
            browser: "key-1".into(),
            options: TabOptions::default(),
            opener: None,
            state: Arc::new(TabState::default()),
            created_at: String::new(),
            chosen: None,
        }));
        link3.announced.lock().unwrap().insert(tab);
        relay.link_ready(link3.clone()).await;
        let recover_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let done = {
                let st = relay.st();
                st.tabs.contains_key(&30) && st.tabs.reconnect_owner("key-1", "T-gone").is_none()
            };
            if done {
                break;
            }
            assert!(tokio::time::Instant::now() < recover_deadline, "link3 should settle lost tabs 30 and 31");
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer3.next()).await else { continue };
            let frame = next.expect("peer3 open").expect("ws frame");
            let tokio_tungstenite::tungstenite::Message::Text(text) = frame else { continue };
            let msg: serde_json::Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(serde_json::Value::as_u64) else { continue };
            if msg.pointer("/params/tabId").and_then(serde_json::Value::as_i64) == Some(31) {
                link3.handle_response(&json!({ "id": id, "error": "Cannot attach to this target" }));
                tokio::task::yield_now().await;
                continue;
            }
            let is_target_info = msg.get("method").and_then(serde_json::Value::as_str) == Some("debugger.sendCommand")
                && msg.pointer("/params/method").and_then(serde_json::Value::as_str) == Some("Target.getTargetInfo");
            let result = if is_target_info {
                json!({ "targetInfo": { "targetId": "T-pending", "type": "page", "url": "about:blank", "title": "" } })
            } else {
                json!({})
            };
            link3.handle_response(&json!({ "id": id, "result": result }));
            tokio::task::yield_now().await;
        }
        {
            let st = relay.st();
            let recovered = st.tabs.get(&30).expect("tab 30 recovered by link3");
            assert_eq!(recovered.target_id(), "T-pending");
            assert_eq!(recovered.owner, Owner::Relay);
            assert!(st.tabs.reconnect_owner("key-1", "T-pending").is_none(), "published reattach must clear reconnect_owners");
            assert!(st.tabs.reconnect_owner("key-1", "T-gone").is_none(), "definitive failure on current link must clear reconnect_owners");
        }

        // 4. A delayed MissingTab reply to a stale close must not remove a replacement target on the same link.
        let close_task = tokio::spawn({
            let relay = relay.clone();
            async move { relay.close_or_release(tab).await }
        });
        let close_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let close_id = loop {
            assert!(tokio::time::Instant::now() < close_deadline, "expected tabs.remove for tab {tab}");
            let Ok(next) = tokio::time::timeout(Duration::from_millis(50), peer3.next()).await else { continue };
            let frame = next.expect("peer3 open").expect("ws frame");
            let tokio_tungstenite::tungstenite::Message::Text(text) = frame else { continue };
            let msg: serde_json::Value = serde_json::from_str(text.as_str()).expect("json rpc");
            let Some(id) = msg.get("id").and_then(serde_json::Value::as_u64) else { continue };
            if msg.get("method").and_then(serde_json::Value::as_str) == Some("tabs.remove")
                && msg.pointer("/params/tabId").and_then(serde_json::Value::as_i64) == Some(10)
            {
                break id;
            }
            link3.handle_response(&json!({ "id": id, "result": {} }));
        };
        publish_tab(&mut relay.st().tabs, tab, "key-1", "T10-v4");
        link3.handle_response(&json!({ "id": close_id, "error": "No tab with given id 10." }));
        assert_eq!(close_task.await.unwrap().unwrap(), "closed");
        {
            let st = relay.st();
            assert_eq!(st.tabs.get(&tab).map(|t| t.target_id()), Some("T10-v4"), "stale close MissingTab must spare replacement target");
            assert!(!st.tabs.is_closing(tab));
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }
}
