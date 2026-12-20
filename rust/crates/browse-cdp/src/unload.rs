//! Keeps a page's beforeunload handler from asking "Leave site?" in an agent's tab.
//!
//! browse accepts every beforeunload dialog anyway, but on macOS Chrome raises the tab's window and activates itself
//! as the dialog shows, before browse can answer it: an agent's `goto`, `reload` or tab close took focus from the user.
//! The page's handlers still run (a draft saved on unload is still saved); only their request for the prompt
//! (`preventDefault()`, `returnValue`, an `onbeforeunload` handler's return value) is dropped, so the page unloads
//! as it would once browse accepted the dialog. Only tabs the agent opened get this, never a tab the user shared.

use std::sync::Arc;

use serde_json::json;

use crate::wire::Cdp;

/// Runs in the page's main world, before its own scripts and once in the document already there. Patching twice is a
/// no-op, since a reattach registers it again.
pub(crate) const SCRIPT: &str = r#"(() => {
  const proto = globalThis.BeforeUnloadEvent && BeforeUnloadEvent.prototype;
  if (!proto || Object.prototype.hasOwnProperty.call(proto, "preventDefault")) return;
  Object.defineProperty(proto, "preventDefault", { configurable: true, writable: true, value: function preventDefault() {} });
  const returnValue = Object.getOwnPropertyDescriptor(proto, "returnValue");
  if (returnValue && returnValue.get) {
    Object.defineProperty(proto, "returnValue", { configurable: true, enumerable: returnValue.enumerable, get: returnValue.get, set: function (_) {} });
  }
  const originals = new WeakMap();
  const quiet = (handler) => {
    if (typeof handler !== "function") return handler;
    const wrapped = function (event) { handler.call(this, event); };
    originals.set(wrapped, handler);
    return wrapped;
  };
  const owners = [globalThis, globalThis.Window && Window.prototype, globalThis.HTMLBodyElement && HTMLBodyElement.prototype, globalThis.HTMLFrameSetElement && HTMLFrameSetElement.prototype];
  for (const owner of owners) {
    const handler = owner && Object.getOwnPropertyDescriptor(owner, "onbeforeunload");
    if (!handler || !handler.set || !handler.configurable) continue;
    Object.defineProperty(owner, "onbeforeunload", {
      configurable: true,
      enumerable: handler.enumerable,
      get: function () { const current = handler.get.call(this); return originals.get(current) || current; },
      set: function (value) { handler.set.call(this, quiet(value)); },
    });
  }
  const existing = globalThis.onbeforeunload;
  if (typeof existing === "function") globalThis.onbeforeunload = existing;
})()"#;

/// Registers `SCRIPT` on a session (the tab's own with `None`, or an out-of-process frame's). Best effort: a page
/// that keeps its prompt is still answered as before.
pub(crate) async fn quiet_leave_prompts(cdp: &Arc<dyn Cdp>, session: Option<&str>) {
    let _ = cdp
        .send("Page.addScriptToEvaluateOnNewDocument", json!({ "source": SCRIPT, "runImmediately": true }), session)
        .await;
}
