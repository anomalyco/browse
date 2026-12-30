//! Reading every element a selector matches (count, all, allTextContents, $$eval, isVisible): the page tools act on
//! exactly one element, so locators that read several run a function over all matches in browse's isolated world,
//! with the same Playwright selector engine and frame entering the page tools use.

use std::time::Duration;

use anyhow::Result;
use browse_core::{Arg, ToolContext};
use serde_json::Value;

/// Turns the function's result into JSON: elements become "<tag#id.class>", cycles and functions are dropped.
const SERIALIZE: &str = r##"(value) => {
  const seen = new WeakSet()
  const walk = (v, depth) => {
    if (v === undefined || typeof v === "function" || typeof v === "symbol") return undefined
    if (v === null || typeof v !== "object") return typeof v === "bigint" ? String(v) : (typeof v === "number" && !Number.isFinite(v) ? null : v)
    if (v instanceof Element) return "<" + v.tagName.toLowerCase() + (v.id ? "#" + v.id : "") + (typeof v.className === "string" && v.className.trim() ? "." + v.className.trim().split(/\s+/).join(".") : "") + ">"
    if (v instanceof Node) return "[" + v.nodeName + "]"
    if (v instanceof Date) return v.toISOString()
    if (seen.has(v) || depth > 30) return "[Circular]"
    seen.add(v)
    try {
      if (Array.isArray(v) || v instanceof NodeList || v instanceof HTMLCollection || v instanceof Set) return Array.from(v, (x) => { const w = walk(x, depth + 1); return w === undefined ? null : w })
      if (v instanceof Map) { const o = {}; for (const [k, x] of v) { const w = walk(x, depth + 1); if (w !== undefined) o[String(k)] = w } return o }
      if (v instanceof Error) return { name: v.name, message: v.message }
      if (typeof v.toJSON === "function") { try { return walk(v.toJSON(), depth + 1) } catch {} }
      const o = {}
      for (const k of Object.keys(v)) { let x; try { x = v[k] } catch { continue } const w = walk(x, depth + 1); if (w !== undefined) o[k] = w }
      return o
    } finally { seen.delete(v) }
  }
  return walk(value, 0)
}"##;

/// `{ selector, function, arg, tab?, ifMissing?, timeout? }`: calls `function(elements, arg, { visible })` and returns
/// its JSON. Reads that pass `ifMissing` look once and return that value without entering any frame when an iframe on
/// the way is absent; callers without it (such as `evaluateAll`) wait for the iframe and error if it never appears.
pub async fn run(ctx: &ToolContext, payload: &Value) -> Result<Value> {
    let selector = payload["selector"].as_str().unwrap_or_default();
    let function = payload["function"].as_str().unwrap_or("(els) => els.length");
    let arg = payload.get("arg").cloned().unwrap_or(Value::Null);
    let tab = crate::host::tab_argument(ctx, payload)?;
    let page = browse_page::state::tab(ctx, tab).await?.page(ctx).await?;
    let (frame, rest) = match payload.get("ifMissing") {
        Some(empty) => {
            let found = browse_page::target::selector_frame_now(&page, selector).await;
            page.release().await;
            match found? {
                Some(target) => target,
                None => return Ok(empty.clone()),
            }
        }
        None => {
            // 0 means no limit, as in Playwright: cap at 5 minutes like browse-page's timeout_arg so deadlines cannot overflow.
            let ms = payload.get("timeout").and_then(Value::as_u64).unwrap_or(5_000);
            let timeout = Duration::from_millis(if ms == 0 { 300_000 } else { ms.min(300_000) });
            let found = browse_page::target::selector_frame(&page, selector, timeout).await;
            page.release().await;
            found?
        }
    };
    let rest = browse_page::target::normalize_selector(if rest.trim().is_empty() { ":root" } else { rest.trim() });
    let declaration = format!(
        "async function (selector, argJson) {{\nconst elements = this.queryAll(selector);\nconst inj = this.inj;\nconst helpers = {{ visible: (el) => inj.elementState(el, 'visible').matches }};\nconst value = await ({function})(elements, JSON.parse(argJson), helpers);\nreturn ({SERIALIZE})(value) ?? null;\n}}"
    );
    page.call_helpers_fn(
        &frame,
        &declaration,
        &[Arg::Json(Value::String(rest)), Arg::Json(Value::String(arg.to_string()))],
        true,
        true,
    )
    .await
}

/// `{ ref | selector, tab, timeout? }`: `locator.boundingBox()`, the element's box in main-frame viewport CSS pixels
/// (through any iframes, as Playwright gives it, so it can go straight to `page.mouse`), or null when it has no size.
pub async fn bounding_box(ctx: &ToolContext, payload: &Value) -> Result<Value> {
    let Some(spec) = browse_page::target::Spec::from_args(payload) else { anyhow::bail!("boundingBox needs a locator") };
    let timeout = std::time::Duration::from_millis(payload["timeout"].as_u64().unwrap_or(5_000));
    let tab = crate::host::tab_argument(ctx, payload)?;
    let tab_state = browse_page::state::tab(ctx, tab).await?;
    let page = tab_state.page(ctx).await?;
    page.ensure_no_dialog().await?;
    let options = browse_page::target::ResolveOptions { timeout, act: false };
    let found = browse_page::target::resolve(&page, &tab_state, &spec, options).await;
    let rect = match found {
        Ok(found) => page.element_box(&found.element).await,
        Err(error) => Err(error),
    };
    page.release().await;
    let (x, y, width, height) = rect?;
    if width <= 0.0 && height <= 0.0 {
        return Ok(Value::Null);
    }
    Ok(serde_json::json!({ "x": x, "y": y, "width": width, "height": height }))
}
