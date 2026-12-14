//! Pointer, keyboard, drag, viewport, and screenshot operations for `FfExtTabDriver`.

use base64::Engine;
use browse_core::{
    DragOutcome, DriverError, DriverResult, Image, ImageFormat, KeyEvent, Modifiers, PointerEvent, PointerStep,
    Screenshot, ScreenshotArea, Viewport,
};
use serde_json::{Value, json};

use crate::tab::FfExtTabDriver;
use crate::transport::RpcError;

impl FfExtTabDriver {
    async fn active_input_frame(&self) -> i64 {
        if self.has_child_frames()
            && let Ok(act) = self
                .shared
                .transport
                .send(
                    "frame.rpc",
                    json!({ "tabId": self.shared.tab_id, "frameId": 0, "action": "activeIframe", "payload": {} }),
                )
                .await
            && act.get("isIframe").and_then(Value::as_bool).unwrap_or(false)
        {
            let src = act.get("src").and_then(Value::as_str).unwrap_or("");
            let name = act.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(child) = self.resolve_child_frame(&self.shared.top, src, name).await
                && let Ok(child_raw) = self.shared.parse_frame_id(&child)
            {
                return child_raw;
            }
        }
        0
    }

    pub(crate) async fn do_pointer(&self, event: PointerEvent) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let (mut x, mut y) = match &event {
            PointerEvent::Move { x, y, .. }
            | PointerEvent::Down { x, y, .. }
            | PointerEvent::Up { x, y, .. }
            | PointerEvent::Wheel { x, y, .. } => (*x, *y),
        };

        let mut target_frame_id = 0i64;
        if self.has_child_frames()
            && let Ok(hit) = self
                .shared
                .transport
                .send(
                    "frame.rpc",
                    json!({ "tabId": self.shared.tab_id, "frameId": 0, "action": "iframeHit", "payload": { "x": x, "y": y } }),
                )
                .await
            && hit.get("isIframe").and_then(Value::as_bool).unwrap_or(false)
        {
            let src = hit.get("src").and_then(Value::as_str).unwrap_or("");
            let name = hit.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(child) = self.resolve_child_frame(&self.shared.top, src, name).await
                && let Ok(child_raw) = self.shared.parse_frame_id(&child)
            {
                x -= hit.get("left").and_then(Value::as_f64).unwrap_or(0.0);
                y -= hit.get("top").and_then(Value::as_f64).unwrap_or(0.0);
                target_frame_id = child_raw;
            }
        }

        self.shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": target_frame_id,
                    "action": "pointer",
                    "payload": pointer_payload(&event, x, y),
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    pub(crate) async fn do_key(&self, event: KeyEvent) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let target_frame_id = self.active_input_frame().await;
        self.shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": target_frame_id,
                    "action": "key",
                    "payload": {
                        "down": event.down,
                        "key": event.key,
                        "code": event.code,
                        "text": event.text,
                        "modifiers": event.modifiers.bits(),
                    },
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    pub(crate) async fn do_insert_text(&self, text: &str) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let target_frame_id = self.active_input_frame().await;
        self.shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": target_frame_id,
                    "action": "insertText",
                    "payload": { "text": text },
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        Ok(())
    }

    pub(crate) async fn do_drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
    ) -> DriverResult<DragOutcome> {
        self.shared.ensure_open()?;
        let step_json: Vec<Value> = steps.iter().map(|s| json!({ "x": s.x, "y": s.y })).collect();
        let res = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": 0,
                    "action": "drag",
                    "payload": {
                        "fromX": from.0,
                        "fromY": from.1,
                        "toX": to.0,
                        "toY": to.1,
                        "steps": step_json,
                        "modifiers": modifiers.bits(),
                    },
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        if res.get("outcome").and_then(Value::as_str) == Some("dropped") {
            Ok(DragOutcome::Dropped)
        } else {
            Ok(DragOutcome::NotDraggable)
        }
    }

    pub(crate) async fn do_viewport(&self) -> DriverResult<Viewport> {
        self.shared.ensure_open()?;
        let metrics = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({ "tabId": self.shared.tab_id, "frameId": 0, "action": "viewport", "payload": {} }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        let number = |index: usize| metrics.get(index).and_then(Value::as_f64);
        let width = number(2).unwrap_or(0.0);
        let height = number(3).unwrap_or(0.0);
        Ok(Viewport {
            page_x: number(0).unwrap_or(0.0),
            page_y: number(1).unwrap_or(0.0),
            width,
            height,
            layout_width: number(4).filter(|w| *w > 0.0),
            layout_height: number(5).filter(|h| *h > 0.0),
            content_width: number(6).filter(|w| *w > 0.0).unwrap_or(width),
            content_height: number(7).filter(|h| *h > 0.0).unwrap_or(height),
            device_pixel_ratio: number(8).filter(|d| *d > 0.0).unwrap_or(1.0),
            page_zoom: 1.0,
        })
    }

    pub(crate) async fn do_screenshot(&self, shot: Screenshot) -> DriverResult<Image> {
        self.shared.ensure_open()?;
        let req_fmt = match shot.format {
            ImageFormat::Jpeg => "jpeg",
            ImageFormat::Png | ImageFormat::Webp => "png",
        };
        let res = self
            .shared
            .transport
            .send(
                "tabs.screenshot",
                json!({
                    "tabId": self.shared.tab_id,
                    "format": req_fmt,
                    "quality": shot.quality,
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        let b64 = res
            .get("base64")
            .and_then(Value::as_str)
            .ok_or_else(|| DriverError::Protocol("tabs.screenshot returned no image data".into()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| DriverError::Protocol(format!("invalid screenshot base64: {e}")))?;
        let format = if res.get("format").and_then(Value::as_str) == Some("jpeg") {
            ImageFormat::Jpeg
        } else {
            ImageFormat::Png
        };
        let mut notes = Vec::new();
        if matches!(shot.area, ScreenshotArea::Clip { beyond_viewport: true, .. }) {
            notes.push("captured visible viewport only (Firefox WebExtension captureTab cannot capture beyond viewport)");
        }
        if shot.format == ImageFormat::Webp {
            notes.push("returned PNG (Firefox WebExtension supports PNG/JPEG)");
        }
        let note = (!notes.is_empty()).then(|| notes.join("; "));
        Ok(Image { bytes, format, note })
    }
}
fn pointer_payload(event: &PointerEvent, x: f64, y: f64) -> Value {
    match event {
        PointerEvent::Move { modifiers, .. } => {
            json!({ "kind": "move", "x": x, "y": y, "modifiers": modifiers.bits() })
        }
        PointerEvent::Down { button, click_count, modifiers, .. } => json!({
            "kind": "down",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "clickCount": click_count,
            "modifiers": modifiers.bits(),
        }),
        PointerEvent::Up { button, click_count, modifiers, .. } => json!({
            "kind": "up",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "clickCount": click_count,
            "modifiers": modifiers.bits(),
        }),
        PointerEvent::Wheel { delta_x, delta_y, modifiers, .. } => json!({
            "kind": "wheel",
            "x": x,
            "y": y,
            "deltaX": delta_x,
            "deltaY": delta_y,
            "modifiers": modifiers.bits(),
        }),
    }
}
