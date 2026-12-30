// Generated from driver-protocol.json by scripts/gen-tables.ts. Do not edit.

pub const DRIVER_VERSION: u32 = 1;
pub const DRIVER_ROUTE: &str = "/in-app";
pub const DRIVER_ID: &str = "in-app";
pub const DRIVER_KEY: &str = "driver:in-app";
pub const DRIVER_NAME: &str = "OpenCode Desktop (in-app)";
pub const DRIVER_PROTOCOL: &str = "cdp-in-app";
pub const DRIVER_TRANSPORT: &str = "in-app";
pub const MAX_DRIVER_SESSIONS: usize = 16384;
pub const MAX_DRIVER_VERSION_LEN: usize = 128;

pub const DRIVER_CAPABILITY_TABS_FOCUS: &str = "tabs-focus";
pub const DRIVER_CAPABILITIES: &[&str] = &["tabs-focus"];
pub const DRIVER_URL_SOURCES: &[&str] = &["location-href", "frame-tree"];
pub const DRIVER_ERROR_CODES: &[&str] = &["missing_tab", "unattachable", "detached", "timeout", "crashed", "disconnected", "overloaded", "unsupported", "refused", "protocol"];
pub const DRIVER_CLOSE_CODES: &[u16] = &[4001, 4002, 4003, 4007];
