//! The extension wire protocol's constants (checked against src/agent-relay/protocol.ts by scripts/release-check.ts).

use serde_json::Value;

pub fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A display brand can come from an executable path or a browser's hello.
pub fn browser_brand(raw: &str) -> Option<String> {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let compact = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut name: String = compact.chars().take(40).collect();
    name.truncate(name.trim_end().len());
    (!name.is_empty()).then_some(name)
}

/// Origin and path only: query strings and fragments can carry tokens.
pub fn short_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(url) if url.has_host() => format!("{}{}", url.origin().ascii_serialization(), url.path()).chars().take(200).collect(),
        _ => raw.chars().take(200).collect(),
    }
}

pub const EXTENSION_PROTOCOL_VERSION: i64 = 3;
pub const MIN_EXTENSION_PROTOCOL_VERSION: i64 = 3;
pub const CAPABILITY_TAB_RELEASE: &str = "tab-release";
/// The extension places a new tab by `newWindow`, `beside` and `follow`, and answers `tabs.windows`.
pub const CAPABILITY_TAB_WINDOWS: &str = "tab-windows";
pub const CAPABILITY_KEEP_OPEN: &str = "keep-open";
/// The extension answers `tabs.pages`: the url and title of tabs whose debugger is detached.
pub const CAPABILITY_TAB_PAGES: &str = "tab-pages";
/// The extension answers `net.quiet`: whether an agent tab's network went quiet in the 5 s after its document committed.
pub const CAPABILITY_NET_QUIET: &str = "net-quiet";
/// The Firefox WebExtension packages browse's isolated-world helpers + InjectedScript locally at this version.
pub const CAPABILITY_FFEXT_HELPERS: &str = "ffext-helpers-v1";
/// Explicit user-initiated disconnect (`browse disconnect`), distinct from transient drops.
pub const CLOSE_USER_DISCONNECT: u16 = 4007;
pub const PAIRING_SCHEME: &str = "opencode-browser-pairing-v3";

/// The extension version that started handling keep-open without announcing it: 0.1.2 through 0.1.5 handle
/// `tabs.keepOpen` and `keepOpen` on `tabs.create`, but their hello only lists `tab-release`.
pub const KEEP_OPEN_SINCE: [u64; 3] = [0, 1, 2];

/// Whether an extension version handles keep-open on its own, without the `keep-open` capability. A pre-release
/// (`0.1.6-dev.57`) counts as its base version, and Chrome's manifest may add a fourth part (`0.1.6.57`); a missing
/// version or one that isn't numbers and dots is not capable.
pub fn version_keeps_open(version: &str) -> bool {
    let base = version.trim().split(['-', '+']).next().unwrap_or("");
    let mut numbers = [0u64; 3];
    for (index, part) in base.split('.').enumerate() {
        let Ok(value) = part.trim().parse::<u64>() else { return false };
        if let Some(number) = numbers.get_mut(index) {
            *number = value;
        }
    }
    numbers >= KEEP_OPEN_SINCE
}

pub const UNPACKED_EXTENSION_ID: &str = "afeafocngkodbmaipcngoamamfmekgfo";
pub const PUBLIC_STORE_ID: &str = "mfnicocicmmlkpjnaffgihfjhdgjkdjg";
pub const EXTENSION_ROUTE: &str = "/extension";
pub const FIREFOX_EXTENSION_ID: &str = "browse@anoma.ly";
pub const FIREFOX_EXTENSION_ROUTE: &str = "/firefox-extension";
pub const DEFAULT_PORT: u16 = 19988;
/// After 19988; not 19989, which is Browser Control's. Must match the extension's relayFallbackPorts.
pub const FALLBACK_PORTS: [u16; 8] = [19990, 19991, 19992, 19993, 19994, 19995, 19996, 19997];
pub const BROWSER_UNRESPONSIVE: &str =
    "The browser isn't answering (asleep, frozen or very busy?). Wake it or wait a moment, then try again.";
pub const BROWSER_RELOADING: &str = "browse stopped answering in this browser for over a minute, so the relay asked it to reload. Try again in a few seconds.";
pub const UNPACKED_RELOAD_ADVICE: &str = "Reload browse on your browser's extensions page (↻).";
pub const NOT_CONNECTED: &str = "browse extension is not connected";

pub const EVENT_METHODS: &[&str] = &[
    "protocol",
    "hello",
    "auth.code",
    "auth.response",
    "ready",
    "toolbar.clicked",
    "handoff.completed",
    "debugger.event",
    "debugger.attached",
    "debugger.detached",
    "tabs.removed",
    "tabs.opened",
    "tabs.active",
    "pong",
    "log",
    "pageStatus.requested",
    "settings",
];

/// Whether an open `/version` reply is a browse relay's, of this build or the TypeScript one: every browse relay sends
/// these fields (cli/src/http-api.ts, serve.rs). Another program's server can share some of them: Playwriter's relay,
/// also on 19988, answers `{"version":"0.12.0","pid":…,"activeExecutes":0}`.
pub fn is_browse_version(body: &Value) -> bool {
    ["version", "buildId", "instanceId", "startedAt"].iter().all(|key| body[key].is_string()) && body["shutdownProtocol"].is_number()
}

pub fn stable_unpacked_origin() -> String {
    format!("chrome-extension://{UNPACKED_EXTENSION_ID}")
}

/// The store item this install trusts: OPENCODE_BROWSER_STORE_ID when it is a store id, else the public item.
pub fn store_id() -> String {
    std::env::var("OPENCODE_BROWSER_STORE_ID")
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)))
        .unwrap_or_else(|| PUBLIC_STORE_ID.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compatibility {
    pub version: Option<i64>,
    pub compatible: bool,
    pub legacy: bool,
}

pub fn compatibility(value: Option<&Value>) -> Compatibility {
    let version = match value {
        None => Some(1),
        Some(value) => value.as_i64().filter(|v| *v > 0 && value.as_f64().is_some_and(|f| f.fract() == 0.0)),
    };
    let compatible = version.is_some_and(|v| (MIN_EXTENSION_PROTOCOL_VERSION..=EXTENSION_PROTOCOL_VERSION).contains(&v));
    Compatibility { version, compatible, legacy: value.is_none() }
}

pub fn skew(version: Option<i64>) -> Option<&'static str> {
    match version {
        Some(v) if v > EXTENSION_PROTOCOL_VERSION => Some("extension-newer"),
        Some(v) if v < MIN_EXTENSION_PROTOCOL_VERSION => Some("extension-older"),
        _ => None,
    }
}

/// What to tell the user about a protocol mismatch.
pub fn advice(version: Option<i64>, distribution: Option<&str>) -> String {
    let speaks = if MIN_EXTENSION_PROTOCOL_VERSION == EXTENSION_PROTOCOL_VERSION {
        EXTENSION_PROTOCOL_VERSION.to_string()
    } else {
        format!("{MIN_EXTENSION_PROTOCOL_VERSION} to {EXTENSION_PROTOCOL_VERSION}")
    };
    let shown = version.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into());
    let versions = format!("extension protocol {shown}, this relay speaks {speaks}");
    match skew(version) {
        Some("extension-newer") => format!(
            "The browse extension is newer than this browse CLI ({versions}). Update the CLI: run `browse update`, then restart your agent."
        ),
        Some(_) => {
            let unpacked = UNPACKED_RELOAD_ADVICE;
            let store = "The Chrome Web Store updates it within a few hours (to update now, open chrome://extensions, turn on Developer mode and click Update).";
            let next = match distribution {
                Some("unpacked") => unpacked.to_string(),
                Some("store") => store.to_string(),
                _ => format!("For an unpacked extension: {unpacked} For a store extension: {store}"),
            };
            format!("The browse extension is older than this browse CLI ({versions}). {next}")
        }
        None => format!(
            "The browse extension and this browse CLI don't speak the same protocol ({versions}). Run `browse install` again and update the extension."
        ),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn compatibility_follows_the_typescript_rules() {
        let current = super::compatibility(Some(&json!(3)));
        assert!(current.compatible && !current.legacy);
        let missing = super::compatibility(None);
        assert_eq!(missing.version, Some(1));
        assert!(!missing.compatible && missing.legacy);
        assert!(!super::compatibility(Some(&json!(4))).compatible);
        assert_eq!(super::compatibility(Some(&json!("3"))).version, None);
    }
}
