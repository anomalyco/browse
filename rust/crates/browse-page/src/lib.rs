//! Protocol-agnostic page interaction for browse: frames and out-of-process iframes, browse's isolated world per
//! frame with Playwright's InjectedScript, snapshot refs, actionability, human-like input, navigation, dialogs,
//! uploads, emulation, challenge detection and WebMCP.
//!
//! Programs strictly against `browse_core::TabDriver` and `browse_core::Browser`, with no direct protocol
//! dependencies.

mod actions;
mod aftermath;
pub mod challenge;
mod emulate;
mod eval;
pub mod human;
pub mod input;
mod navigation;
mod outline;
pub mod packaged;
pub mod page;
mod schemas;
mod scripts;
mod settle;
pub mod snapshot;
mod stale;
pub mod state;
pub mod target;
mod tools;
mod upload;
mod webmcp;

pub use outline::{MISS_HEADING, in_script, split as split_page_outline};
pub use page::{Busy, Element, TabPage};
pub use scripts::{helpers as helpers_source, install_injected as install_injected_source, parse_install_injected_frame_seq};
pub use tools::tools;

use std::sync::Arc;
use std::time::Duration;

use browse_core::{TabId, ToolContext};

/// The relay inherits WAYLAND_DISPLAY when it starts in a Wayland session.
pub fn wayland_session() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

pub const WAYLAND_FRAME_HINT: &str = "Wayland may pause frames on inactive workspaces. Move the browser to a visible workspace or use Hyprland's render_unfocused window rule.";

/// For other crates (screenshots with ref labels, element screenshots): the tab page and an element for a snapshot
/// ref (of the tab's latest snapshot) or selector, resolved exactly as the page tools resolve it. Keep the [Busy] guard
/// while using the element, so another call finishing on the tab doesn't release its handle.
pub async fn resolve_element(ctx: &ToolContext, tab: TabId, reference: Option<&str>, selector: Option<&str>, timeout: Duration) -> anyhow::Result<(Arc<TabPage>, Busy, Element, String)> {
    let tab_state = state::tab(ctx, tab).await?;
    let page = tab_state.page(ctx).await?;
    let busy = page.busy();
    let spec = match (reference, selector) {
        (Some(r), _) => target::Spec::Ref(r.to_string()),
        (None, Some(s)) => target::Spec::Selector(s.to_string()),
        (None, None) => anyhow::bail!("pass a ref or a selector"),
    };
    let resolved = target::resolve(&page, &tab_state, &spec, target::ResolveOptions { timeout, act: false }).await?;
    Ok((page, busy, resolved.element, resolved.label))
}

/// The refs of the tab's latest compact snapshot: id, role and accessible name.
pub async fn snapshot_refs(ctx: &ToolContext, tab: TabId) -> anyhow::Result<Vec<(String, String, Option<String>)>> {
    let tab_state = state::tab(ctx, tab).await?;
    let refs = tab_state.refs.lock().unwrap();
    let mut list: Vec<(String, String, Option<String>)> = refs.selectors.iter().map(|(id, t)| (id.clone(), t.role.clone(), t.name.clone())).collect();
    list.sort_by_key(|(id, _, _)| id.trim_start_matches('e').parse::<u64>().unwrap_or(0));
    Ok(list)
}
