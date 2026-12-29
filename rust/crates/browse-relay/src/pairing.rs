//! Pairing the relay with browsers (cli/src/relay/browser-pairing.ts; the extension's half is
//! src/background/pairing.ts). `pair` mints a short single-use code, kept only as a slow hash; an extension exchanges
//! it once over ephemeral ECDH for a token of its own, then proves the token with HMACs over fresh nonces on every
//! connection.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use hmac::{Hmac, Mac};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::paths::{self, Paths};
use browse_core::rand::{b64url, from_b64url, random_bytes};
use browse_core::time::now_ms;

pub const CONTEXT: &str = crate::protocol::PAIRING_SCHEME;
const LEGACY_CONTEXT: &str = "opencode-browser-pairing-v2";
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LENGTH: usize = 8;
const CODE_KEY_ITERATIONS: u32 = 100_000;
pub const PAIRING_CODE_TTL_MS: u64 = 10 * 60_000;
pub const BUNDLED_PAIRING_CODE_TTL_MS: u64 = 60 * 60_000;
pub const MAX_PAIRING_FAILURES: u32 = 5;
const MAX_PENDING_CODES: usize = 5;

/// The pairing files are one JSON map (or list) each, changed by reading it, editing it and writing it back. Two
/// changes at once on the same data directory (a second browser pairing while the first is being recorded, an
/// extension spending a code while another is minted) would otherwise each write a map missing the other's change:
/// the lost browser is then refused on its next connection. Locking per data directory keeps concurrent relays
/// (and parallel tests in separate temp directories) from serializing behind each other's disk flushes.
static PAIRING_WRITES: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn pairing_write_lock_for(dir: &Path) -> Arc<Mutex<()>> {
    PAIRING_WRITES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(dir.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[cfg(test)]
fn pairing_write_lock(paths: &Paths) -> Arc<Mutex<()>> {
    pairing_write_lock_for(&paths.data)
}

/// Exclusive cross-process OS advisory file lock guard (releases via `File::unlock` on drop).
pub(crate) struct FileLockGuard(std::fs::File);

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(crate) fn acquire_file_lock(lock_path: &Path) -> std::io::Result<FileLockGuard> {
    if let Some(parent) = lock_path.parent()
        && !parent.exists()
    {
        paths::ensure_private_dir(parent)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(lock_path)?;
    file.lock()?;
    Ok(FileLockGuard(file))
}

/// Runs a pairing-codes read-modify-write transaction under BOTH the per-directory in-process mutex
/// and a shared cross-process OS filesystem lock (`pairing-codes.lock`).
fn with_pending_codes_lock<T>(paths: &Paths, f: impl FnOnce() -> T) -> std::io::Result<T> {
    let lock = pairing_write_lock_for(&paths.state);
    let _in_proc = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _file_lock = acquire_file_lock(&paths.state.join("pairing-codes.lock"))?;
    Ok(f())
}

/// Runs a browser-tokens read-modify-write transaction under BOTH the per-directory in-process mutex
/// and a shared cross-process OS filesystem lock (`browser-tokens.lock`).
fn with_browser_tokens_lock<T>(paths: &Paths, f: impl FnOnce() -> T) -> std::io::Result<T> {
    let lock = pairing_write_lock_for(&paths.data);
    let _in_proc = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let _file_lock = acquire_file_lock(&paths.data.join("browser-tokens.lock"))?;
    Ok(f())
}

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

// ---- codes ----------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PendingCodes {
    #[serde(default)]
    codes: Vec<PendingCode>,
    #[serde(default)]
    failures: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingCode {
    key: String,
    expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt: Option<String>,
}

/// A typed code in canonical form (8 characters, I/L read as 1, O as 0), or None.
pub fn normalize_pairing_code(input: &str) -> Option<String> {
    let code: String = input
        .to_uppercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c {
            'I' | 'L' => '1',
            'O' => '0',
            other => other,
        })
        .collect();
    (code.len() == CODE_LENGTH && code.bytes().all(|b| CROCKFORD.contains(&b))).then_some(code)
}

/// ABCD-EFGH
pub fn format_pairing_code(code: &str) -> String {
    code.as_bytes().chunks(4).map(|chunk| String::from_utf8_lossy(chunk).into_owned()).collect::<Vec<_>>().join("-")
}

/// The slow hash both sides derive and the relay stores: PBKDF2-SHA256, hex.
pub fn pairing_code_key(code: &str) -> String {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(code.as_bytes(), format!("{CONTEXT}|code").as_bytes(), CODE_KEY_ITERATIONS, &mut key);
    key.iter().map(|b| format!("{b:02x}")).collect()
}

fn read_pending(paths: &Paths, now: u64) -> PendingCodes {
    let mut pending: PendingCodes = paths::read_json(&paths.pairing_codes()).unwrap_or_default();
    pending.codes.retain(|entry| entry.key.len() == 64 && entry.key.bytes().all(|b| b.is_ascii_hexdigit()) && entry.expires_at >= now);
    pending
}

fn write_pending(paths: &Paths, pending: &PendingCodes) -> std::io::Result<()> {
    if pending.codes.is_empty() && pending.failures == 0 {
        return match std::fs::remove_file(paths.pairing_codes()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    paths::write_private_json(&paths.pairing_codes(), pending)
}

/// A new single-use code, valid for `ttl_ms`; only its slow hash is stored. The oldest pending codes go past five.
pub fn mint_pairing_code(paths: &Paths, ttl_ms: u64, receipt: Option<&str>) -> std::io::Result<String> {
    // Derive the slow PBKDF2 key outside the write lock so other pairing writes don't queue behind 100k hashes.
    let code: String = random_bytes::<CODE_LENGTH>().iter().map(|b| CROCKFORD[(b & 31) as usize] as char).collect();
    let key = pairing_code_key(&code);
    with_pending_codes_lock(paths, || {
        let now = now_ms();
        let mut pending = read_pending(paths, now);
        pending.codes.push(PendingCode { key, expires_at: now + ttl_ms, receipt: receipt.map(str::to_string) });
        let skip = pending.codes.len().saturating_sub(MAX_PENDING_CODES);
        let codes = pending.codes.split_off(skip);
        write_pending(paths, &PendingCodes { codes, failures: 0 })
    })??;
    Ok(code)
}

pub fn pending_code_keys(paths: &Paths) -> Vec<String> {
    read_pending(paths, now_ms()).codes.into_iter().map(|entry| entry.key).collect()
}

#[derive(Debug)]
pub enum ConsumeCodeError {
    /// The pairing code was missing, expired, or already consumed by another caller.
    Absent,
    /// Durable removal from disk failed; callers MUST NOT issue a token.
    Io(std::io::Error),
}

/// Atomically rechecks under the write lock that `key` is still pending and unexpired, removes it,
/// durably persists the updated pending-codes file, and returns its optional receipt.
/// Distinguishes `Ok(None)` (receipt-less code consumed) from `Err(Absent)` and `Err(Io(_))`.
pub fn consume_pairing_code(paths: &Paths, key: &str) -> Result<Option<String>, ConsumeCodeError> {
    with_pending_codes_lock(paths, || {
        let pending = read_pending(paths, now_ms());
        let Some(pos) = pending.codes.iter().position(|entry| entry.key == key) else {
            return Err(ConsumeCodeError::Absent);
        };
        let mut codes = pending.codes;
        let removed = codes.remove(pos);
        write_pending(paths, &PendingCodes { codes, failures: 0 }).map_err(ConsumeCodeError::Io)?;
        Ok(removed.receipt)
    })
    .map_err(ConsumeCodeError::Io)?
}

/// Counts a wrong code; at the limit every pending code is thrown away. Returns whether that happened.
pub fn record_pairing_failure(paths: &Paths) -> bool {
    with_pending_codes_lock(paths, || {
        let pending = read_pending(paths, now_ms());
        let failures = pending.failures + 1;
        let exhausted = failures >= MAX_PAIRING_FAILURES;
        let had = !pending.codes.is_empty();
        let next = if exhausted { PendingCodes::default() } else { PendingCodes { codes: pending.codes, failures } };
        let _ = write_pending(paths, &next);
        exhausted && had
    })
    .unwrap_or(false)
}

/// Writes a fresh code into an unpacked extension (relay-pairing.json), which exchanges it once for its token.
pub fn write_extension_pairing(extension_dir: &Path, code: &str, port: Option<u16>) -> std::io::Result<()> {
    let mut value = serde_json::json!({ "code": code });
    if let Some(port) = port {
        value["port"] = port.into();
    }
    paths::write_private_json(&extension_dir.join("relay-pairing.json"), &value)
}

// ---- tokens ---------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPairing {
    pub token: String,
    pub paired_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
}

fn valid_token(token: &str) -> bool {
    token.len() == 43 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Paired browsers by profile key.
pub fn read_browser_pairings(paths: &Paths) -> BTreeMap<String, BrowserPairing> {
    let raw: BTreeMap<String, serde_json::Value> = paths::read_json(&paths.browser_tokens()).unwrap_or_default();
    raw.into_iter()
        .filter_map(|(key, value)| serde_json::from_value::<BrowserPairing>(value).ok().filter(|p| valid_token(&p.token)).map(|p| (key, p)))
        .collect()
}

fn write_browser_pairings(paths: &Paths, pairings: &BTreeMap<String, BrowserPairing>) -> std::io::Result<()> {
    paths::write_private_json(&paths.browser_tokens(), pairings)
}

pub fn browser_token(paths: &Paths, key: &str) -> Option<String> {
    read_browser_pairings(paths).remove(key).map(|p| p.token)
}

pub fn new_browser_token() -> String {
    b64url(&random_bytes::<32>())
}

/// A token for the browser with this profile key (the given one, or a new one), replacing any it had.
pub fn issue_browser_token(paths: &Paths, key: &str, token: Option<String>, receipt: Option<String>) -> std::io::Result<String> {
    issue_browser_token_for_driver(paths, key, token, receipt, None)
}

/// Like `issue_browser_token`, recording which driver protocol paired this profile (e.g. `"firefox-webext"`).
pub fn issue_browser_token_for_driver(
    paths: &Paths,
    key: &str,
    token: Option<String>,
    receipt: Option<String>,
    driver: Option<&str>,
) -> std::io::Result<String> {
    with_browser_tokens_lock(paths, || {
        let token = token.unwrap_or_else(new_browser_token);
        let mut pairings = read_browser_pairings(paths);
        pairings.insert(
            key.to_string(),
            BrowserPairing {
                token: token.clone(),
                paired_at: now_ms(),
                receipt,
                last_seen: None,
                id: None,
                name: None,
                driver: driver.map(str::to_string),
            },
        );
        write_browser_pairings(paths, &pairings)?;
        Ok(token)
    })?
}

pub fn touch_browser_pairing(paths: &Paths, key: &str, id: &str, name: &str) {
    touch_browser_pairing_for_driver(paths, key, id, name, None);
}

pub fn touch_browser_pairing_for_driver(paths: &Paths, key: &str, id: &str, name: &str, driver: Option<&str>) {
    let _ = with_browser_tokens_lock(paths, || {
        let mut pairings = read_browser_pairings(paths);
        if let Some(entry) = pairings.get_mut(key) {
            entry.last_seen = Some(now_ms());
            entry.id = Some(id.to_string());
            entry.name = Some(name.to_string());
            if let Some(driver) = driver {
                entry.driver = Some(driver.to_string());
            }
            let _ = write_browser_pairings(paths, &pairings);
        }
    });
}

/// Deletes a browser's token; true when it had one.
pub fn revoke_browser_token(paths: &Paths, key: &str) -> std::io::Result<bool> {
    with_browser_tokens_lock(paths, || {
        let mut pairings = read_browser_pairings(paths);
        if pairings.remove(key).is_none() {
            return Ok(false);
        }
        write_browser_pairings(paths, &pairings)?;
        Ok(true)
    })?
}

// ---- the old shared code --------------------------------------------------------------------------------------

pub fn legacy_pairing_code(paths: &Paths) -> Option<String> {
    let code = std::fs::read_to_string(paths.legacy_pairing_code()).ok()?.trim().to_string();
    (code.len() == 32 && code.bytes().all(|b| CROCKFORD.contains(&b))).then_some(code)
}

pub fn remove_legacy_pairing_code(paths: &Paths) -> bool {
    let existed = legacy_pairing_code(paths).is_some();
    let _ = std::fs::remove_file(paths.legacy_pairing_code());
    existed
}

pub fn legacy_pairing_proof(code: &str, role: &str, port: u16, own_nonce: &str, peer_nonce: &str) -> String {
    let message = format!("{LEGACY_CONTEXT}|{role}|{}|{peer_nonce}|{own_nonce}", endpoint(port, crate::protocol::EXTENSION_ROUTE));
    b64url(&hmac(code.as_bytes(), &[message.as_bytes()]))
}

// ---- the handshake --------------------------------------------------------------------------------------------

fn endpoint(port: u16, route: &str) -> String {
    format!("127.0.0.1:{port}{route}")
}

/// HMAC(token, context | role | endpoint | peer nonce | own nonce) bound to `/extension`.
pub fn pairing_proof(token: &str, role: &str, port: u16, own_nonce: &str, peer_nonce: &str) -> String {
    pairing_proof_for(token, role, port, crate::protocol::EXTENSION_ROUTE, own_nonce, peer_nonce)
}

/// HMAC(token, context | role | endpoint | peer nonce | own nonce) bound to an explicit relay route.
pub fn pairing_proof_for(token: &str, role: &str, port: u16, route: &str, own_nonce: &str, peer_nonce: &str) -> String {
    let message = format!("{CONTEXT}|{role}|{}|{peer_nonce}|{own_nonce}", endpoint(port, route));
    b64url(&hmac(token.as_bytes(), &[message.as_bytes()]))
}

pub struct EcdhExchange {
    pub public_key: String,
    pub secret: [u8; 32],
}

/// The relay's half of an ephemeral P-256 exchange with the extension's public key (uncompressed, base64url).
pub fn ecdh_exchange(peer_public_key: &str) -> Option<EcdhExchange> {
    let peer = from_b64url(peer_public_key)?;
    if peer.len() != 65 || peer[0] != 4 {
        return None;
    }
    let peer = p256::PublicKey::from_sec1_bytes(&peer).ok()?;
    let secret = loop {
        if let Ok(key) = p256::SecretKey::from_slice(&random_bytes::<32>()) {
            break key;
        }
    };
    let public_key = b64url(secret.public_key().to_encoded_point(false).as_bytes());
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer.as_affine());
    Some(EcdhExchange { public_key, secret: (*shared.raw_secret_bytes()).into() })
}

#[derive(Debug, Clone)]
pub struct Transcript {
    pub port: u16,
    pub extension_nonce: String,
    pub relay_nonce: String,
    pub extension_key: String,
    pub relay_key: String,
}

/// HMAC keyed by the code's key material over the ECDH secret and everything both sides sent (`/extension`).
pub fn pairing_session_key(material: &str, secret: &[u8], transcript: &Transcript) -> [u8; 32] {
    pairing_session_key_for(material, secret, transcript, crate::protocol::EXTENSION_ROUTE)
}

/// HMAC keyed by the code's key material over the ECDH secret and transcript, bound to `route`.
pub fn pairing_session_key_for(material: &str, secret: &[u8], transcript: &Transcript, route: &str) -> [u8; 32] {
    let text = format!(
        "{CONTEXT}|session|{}|{}|{}|{}|{}|",
        endpoint(transcript.port, route),
        transcript.extension_nonce,
        transcript.relay_nonce,
        transcript.extension_key,
        transcript.relay_key
    );
    hmac(material.as_bytes(), &[text.as_bytes(), secret])
}

pub fn session_proof(session_key: &[u8], role: &str) -> String {
    b64url(&hmac(session_key, &[format!("{CONTEXT}|proof|{role}").as_bytes()]))
}

/// A token masked for the extension: its 32 bytes XOR HMAC(session key, "wrap").
pub fn wrap_token(session_key: &[u8], token: &str) -> String {
    let mask = hmac(session_key, &[format!("{CONTEXT}|wrap").as_bytes()]);
    let bytes = from_b64url(token).unwrap_or_default();
    b64url(&bytes.iter().zip(mask.iter()).map(|(b, m)| b ^ m).collect::<Vec<_>>())
}

pub fn unwrap_token(session_key: &[u8], wrapped: &str) -> Option<String> {
    let bytes = from_b64url(wrapped).filter(|b| b.len() == 32)?;
    let mask = hmac(session_key, &[format!("{CONTEXT}|wrap").as_bytes()]);
    Some(b64url(&bytes.iter().zip(mask.iter()).map(|(b, m)| b ^ m).collect::<Vec<_>>()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> Paths {
        Paths::rooted(std::env::temp_dir().join(format!("browse-relay-pairing-{}", browse_core::rand::random_hex(6))))
    }

    #[test]
    fn codes_normalize_and_format() {
        assert_eq!(normalize_pairing_code("abcd-efgh").as_deref(), Some("ABCDEFGH"));
        assert_eq!(normalize_pairing_code("oiL1 2345").as_deref(), Some("01112345"));
        assert_eq!(normalize_pairing_code("ABCDEFGU"), None);
        assert_eq!(format_pairing_code("ABCDEFGH"), "ABCD-EFGH");
    }

    #[test]
    fn minted_codes_are_single_use() {
        let paths = temp_paths();
        let code = mint_pairing_code(&paths, PAIRING_CODE_TTL_MS, Some("r1")).unwrap();
        let key = pairing_code_key(&code);
        assert_eq!(pending_code_keys(&paths), vec![key.clone()]);
        assert_eq!(consume_pairing_code(&paths, &key).unwrap().as_deref(), Some("r1"));
        assert!(matches!(consume_pairing_code(&paths, &key), Err(ConsumeCodeError::Absent)));
        assert!(pending_code_keys(&paths).is_empty());
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn wrong_codes_exhaust_pending() {
        let paths = temp_paths();
        mint_pairing_code(&paths, PAIRING_CODE_TTL_MS, None).unwrap();
        for _ in 0..4 {
            assert!(!record_pairing_failure(&paths));
        }
        assert!(record_pairing_failure(&paths));
        assert!(pending_code_keys(&paths).is_empty());
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn wrap_round_trips() {
        let key = [7u8; 32];
        let token = new_browser_token();
        assert_eq!(unwrap_token(&key, &wrap_token(&key, &token)), Some(token));
    }

    /// The relay records the first browser (last seen, id, name) while another browser's token is being issued.
    /// Both changes read and write the whole pairings file, so one must not write back a map missing the other's.
    #[test]
    fn pairing_two_browsers_at_once_keeps_both_tokens() {
        let paths = temp_paths();
        let first = issue_browser_token(&paths, "first", None, None).unwrap();
        let recording = {
            let paths = paths.clone();
            std::thread::spawn(move || {
                for _ in 0..300 {
                    touch_browser_pairing(&paths, "first", "chrome", "Chrome");
                }
            })
        };
        let mut second = Vec::new();
        for n in 0..20 {
            let key = format!("second-{n}");
            second.push((key.clone(), issue_browser_token(&paths, &key, None, None).unwrap()));
        }
        recording.join().unwrap();
        let pairings = read_browser_pairings(&paths);
        assert_eq!(pairings.get("first").map(|p| p.token.as_str()), Some(first.as_str()));
        for (key, token) in second {
            assert_eq!(pairings.get(&key).map(|p| p.token.as_str()), Some(token.as_str()), "{key} was lost");
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn pairing_write_locks_are_isolated_per_data_dir() {
        let a = temp_paths();
        let b = temp_paths();
        let lock_a = pairing_write_lock(&a);
        let lock_b = pairing_write_lock(&b);
        assert!(Arc::ptr_eq(&lock_a, &pairing_write_lock(&a)));
        assert!(!Arc::ptr_eq(&lock_a, &lock_b));
        let _held = lock_a.lock().unwrap();
        assert!(lock_b.try_lock().is_ok(), "a lock on one data dir must not block another");
    }

    #[test]
    fn route_bound_proofs_and_session_keys_differ() {
        let token = new_browser_token();
        let chrome = pairing_proof(&token, "extension", 19988, "ext-nonce-12345678901234", "rel-nonce-12345678901234");
        let ff = pairing_proof_for(&token, "extension", 19988, crate::protocol::FIREFOX_EXTENSION_ROUTE, "ext-nonce-12345678901234", "rel-nonce-12345678901234");
        assert_ne!(chrome, ff, "proofs must be bound to their route to stop cross-route replay");

        let transcript = Transcript {
            port: 19988,
            extension_nonce: "ext-nonce-12345678901234".into(),
            relay_nonce: "rel-nonce-12345678901234".into(),
            extension_key: "ek".into(),
            relay_key: "rk".into(),
        };
        let s_chrome = pairing_session_key("mat", &[3u8; 32], &transcript);
        let s_ff = pairing_session_key_for("mat", &[3u8; 32], &transcript, crate::protocol::FIREFOX_EXTENSION_ROUTE);
        assert_ne!(s_chrome, s_ff);
    }

    #[test]
    fn consume_pairing_code_is_atomic_under_concurrency_and_distinguishes_receiptless_absent_and_io() {
        let paths = temp_paths();
        let code = mint_pairing_code(&paths, PAIRING_CODE_TTL_MS, None).unwrap();
        let key = pairing_code_key(&code);

        // Concurrent redemption across 8 threads: exactly one gets Ok(None) (consumed without receipt),
        // the remaining 7 get Err(ConsumeCodeError::Absent).
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let p = paths.clone();
            let k = key.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                consume_pairing_code(&p, &k)
            }));
        }
        let mut ok_none = 0usize;
        let mut absent = 0usize;
        for h in handles {
            match h.join().unwrap() {
                Ok(None) => ok_none += 1,
                Err(ConsumeCodeError::Absent) => absent += 1,
                other => panic!("unexpected result: {other:?}"),
            }
        }
        assert_eq!(ok_none, 1);
        assert_eq!(absent, 7);

        // Persistence failure (unwritable data directory) must fail closed with ConsumeCodeError::Io
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let code2 = mint_pairing_code(&paths, PAIRING_CODE_TTL_MS, Some("rcpt")).unwrap();
            let key2 = pairing_code_key(&code2);
            std::fs::set_permissions(&paths.data, std::fs::Permissions::from_mode(0o500)).unwrap();
            let res = consume_pairing_code(&paths, &key2);
            std::fs::set_permissions(&paths.data, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(matches!(res, Err(ConsumeCodeError::Io(_))), "expected Io error, got {res:?}");
            // Because consumption failed durably, the pending code file is still untouched on disk
            assert_eq!(pending_code_keys(&paths), vec![key2]);
        }
        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn pairing_transactions_serialize_behind_cross_process_file_lock() {
        let paths = temp_paths();
        let code = mint_pairing_code(&paths, PAIRING_CODE_TTL_MS, Some("rcpt")).unwrap();
        let key = pairing_code_key(&code);

        // Hold an independent OS file lock on pairing-codes.lock (simulating another process).
        let external = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(paths.state.join("pairing-codes.lock"))
            .unwrap();
        external.lock().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let p = paths.clone();
        let k = key.clone();
        let worker = std::thread::spawn(move || {
            let res = consume_pairing_code(&p, &k);
            let _ = tx.send(res);
        });

        // While the external OS lock is held, consume_pairing_code MUST block rather than proceed unlocked.
        assert!(rx.recv_timeout(std::time::Duration::from_millis(80)).is_err());

        external.unlock().unwrap();
        drop(external);

        let res = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert_eq!(res.unwrap().as_deref(), Some("rcpt"));
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(&paths.data);
    }
}
