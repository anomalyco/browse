//! `screenshot` and `screenshot_diff`: Page.captureScreenshot with the device pixel ratio normalised away, so by default
//! one image pixel is one CSS pixel and coordinates in the image are the coordinates clicks use.

use async_trait::async_trait;
use base64::Engine;
use browse_core::image::image_size;
use browse_core::{
    Content, DriverError, ImageFormat, Rect, Screenshot, ScreenshotArea, TabDriver, Tool, ToolContext, ToolOutput, ToolSpec,
};
use browse_page::TabPage;
use serde_json::{Value, json};

use crate::page;
use crate::pixeldiff::{self, decode_png, encode_png};
use std::sync::Arc;
use std::time::Duration;

use crate::{arg_bool, arg_f64, arg_int, arg_str, bail_user, files, labels, respond, tab_schema, target_tab};

type Format = ImageFormat;

enum Region {
    Viewport,
    FullPage,
    /// Viewport CSS pixels.
    Clip(f64, f64, f64, f64),
    /// A snapshot ref or a selector, resolved like the page tools resolve them.
    Element { reference: Option<String>, selector: Option<String> },
}

struct Shot {
    bytes: Vec<u8>,
    format: Format,
    /// Actual image size in pixels.
    width: u32,
    height: u32,
    /// Image pixels per CSS pixel.
    scale: f64,
    /// Why the image differs from what was asked (scaled down, returned as PNG).
    note: Option<String>,
}

/// Longest side of an image returned inline; larger captures are scaled down (saving to a path allows more).
const MAX_INLINE_SIDE: f64 = 8_000.0;
/// Longest side of a saved image; Chrome can't capture larger surfaces.
const MAX_SAVED_SIDE: f64 = 16_384.0;


fn region(args: &Value) -> anyhow::Result<Region> {
    let full_page = arg_bool(args, "fullPage")?.unwrap_or(false);
    let reference = arg_str(args, "ref")?;
    let selector = arg_str(args, "selector")?;
    let clip = match args.get("clip") {
        None | Some(Value::Null) => None,
        Some(clip) => {
            let field = |name: &str| clip.get(name).and_then(Value::as_f64);
            match (field("x"), field("y"), field("width"), field("height")) {
                (Some(x), Some(y), Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some((x, y, w, h)),
                _ => bail_user!("clip needs numeric x, y and positive width and height"),
            }
        }
    };
    let element = reference.is_some() || selector.is_some();
    match (full_page, element, clip) {
        (false, false, None) => Ok(Region::Viewport),
        (true, false, None) => Ok(Region::FullPage),
        (false, true, None) if reference.is_some() && selector.is_some() => bail_user!("use either ref or selector, not both"),
        (false, true, None) => {
            Ok(Region::Element { reference: reference.map(str::to_string), selector: selector.map(str::to_string) })
        }
        (false, false, Some((x, y, w, h))) => Ok(Region::Clip(x, y, w, h)),
        _ => bail_user!("use only one of fullPage, ref/selector and clip"),
    }
}

fn outside(viewport: &page::Viewport, (x, y, width, height): (f64, f64, f64, f64)) -> bool {
    const SLACK: f64 = 0.5;
    x < -SLACK || y < -SLACK || x + width > viewport.width + SLACK || y + height > viewport.height + SLACK
}

/// Whole-pixel clip bounds, rounded rather than snapped outward so a clip's size doesn't depend on where a fractional
/// scroll puts the page: some Chromium builds (Dia) refuse fractional clip coordinates with "Unable to encode
/// screenshot".
fn whole_clip((x, y, width, height): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    (x.round(), y.round(), width.round().max(1.0), height.round().max(1.0))
}

/// Keeps a whole-pixel clip inside the rounded viewport, in page coordinates, moving it rather than shrinking it where
/// possible. A clip that doesn't reach beyond the viewport is captured with captureBeyondViewport off, so an overhang
/// would come back unpainted.
fn clamp_clip((x, y, width, height): (f64, f64, f64, f64), (vx, vy, vw, vh): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (width, height) = (width.min(vw), height.min(vh));
    let left = x.clamp(vx, vx + vw - width);
    let top = y.clamp(vy, vy + vh - height);
    (left, top, width, height)
}

/// The page a capture uses; element regions are resolved here into viewport clips. An element outside the viewport
/// that would fit is scrolled into view first, so capturing it doesn't resize the page. Fails with the dialog's
/// message while one pauses the page.
async fn resolve(ctx: &ToolContext, args: &Value, region: Region) -> anyhow::Result<(Arc<TabPage>, Region)> {
    match region {
        Region::Element { reference, selector } => {
            let timeout = Duration::from_millis(arg_int(args, "timeoutMs", 0, 60_000)?.unwrap_or(5_000) as u64);
            let (page, element, _) =
                browse_page::resolve_element(ctx, target_tab(args)?, reference.as_deref(), selector.as_deref(), timeout).await?;
            let mut rect = page.element_rect_in_page(&element).await?;
            let viewport = page::viewport(page.driver().as_ref()).await?;
            if outside(&viewport, rect)
                && rect.2 <= viewport.width
                && rect.3 <= viewport.height
                && page.scroll_element_into_view(&element).await.is_ok()
            {
                rect = page.element_rect_in_page(&element).await?;
            }
            let (x, y, w, h) = rect;
            Ok((page, Region::Clip(x, y, w, h)))
        }
        region => {
            let (page, _) = page::unpaused(ctx, target_tab(args)?).await?;
            Ok((page, region))
        }
    }
}

fn screenshot_error(error: DriverError, wayland: bool) -> anyhow::Error {
    if wayland && matches!(error, DriverError::Timeout(_)) {
        return anyhow::anyhow!("Screenshot {error}. {}", browse_page::WAYLAND_FRAME_HINT);
    }
    error.into()
}

/// Captures `region`. Clips inside the viewport are taken as they are on screen; only full pages and clips that reach
/// beyond the viewport use captureBeyondViewport. Captures whose longest side would exceed `max_side` image pixels are
/// scaled down; ones the browser can't take in one piece are taken in tiles and returned as PNG.
async fn capture(
    driver: &dyn TabDriver,
    region: &Region,
    format: Format,
    quality: Option<i64>,
    css_scale: bool,
    max_side: f64,
) -> anyhow::Result<Shot> {
    let viewport = page::viewport(driver).await?;
    let dpr = viewport.device_pixel_ratio;
    // Regions are in CSS pixels; the clip is in device-independent pixels, which page zoom makes larger.
    let zoom = viewport.page_zoom;
    let mut clip_scale = if css_scale { 1.0 / (dpr * zoom) } else { 1.0 };
    // The viewport's own clip keeps its size, so screenshot_diff baselines of the same viewport still match.
    let viewport_rect = (
        (viewport.page_x * zoom).round(),
        (viewport.page_y * zoom).round(),
        (viewport.width * zoom).round(),
        (viewport.height * zoom).round(),
    );
    let (x, y, width, height, beyond) = match region {
        Region::Viewport => (viewport_rect.0, viewport_rect.1, viewport_rect.2, viewport_rect.3, false),
        Region::FullPage => {
            let (width, height) = (viewport.content_width.max(1.0), viewport.content_height.max(1.0));
            let beyond = outside(&viewport, (-viewport.page_x, -viewport.page_y, width, height));
            (0.0, 0.0, width * zoom, height * zoom, beyond)
        }
        Region::Clip(x, y, w, h) => {
            let beyond = outside(&viewport, (*x, *y, *w, *h));
            ((viewport.page_x + x) * zoom, (viewport.page_y + y) * zoom, w * zoom, h * zoom, beyond)
        }
        Region::Element { .. } => bail_user!("resolve the element first"),
    };
    let (x, y, width, height) = whole_clip((x, y, width, height));
    let (x, y, width, height) = if beyond {
        (x, y, width, height)
    } else {
        if viewport_rect.2 < 1.0 || viewport_rect.3 < 1.0 {
            bail_user!("the tab has no visible area to capture");
        }
        clamp_clip((x, y, width, height), viewport_rect)
    };
    let mut note = None;
    let longest = width.max(height) * clip_scale * dpr;
    if longest > max_side {
        let factor = max_side / longest;
        clip_scale *= factor;
        note = Some(format!(
            "scaled down to {:.0}% to fit {max_side} px per side (the full capture would be {:.0}×{:.0} px); capture a clip or element for full detail{}",
            factor * 100.0,
            width * clip_scale / factor * dpr,
            height * clip_scale / factor * dpr,
            if max_side < MAX_SAVED_SIDE { ", or save to a path for up to 16384 px" } else { "" },
        ));
    }
    let shot = Screenshot {
        format,
        quality: (format != Format::Png).then(|| quality.unwrap_or(80)),
        area: ScreenshotArea::Clip {
            rect: Rect { x, y, width, height },
            beyond_viewport: beyond,
        },
        scale: clip_scale,
    };
    let image = driver.screenshot(shot).await.map_err(|error| screenshot_error(error, browse_page::wayland_session()))?;
    if let Some(driver_note) = image.note {
        note = Some(note.map_or(driver_note.clone(), |existing| format!("{existing}; {driver_note}")));
    }
    let (image_width, image_height) = image_size(&image.bytes).ok_or_else(|| anyhow::anyhow!("browser returned an unreadable image"))?;
    Ok(Shot {
        bytes: image.bytes,
        format: image.format,
        width: image_width,
        height: image_height,
        scale: image_width as f64 * zoom / width,
        note,
    })
}

fn image_content(bytes: &[u8], mime: &str) -> Content {
    Content::Image { data: base64::engine::general_purpose::STANDARD.encode(bytes), mime_type: mime.to_string() }
}

fn round(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub(crate) struct ScreenshotTool;

#[async_trait]
impl Tool for ScreenshotTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screenshot".into(),
            description: "Capture the tab as an image: the viewport (default), the full page, one element (a snapshot \
                ref, including refs inside iframes, or a selector, resolved exactly like the page tools) or a rectangle \
                (clip, viewport CSS pixels). By default image pixels are CSS pixels, so a point (x, y) in \
                a viewport screenshot is the same (x, y) mouse tools use. Returns the image, or saves it to path and \
                returns {path, width, height} (actual image pixels). Inline images are scaled down to at most 8000 px \
                per side, saved ones to 16384 px (a note says so). fullPage on a page taller or wider than the \
                viewport, and clips reaching outside it, make Chrome briefly resize the page (pages see resize \
                events); elements are scrolled into view instead when they fit. labels: true numbers the visible interactive elements on the image \
                (drawn on the PNG, nothing is added to the page) and returns [{label, role, text, context, selector, \
                rect:[x,y,w,h]}] so an element seen in the image can be targeted by selector or by its rect's center."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tab": tab_schema(),
                    "format": { "type": "string", "enum": ["png", "jpeg", "webp"], "description": "Image format (default png; jpeg/webp are much smaller)." },
                    "quality": { "type": "integer", "minimum": 0, "maximum": 100, "description": "jpeg/webp quality (default 80)." },
                    "fullPage": { "type": "boolean" },
                    "ref": { "type": "string", "description": "Snapshot ref of the element to capture (e.g. \"e12\" or an iframe ref \"f1e3\"); from the tab's latest snapshot." },
                    "selector": { "type": "string", "description": "Selector of the element to capture, as the page tools accept it." },
                    "timeoutMs": { "type": "integer", "minimum": 0, "maximum": 60000, "description": "How long to wait for the ref/selector element (default 5000)." },
                    "clip": {
                        "type": "object",
                        "description": "Rectangle to capture, in viewport CSS pixels (as from getBoundingClientRect); rounded to whole pixels.",
                        "properties": { "x": { "type": "number" }, "y": { "type": "number" }, "width": { "type": "number" }, "height": { "type": "number" } },
                        "required": ["x", "y", "width", "height"]
                    },
                    "scale": { "type": "string", "enum": ["css", "device"], "description": "css (default): one image pixel per CSS pixel. device: full device resolution (e.g. 2x on Retina)." },
                    "labels": { "type": "boolean", "description": "Number visible interactive elements on a viewport PNG and list them." },
                    "maxLabels": { "type": "integer", "minimum": 1, "maximum": 300, "description": "Most elements to label (default 80)." },
                    "path": { "type": "string", "description": "Save here instead of returning the image: absolute inside the file roots (in a private folder you own, not directly in a shared temp folder; no group/world-writable folders on the way, and a group/world-writable root needs the sticky bit), or relative (saved in a private folder in the first root). Replaces an existing file." }
                },
                "required": ["tab"],
                "additionalProperties": false
            }),
            output_schema: None,
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        respond(
            async {
                target_tab(&args)?;
                let region = region(&args)?;
                let with_labels = arg_bool(&args, "labels")?.unwrap_or(false);
                let format = match arg_str(&args, "format")? {
                    None | Some("png") => Format::Png,
                    Some("jpeg" | "jpg") => Format::Jpeg,
                    Some("webp") => Format::Webp,
                    Some(other) => bail_user!("format must be png, jpeg or webp, not {other}"),
                };
                let quality = arg_int(&args, "quality", 0, 100)?;
                let css_scale = match arg_str(&args, "scale")? {
                    None | Some("css") => true,
                    Some("device") => false,
                    Some(other) => bail_user!("scale must be css or device, not {other}"),
                };
                if with_labels && (format != Format::Png || !matches!(region, Region::Viewport)) {
                    bail_user!("labels work on viewport PNG screenshots only");
                }
                let path = match arg_str(&args, "path")?.map(str::to_string) {
                    Some(raw) => {
                        let roots = ctx.file_roots.clone();
                        Some(
                            tokio::task::spawn_blocking(move || files::output_path(&roots, &raw, "screenshot path"))
                                .await
                                .map_err(|e| anyhow::anyhow!("screenshot path check failed: {e}"))??,
                        )
                    }
                    None => None,
                };
                let (tab_page, region) = resolve(&ctx, &args, region).await?;
                let driver = tab_page.driver().clone();
                let max_labels = if with_labels { Some(arg_int(&args, "maxLabels", 1, 300)?.unwrap_or(80) as u32) } else { None };
                let max_side = if path.is_some() { MAX_SAVED_SIDE } else { MAX_INLINE_SIDE };
                // The label query only reads the page, so it runs alongside the capture instead of before it.
                let find_labels = async {
                    let Some(max) = max_labels else { return anyhow::Ok(None) };
                    let value = page::evaluate(driver.as_ref(), &labels::script(max)).await?;
                    Ok(Some(serde_json::from_value::<labels::Found>(value)?.labels))
                };
                let both = async { tokio::try_join!(find_labels, capture(driver.as_ref(), &region, format, quality, css_scale, max_side)) };
                let (found, mut shot) = page::while_unpaused(&tab_page, both).await?;
                if let Some(found_labels) = found.clone() {
                    let bytes = std::mem::take(&mut shot.bytes);
                    let scale = shot.scale;
                    shot.bytes = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
                        let mut image = decode_png(&bytes)?;
                        labels::draw(&mut image, &found_labels, scale);
                        encode_png(&image)
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("screenshot labeling failed: {e}"))??;
                }
                let mut summary = json!({
                    "width": shot.width,
                    "height": shot.height,
                    "format": shot.format.name(),
                });
                if (shot.scale - 1.0).abs() > 0.001 {
                    summary["scale"] = json!(round(shot.scale));
                }
                let mut notes: Vec<String> = shot.note.take().into_iter().collect();
                if quality.is_some() && format == Format::Png {
                    notes.push("quality applies to jpeg and webp only; it was ignored for png".into());
                }
                if !notes.is_empty() {
                    summary["note"] = json!(notes.join("; "));
                }
                if let Some(found) = found {
                    summary["labels"] = json!(found);
                }
                match path {
                    Some(path) => {
                        let roots = ctx.file_roots.clone();
                        let len = shot.bytes.len();
                        let write_path = path.clone();
                        let bytes = shot.bytes;
                        tokio::task::spawn_blocking(move || files::write(&roots, &write_path, &bytes, "screenshot path"))
                            .await
                            .map_err(|e| anyhow::anyhow!("screenshot write failed: {e}"))??;
                        summary["path"] = json!(path);
                        summary["bytes"] = json!(len);
                        crate::json_output(&summary)
                    }
                    None => {
                        let mime = shot.format.mime();
                        let bytes = shot.bytes;
                        let content = tokio::task::spawn_blocking(move || image_content(&bytes, mime))
                            .await
                            .map_err(|e| anyhow::anyhow!("screenshot encode failed: {e}"))?;
                        Ok(ToolOutput {
                            content: vec![content, Content::Text { text: serde_json::to_string(&summary)? }],
                            is_error: false,
                            structured_content: None,
                        })
                    }
                }
            }
            .await,
        )
        .await
    }
}

pub(crate) struct ScreenshotDiffTool;

#[async_trait]
impl Tool for ScreenshotDiffTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screenshot_diff".into(),
            description: "Compare a fresh PNG screenshot of the tab with a baseline PNG saved earlier by screenshot \
                (same region options and scale, since images are never resized). Returns {matches, changedPixels, \
                totalPixels, changedRatio, width, height}; when anything changed, also the diff image (changes red, \
                the rest faded gray) unless diffPath saves it. Use to check whether an action changed the page."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "baseline": { "type": "string", "description": "PNG to compare against, inside the file roots." },
                    "tab": tab_schema(),
                    "fullPage": { "type": "boolean" },
                    "ref": { "type": "string", "description": "Snapshot ref of the element to compare." },
                    "selector": { "type": "string", "description": "Selector of the element to compare." },
                    "timeoutMs": { "type": "integer", "minimum": 0, "maximum": 60000 },
                    "clip": {
                        "type": "object",
                        "description": "Rectangle to compare, in viewport CSS pixels; rounded to whole pixels.",
                        "properties": { "x": { "type": "number" }, "y": { "type": "number" }, "width": { "type": "number" }, "height": { "type": "number" } },
                        "required": ["x", "y", "width", "height"]
                    },
                    "scale": { "type": "string", "enum": ["css", "device"], "description": "Must match how the baseline was taken (default css)." },
                    "threshold": { "type": "number", "minimum": 0, "maximum": 1, "description": "Per-pixel color tolerance (default 0.1); not an allowance for changed area." },
                    "diffPath": { "type": "string", "description": "Save the diff PNG here instead of returning it." },
                    "currentPath": { "type": "string", "description": "Also save the fresh screenshot here (e.g. as the next baseline)." }
                },
                "required": ["tab", "baseline"],
                "additionalProperties": false
            }),
            output_schema: None,
        }
    }

    async fn call(&self, ctx: ToolContext, args: Value) -> anyhow::Result<ToolOutput> {
        respond(
            async {
                target_tab(&args)?;
                let Some(baseline) = arg_str(&args, "baseline")?.map(str::to_string) else { bail_user!("baseline is required") };
                let threshold = arg_f64(&args, "threshold")?.unwrap_or(0.1);
                let css_scale = !matches!(arg_str(&args, "scale")?, Some("device"));
                let diff_raw = arg_str(&args, "diffPath")?.map(str::to_string);
                let current_raw = arg_str(&args, "currentPath")?.map(str::to_string);
                let region = region(&args)?;
                let roots = ctx.file_roots.clone();
                let (before, diff_path, current_path) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                    let operation = "screenshot_diff baseline";
                    let bytes = files::read(&roots, &baseline, operation, pixeldiff::MAX_IMAGE_BYTES)
                        .map_err(|error| match error.downcast::<crate::UserError>() {
                            Ok(user) if user.0.contains("larger than") => {
                                anyhow::Error::new(crate::UserError("the baseline must be a PNG no larger than 32 MiB".into()))
                            }
                            Ok(user) => anyhow::Error::new(user),
                            Err(error) => error,
                        })?;
                    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                        bail_user!(
                            "the baseline must be a PNG (screenshot_diff compares PNG screenshots); {baseline} is not one. Save baselines with screenshot format png."
                        );
                    }
                    let diff_path = diff_raw.as_deref().map(|raw| files::output_path(&roots, raw, "diffPath")).transpose()?;
                    let current_path = current_raw.as_deref().map(|raw| files::output_path(&roots, raw, "currentPath")).transpose()?;
                    let before = decode_png(&bytes)?;
                    Ok((before, diff_path, current_path))
                })
                .await
                .map_err(|e| anyhow::anyhow!("screenshot_diff baseline read failed: {e}"))??;
                let (tab_page, region) = resolve(&ctx, &args, region).await?;
                let shot = page::while_unpaused(
                    &tab_page,
                    capture(tab_page.driver().as_ref(), &region, Format::Png, None, css_scale, MAX_SAVED_SIDE),
                )
                .await?;
                let roots = ctx.file_roots.clone();
                tokio::task::spawn_blocking(move || -> anyhow::Result<ToolOutput> {
                    if let Some(path) = &current_path {
                        files::write(&roots, path, &shot.bytes, "currentPath")?;
                    }
                    let after = decode_png(&shot.bytes)?;
                    let diff = pixeldiff::diff(&before, &after, threshold)?;
                    let total = before.width as u64 * before.height as u64;
                    let mut result = json!({
                        "matches": diff.changed_pixels == 0,
                        "width": before.width,
                        "height": before.height,
                        "changedPixels": diff.changed_pixels,
                        "totalPixels": total,
                        "changedRatio": diff.changed_pixels as f64 / total as f64,
                        "threshold": threshold,
                    });
                    if let Some(path) = &current_path {
                        result["currentPath"] = json!(path);
                    }
                    match diff_path {
                        Some(path) => {
                            files::write(&roots, &path, &encode_png(&diff.image)?, "diffPath")?;
                            result["diffPath"] = json!(path);
                            crate::json_output(&result)
                        }
                        None if diff.changed_pixels > 0 && before.width.max(before.height) as f64 > MAX_INLINE_SIDE => {
                            result["note"] = json!("the diff image is larger than 8000 px per side; pass diffPath to save it");
                            crate::json_output(&result)
                        }
                        None if diff.changed_pixels > 0 => Ok(ToolOutput {
                            content: vec![Content::Text { text: serde_json::to_string(&result)? }, image_content(&encode_png(&diff.image)?, "image/png")],
                            is_error: false,
                            structured_content: None,
                        }),
                        None => crate::json_output(&result),
                    }
                })
                .await
                .map_err(|e| anyhow::anyhow!("screenshot_diff failed: {e}"))?
            }
            .await,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeCdp;
    use base64::Engine;

    #[test]
    fn only_wayland_screenshot_timeouts_suggest_a_visible_workspace() {
        let timeout = || DriverError::Timeout(Duration::from_secs(60));
        assert_eq!(screenshot_error(timeout(), false).to_string(), "timed out after 60000 ms");
        let hinted = screenshot_error(timeout(), true).to_string();
        assert!(hinted.contains("timed out after 60000 ms"));
        assert!(hinted.contains(browse_page::WAYLAND_FRAME_HINT));
        let other = screenshot_error(DriverError::Protocol("Chrome returned no image".into()), true);
        assert_eq!(other.to_string(), "Chrome returned no image");
    }

    #[tokio::test]
    async fn capture_reports_driver_timeouts_with_the_session_hint() {
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 800.0, 600.0, 800.0, 600.0);
        cdp.errors.lock().unwrap().insert("Page.captureScreenshot".into(), browse_cdp::CdpError::Timeout(60_000));
        let error = capture(driver_of(&cdp).as_ref(), &Region::Viewport, Format::Png, None, true, MAX_SAVED_SIDE)
            .await.err().expect("the driver timed out").to_string();
        assert!(error.contains("timed out after 60000 ms"), "{error}");
        assert_eq!(error.contains(browse_page::WAYLAND_FRAME_HINT), browse_page::wayland_session());
    }

    fn driver_of(cdp: &std::sync::Arc<FakeCdp>) -> std::sync::Arc<browse_cdp::CdpTabDriver> {
        browse_cdp::CdpTabDriver::new(cdp.clone())
    }

    fn fake() -> std::sync::Arc<FakeCdp> {
        let cdp = FakeCdp::new();
        let image = crate::pixeldiff::Rgba { width: 1, height: 1, data: vec![0, 0, 0, 255] };
        cdp.reply(
            "Page.captureScreenshot",
            json!({ "data": base64::engine::general_purpose::STANDARD.encode(crate::pixeldiff::encode_png(&image).unwrap()) }),
        );
        cdp
    }

    fn layout(cdp: &FakeCdp, page_x: f64, page_y: f64, width: f64, height: f64, content_width: f64, content_height: f64) {
        cdp.reply(
            "Page.getLayoutMetrics",
            json!({
                "cssVisualViewport": { "pageX": page_x, "pageY": page_y, "clientWidth": width, "clientHeight": height, "zoom": 1.0 },
                "visualViewport": { "clientWidth": width },
                "cssContentSize": { "width": content_width, "height": content_height },
            }),
        );
    }

    fn clip_of(params: &Value) -> (f64, f64, f64, f64) {
        let clip = &params["clip"];
        let field = |name: &str| clip[name].as_f64().unwrap();
        (field("x"), field("y"), field("width"), field("height"))
    }

    fn last_clip(cdp: &FakeCdp) -> (Value, (f64, f64, f64, f64)) {
        let calls = cdp.calls("Page.captureScreenshot");
        let params = calls.last().expect("a capture").0.clone();
        let clip = clip_of(&params);
        (params, clip)
    }

    #[test]
    fn clips_round_to_whole_pixels() {
        assert_eq!(whole_clip((10.5, 20.25, 100.0, 50.0)), (11.0, 20.0, 100.0, 50.0));
        assert_eq!(whole_clip((0.0, 0.0, 1280.0, 720.0)), (0.0, 0.0, 1280.0, 720.0));
        assert_eq!(whole_clip((99.6, 100.4, 719.6, 0.4)), (100.0, 100.0, 720.0, 1.0));
        // A box smaller than a pixel still covers one.
        assert_eq!(whole_clip((5.0, 5.0, 1e-20, 1e-20)), (5.0, 5.0, 1.0, 1.0));
    }

    #[test]
    fn clamp_keeps_a_one_pixel_viewport_inside() {
        assert_eq!(clamp_clip((10.0, 10.0, 20.0, 20.0), (5.0, 5.0, 1.0, 1.0)), (5.0, 5.0, 1.0, 1.0));
    }

    /// A fake capture surface of `width`x`height` device pixels whose pixels carry their own coordinates.
    fn surface(cdp: &FakeCdp, width: u32, height: u32) {
        let data = (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| [x as u8, y as u8, ((x >> 8) | ((y >> 8) << 4)) as u8, 255]))
            .collect();
        let image = crate::pixeldiff::Rgba { width, height, data };
        cdp.reply(
            "Page.captureScreenshot",
            json!({ "data": base64::engine::general_purpose::STANDARD.encode(crate::pixeldiff::encode_png(&image).unwrap()) }),
        );
    }

    /// Where on the surface the shot's top-left pixel came from.
    fn origin(shot: &Shot) -> (u32, u32) {
        let image = decode_png(&shot.bytes).unwrap();
        let [r, g, b, _] = image.data[..4] else { unreachable!() };
        (r as u32 + (b as u32 & 15) * 256, g as u32 + (b as u32 >> 4) * 256)
    }

    /// On-screen captures take the whole viewport: a clip would make Chrome resize the user's view while capturing.
    fn assert_no_clips(cdp: &FakeCdp) {
        let calls = cdp.calls("Page.captureScreenshot");
        assert!(!calls.is_empty());
        for (params, _) in &calls {
            assert!(params.get("clip").is_none(), "{params}");
            assert_eq!(params["captureBeyondViewport"], json!(false), "{params}");
        }
    }

    async fn shoot(cdp: &std::sync::Arc<FakeCdp>, region: Region, css_scale: bool, max_side: f64) -> Shot {
        capture(driver_of(cdp).as_ref(), &region, Format::Png, None, css_scale, max_side).await.unwrap()
    }

    #[tokio::test]
    async fn captures_inside_the_viewport_cut_whole_pixels_out_of_the_viewport() {
        let cdp = fake();
        layout(&cdp, 10.3, 100.5, 800.0, 600.0, 1600.4, 2400.6);
        surface(&cdp, 800, 600);

        let shot = shoot(&cdp, Region::Viewport, true, MAX_SAVED_SIDE).await;
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((800, 600), (0, 0)));
        let shot = shoot(&cdp, Region::Clip(50.4, 30.6, 100.2, 50.3), true, MAX_SAVED_SIDE).await;
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((100, 50), (51, 31)));
        // Near the edge the region is shifted inside the viewport, not shrunk.
        let shot = shoot(&cdp, Region::Clip(700.4, 550.0, 100.0, 50.0), true, MAX_SAVED_SIDE).await;
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((100, 50), (700, 550)));
        assert_no_clips(&cdp);
        let (params, _) = cdp.calls("Page.captureScreenshot").pop().unwrap();
        assert_eq!((params["optimizeForSpeed"].clone(), params.get("quality")), (json!(true), None), "{params}");
    }

    #[tokio::test]
    async fn a_1x_viewport_in_jpeg_or_webp_is_chromes_own_image() {
        let cdp = fake();
        layout(&cdp, 10.3, 100.5, 800.0, 600.0, 1600.4, 2400.6);
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 80).encode(&vec![200; 800 * 600 * 3], 800, 600, jpeg_encoder::ColorType::Rgb).unwrap();
        // A lossless WebP header for 800x600.
        let bits: u32 = 799 | (599 << 14);
        let mut webp = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        webp.extend_from_slice(&bits.to_le_bytes());
        webp.resize(32, 0);
        for (format, bytes) in [(Format::Jpeg, jpeg), (Format::Webp, webp)] {
            cdp.reply("Page.captureScreenshot", json!({ "data": base64::engine::general_purpose::STANDARD.encode(&bytes) }));
            let shot = capture(driver_of(&cdp).as_ref(), &Region::Viewport, format, Some(60), true, MAX_SAVED_SIDE).await.unwrap();
            assert_eq!((shot.format, shot.width, shot.height, shot.note.as_deref()), (format, 800, 600, None));
            assert_eq!(shot.bytes, bytes);
            let (params, _) = cdp.calls("Page.captureScreenshot").pop().unwrap();
            assert_eq!((params["format"].clone(), params["quality"].clone()), (json!(format.name()), json!(60)), "{params}");
            assert_eq!(params.get("optimizeForSpeed"), None, "{params}");
        }
        assert_eq!(cdp.calls("Page.captureScreenshot").len(), 2);
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn clip_size_does_not_depend_on_the_scroll_offset() {
        let cdp = fake();
        surface(&cdp, 800, 600);
        let mut shots = Vec::new();
        for page_y in [100.0, 100.5] {
            layout(&cdp, 10.3, page_y, 800.0, 600.0, 1600.4, 2400.6);
            let shot = shoot(&cdp, Region::Clip(40.0, 30.0, 100.0, 50.0), true, MAX_SAVED_SIDE).await;
            shots.push(((shot.width, shot.height), origin(&shot)));
        }
        assert_eq!(shots, [((100, 50), (40, 30)), ((100, 50), (40, 31))]);
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn full_page_inside_the_viewport_keeps_its_size() {
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 1280.0, 720.0, 1280.4, 720.3);
        surface(&cdp, 1280, 720);
        let shot = shoot(&cdp, Region::FullPage, true, MAX_SAVED_SIDE).await;
        assert_eq!((shot.width, shot.height), (1280, 720));
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn full_page_beyond_the_viewport_is_taken_whole() {
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 1280.0, 720.0, 1280.4, 2400.7);
        capture(driver_of(&cdp).as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();

        let (params, clip) = last_clip(&cdp);
        assert_eq!(clip, (0.0, 0.0, 1280.0, 2401.0));
        assert_eq!(params["captureBeyondViewport"], json!(true), "{params}");
    }

    #[tokio::test]
    async fn a_zero_width_viewport_still_captures_beyond_it() {
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 0.4, 720.0, 1280.4, 2400.7);
        capture(driver_of(&cdp).as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();

        let (params, clip) = last_clip(&cdp);
        assert_eq!(clip, (0.0, 0.0, 1280.0, 2401.0));
        assert_eq!(params["captureBeyondViewport"], json!(true), "{params}");
    }

    #[tokio::test]
    async fn a_clip_above_the_viewport_is_clamped_to_its_origin() {
        let cdp = fake();
        layout(&cdp, 10.3, 100.5, 800.0, 600.0, 1600.4, 2400.6);
        surface(&cdp, 800, 600);
        let shot = shoot(&cdp, Region::Clip(-0.3, -0.2, 100.0, 50.0), true, MAX_SAVED_SIDE).await;
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((100, 50), (0, 1)));
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn an_edge_clip_keeps_its_size_at_any_scroll_offset() {
        let cdp = fake();
        surface(&cdp, 800, 600);
        let mut shots = Vec::new();
        for page_y in [100.4, 100.6] {
            layout(&cdp, 10.0, page_y, 800.0, 600.0, 1600.0, 2400.0);
            let shot = shoot(&cdp, Region::Clip(0.0, 0.4, 100.0, 600.0), true, MAX_SAVED_SIDE).await;
            shots.push(((shot.width, shot.height), origin(&shot)));
        }
        assert_eq!(shots, [((100, 600), (0, 0)), ((100, 600), (0, 0))]);
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn scaling_down_keeps_the_clip_whole() {
        let cdp = fake();
        layout(&cdp, 10.0, 100.0, 800.0, 600.0, 800.0, 600.0);
        surface(&cdp, 800, 600);
        let shot = shoot(&cdp, Region::Clip(20.2, 30.7, 100.0, 50.0), true, 50.0).await;
        // Each image pixel averages a 2x2 block, the first one starting at (20, 31).
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((50, 25), (21, 32)));
        assert!(shot.note.unwrap().contains("scaled down to 50%"));
        assert_no_clips(&cdp);
    }

    #[tokio::test]
    async fn page_zoom_and_a_2x_screen_convert_regions_to_device_pixels() {
        // 125% page zoom on a 2x screen: 960x400 CSS pixels fill 1200x500 DIP, 2400x1000 device pixels.
        let cdp = fake();
        cdp.reply(
            "Page.getLayoutMetrics",
            json!({
                "cssVisualViewport": { "pageX": 0.0, "pageY": 100.0, "clientWidth": 960.0, "clientHeight": 400.0, "zoom": 1.25 },
                "visualViewport": { "clientWidth": 2400.0 },
                "cssContentSize": { "width": 960.0, "height": 3000.0 },
            }),
        );
        surface(&cdp, 2400, 1000);
        let shot = shoot(&cdp, Region::Viewport, true, MAX_SAVED_SIDE).await;
        assert_eq!((shot.width, shot.height, shot.scale), (960, 400, 1.0));
        let shot = shoot(&cdp, Region::Viewport, false, MAX_SAVED_SIDE).await;
        assert_eq!((shot.width, shot.height, shot.scale), (2400, 1000, 2.5));

        // CSS (40, 40) is 50 DIP into the viewport, 100 device pixels.
        let shot = shoot(&cdp, Region::Clip(40.0, 40.0, 80.0, 40.0), false, MAX_SAVED_SIDE).await;
        assert_eq!(((shot.width, shot.height), origin(&shot)), ((200, 100), (100, 100)));
        let shot = shoot(&cdp, Region::Clip(40.0, 40.0, 80.0, 40.0), true, MAX_SAVED_SIDE).await;
        assert_eq!((shot.width, shot.height, shot.scale), (80, 40, 1.0));
        assert_no_clips(&cdp);

        capture(driver_of(&cdp).as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();
        let (params, clip) = last_clip(&cdp);
        assert_eq!(clip, (0.0, 0.0, 1200.0, 3750.0));
        assert_eq!(params["captureBeyondViewport"], json!(true), "{params}");
    }

    #[tokio::test]
    async fn an_emulated_scale_factor_sets_the_ratio_the_layout_metrics_miss() {
        // deviceScaleFactor 3 on a 1x screen: the layout metrics still say 1x, the captures come back at 3x.
        use browse_core::{Emulation, ViewportOverride};
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 400.0, 700.0, 400.0, 3000.0);
        surface(&cdp, 1200, 2100);
        let driver = driver_of(&cdp);
        let emulate = |factor: f64| {
            Emulation::Viewport(Some(ViewportOverride { width: 400, height: 700, device_scale_factor: factor, mobile: true }))
        };
        driver.emulate(emulate(3.0)).await.unwrap();
        let shot = capture(driver.as_ref(), &Region::Viewport, Format::Png, None, false, MAX_SAVED_SIDE).await.unwrap();
        assert_eq!((shot.width, shot.height, shot.scale), (1200, 2100, 3.0));
        let shot = capture(driver.as_ref(), &Region::Viewport, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();
        assert_eq!((shot.width, shot.height), (400, 700));

        capture(driver.as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();
        let (params, clip) = last_clip(&cdp);
        assert_eq!(clip, (0.0, 0.0, 400.0, 3000.0));
        assert!((params["clip"]["scale"].as_f64().unwrap() - 1.0 / 3.0).abs() < 1e-9, "{params}");
        // 9000 device pixels are over the inline limit.
        capture(driver.as_ref(), &Region::FullPage, Format::Png, None, false, 8000.0).await.unwrap();
        let (params, _) = last_clip(&cdp);
        assert!((params["clip"]["scale"].as_f64().unwrap() - 8000.0 / 9000.0).abs() < 1e-9, "{params}");

        // 0 and a reset go back to the screen's ratio.
        driver.emulate(emulate(0.0)).await.unwrap();
        capture(driver.as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();
        assert_eq!(last_clip(&cdp).0["clip"]["scale"], json!(1.0));
        driver.emulate(emulate(3.0)).await.unwrap();
        driver.emulate(Emulation::Viewport(None)).await.unwrap();
        capture(driver.as_ref(), &Region::FullPage, Format::Png, None, true, MAX_SAVED_SIDE).await.unwrap();
        assert_eq!(last_clip(&cdp).0["clip"]["scale"], json!(1.0));
    }

    #[tokio::test]
    async fn a_viewport_without_a_visible_area_is_a_user_error() {
        let cdp = fake();
        layout(&cdp, 0.0, 0.0, 0.4, 720.0, 1280.0, 720.0);
        let error = capture(driver_of(&cdp).as_ref(), &Region::Viewport, Format::Png, None, true, MAX_SAVED_SIDE).await.err().expect("the capture must fail");
        assert!(error.to_string().contains("no visible area"), "{error}");
        assert!(cdp.calls("Page.captureScreenshot").is_empty());
    }
}
