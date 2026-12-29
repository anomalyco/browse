//! The browse relay: the extension's WebSocket (pairing, CDP through chrome.debugger, tab groups, handoffs), the agent
//! tabs (each addressed by its id) and the local tool API the MCP proxy and CLI call.
//!
//! The binary runs `serve(ServeOptions::default(), tools)` with every crate's tools (this crate's from `tools()`).

pub mod client;
pub mod config;
pub mod domain;
pub mod firefox;
pub mod guardrails;
pub mod log;
pub mod origins;
pub mod pairing;
pub mod paths;
pub mod port;
pub mod protocol;
pub mod registry;
pub mod secrets;
pub mod settings;
pub mod surface;

mod browser;
mod cdp;
mod demonstrate;
mod drivers;
mod extension;
mod ffext;
mod handoff_card;
mod handshake;
mod host;
mod link;
mod motor_seed;
mod observe;
mod presentation;
mod relay;
mod serve;
mod tabs;
mod tools;
mod validate;
mod watchdog;

pub use browser::RelayBrowser;
pub use presentation::{format_handoff_cursor, parse_handoff_cursor};
pub use relay::{AutoUpdateStatus, InstalledBrowsers, Relay};
pub use serve::{RelayHandle, ServeOptions, call_tool, serve, serve_until, start};
pub use tools::tools;

#[cfg(test)]
mod tests;
