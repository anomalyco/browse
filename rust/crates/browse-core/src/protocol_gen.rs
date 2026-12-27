// Generated from protocol.json by scripts/gen-tables.ts. Do not edit.

pub const EXTENSION_PROTOCOL_VERSION: i64 = 3;
pub const MIN_EXTENSION_PROTOCOL_VERSION: i64 = 3;
pub const PAIRING_SCHEME: &str = "opencode-browser-pairing-v3";
pub const PUBLIC_STORE_ID: &str = "mfnicocicmmlkpjnaffgihfjhdgjkdjg";
pub const UNPACKED_EXTENSION_ID: &str = "afeafocngkodbmaipcngoamamfmekgfo";
pub const FIREFOX_EXTENSION_ID: &str = "browse@anoma.ly";
pub const UNPACKED_RELOAD_ADVICE: &str = "Reload browse on your browser's extensions page (↻).";
pub const DEFAULT_PORT: u16 = 19988;
pub const FALLBACK_PORTS: [u16; 8] = [19990, 19991, 19992, 19993, 19994, 19995, 19996, 19997];
pub const EXTENSION_ROUTE: &str = "/extension";
pub const FIREFOX_EXTENSION_ROUTE: &str = "/firefox-extension";

pub const CAPABILITY_TAB_RELEASE: &str = "tab-release";
pub const CAPABILITY_TAB_WINDOWS: &str = "tab-windows";
pub const CAPABILITY_KEEP_OPEN: &str = "keep-open";
pub const CAPABILITY_TAB_PAGES: &str = "tab-pages";
pub const CAPABILITY_NET_QUIET: &str = "net-quiet";
pub const CAPABILITY_FFEXT_HELPERS: &str = "ffext-helpers-v1";
pub const CAPABILITY_TOOLBAR_INTENT: &str = "toolbar-intent";

pub const CLOSE_REPLACED: u16 = 4001;
pub const CLOSE_HELLO_OR_LIVENESS: u16 = 4002;
pub const CLOSE_INCOMPATIBLE: u16 = 4003;
pub const CLOSE_CONFLICT: u16 = 4004;
pub const CLOSE_PAIRING_REQUIRED: u16 = 4005;
pub const CLOSE_PAIRING_FAILED: u16 = 4006;
pub const CLOSE_USER_DISCONNECT: u16 = 4007;
pub const TERMINAL_CLOSE_CODES: &[u16] = &[4001, 4002, 4003, 4004, 4005, 4006, 4007];

pub const WIRE_ERROR_CODES: &[&str] = &["missing_tab", "already_attached", "foreign_debugger", "protected_ui", "unattachable", "not_attached", "detached", "timeout", "nav_detached", "crashed", "disconnected", "overloaded", "unsupported", "protocol"];
pub const INTERNAL_SCHEMES: &[&str] = &["chrome", "chrome-extension", "chrome-untrusted", "chrome-search", "devtools", "edge", "brave", "opera", "vivaldi"];
pub const RESTRICTED_SCHEMES: &[&str] = &["file", "chrome", "chrome-extension", "chrome-untrusted", "chrome-search", "devtools", "view-source", "edge", "brave", "opera", "vivaldi", "filesystem"];
pub const WEB_SCHEMES: &[&str] = &["http", "https", "about", "data", "blob", "file", "view-source"];
pub const STORE_HOSTS: &[&str] = &["chromewebstore.google.com", "chrome.google.com/webstore"];
