//! Pointer, keyboard, drag, viewport, and screenshot operations for `FfExtTabDriver`.
//!
//! Rejects uncertain child-frame resolution, scaled/transformed iframe coordinate guessing,
//! cross-frame drags, and document replacement during input.

use std::collections::HashSet;

use base64::Engine;
use browse_core::{
    Delivery, DocumentId, DragDelivery, DragOutcome, DriverError, DriverResult, FrameId, Image, ImageFormat, KeyEvent, Modifiers,
    PointerEvent, PointerStep, Screenshot, ScreenshotArea, SideEffect, Viewport,
};
use serde_json::{Value, json};

use crate::tab::FfExtTabDriver;
use crate::transport::RpcError;

const MAX_FRAME_DEPTH: usize = 16;

impl FfExtTabDriver {
    async fn prepare_frame_rpc(
        &self,
        raw_fid: i64,
        payload: &mut Value,
    ) -> DriverResult<(FrameId, DocumentId, String)> {
        let fid = self.shared.frame_id(raw_fid);
        let doc = self.shared.current_doc(&fid).ok_or(DriverError::Stale)?;
        let expected_token = self.ensure_frame_doc_token(&fid, doc).await?;
        if let Some(map) = payload.as_object_mut() {
            map.insert("expectedDocToken".into(), json!(expected_token));
        }
        Ok((fid, doc, expected_token))
    }

    async fn dispatch_frame_rpc(&self, raw_fid: i64, action: &str, payload: Value) -> Result<Value, RpcError> {
        self.shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": raw_fid,
                    "action": action,
                    "payload": payload,
                }),
            )
            .await
    }

    /// Sends a read-only `frame.rpc` and verifies the replying document still matches the preflight one.
    async fn send_frame_rpc(
        &self,
        raw_fid: i64,
        action: &str,
        mut payload: Value,
    ) -> DriverResult<Value> {
        let (fid, doc, expected_token) = self.prepare_frame_rpc(raw_fid, &mut payload).await?;
        let raw = self.dispatch_frame_rpc(raw_fid, action, payload).await.map_err(RpcError::into_driver_error)?;
        self.shared.verify_frame_reply(&fid, doc, Some(expected_token.as_str()), raw)
    }

    /// Sends a side-effecting `frame.rpc`, separating preflight rejection (`NotSent`) from post-send
    /// document-identity failures or mid-flight stale replies (`Uncertain` with a non-retryable
    /// `DriverError::Interrupted`).
    async fn send_input_rpc(
        &self,
        raw_fid: i64,
        action: &str,
        mut payload: Value,
        effect: SideEffect,
    ) -> Delivery<Value, DriverError> {
        let (fid, doc, expected_token) = match self.prepare_frame_rpc(raw_fid, &mut payload).await {
            Ok(prepared) => prepared,
            Err(err) => return Delivery::NotSent(err),
        };
        let raw = match self.dispatch_frame_rpc(raw_fid, action, payload).await {
            Ok(raw) => raw,
            Err(rpc_err) => {
                let preflight_stale = rpc_err.code == "stale" && is_preflight_stale(&rpc_err.message);
                return match rpc_err.into_driver_error() {
                    DriverError::Stale if !preflight_stale => {
                        Delivery::Uncertain { err: post_send_stale(action), effect }
                    }
                    err => Delivery::from_driver_result(Err(err), effect),
                };
            }
        };
        match self.shared.verify_frame_reply(&fid, doc, Some(expected_token.as_str()), raw) {
            Ok(value) => Delivery::Acked(value),
            Err(DriverError::Stale) => Delivery::Uncertain { err: post_send_stale(action), effect },
            Err(err) => Delivery::Uncertain { err, effect },
        }
    }

    async fn active_input_frame(&self) -> DriverResult<i64> {
        let mut current = 0i64;
        if !self.has_child_frames() {
            return Ok(current);
        }
        let mut visited = HashSet::new();
        visited.insert(current);
        for _ in 0..MAX_FRAME_DEPTH {
            let act = self.send_frame_rpc(current, "activeIframe", json!({})).await?;
            if !act.get("isIframe").and_then(Value::as_bool).unwrap_or(false) {
                return Ok(current);
            }
            let child_raw = if let Some(fid) = act.get("frameId").and_then(Value::as_i64).filter(|&id| id >= 0) {
                fid
            } else {
                let parent_fid = self.shared.frame_id(current);
                let src = act.get("src").and_then(Value::as_str).unwrap_or("");
                let name = act.get("name").and_then(Value::as_str).unwrap_or("");
                let child = self.resolve_child_frame(&parent_fid, src, name).await.ok_or(DriverError::Stale)?;
                self.shared.parse_frame_id(&child)?
            };
            if !visited.insert(child_raw) {
                return Err(DriverError::Stale);
            }
            current = child_raw;
        }
        Ok(current)
    }

    /// Resolves a page coordinate `(x, y)` through any nested iframes, returning
    /// `(frame_id, local_x, local_y, top_screen_origin)`.
    /// Rejects transformed/scaled iframes and ambiguous child frames instead of guessing coordinates.
    async fn resolve_point_frame(&self, mut x: f64, mut y: f64) -> DriverResult<(i64, f64, f64, Option<(f64, f64)>)> {
        let mut target_frame_id = 0i64;
        let mut top_screen_origin: Option<(f64, f64)> = None;
        if !self.has_child_frames() {
            return Ok((target_frame_id, x, y, None));
        }
        let mut visited = HashSet::new();
        visited.insert(target_frame_id);
        for _ in 0..MAX_FRAME_DEPTH {
            let hit = self.send_frame_rpc(target_frame_id, "iframeHit", json!({ "x": x, "y": y })).await?;
            if !hit.get("isIframe").and_then(Value::as_bool).unwrap_or(false) {
                break;
            }
            if target_frame_id == 0
                && let (Some(ox), Some(oy)) = (
                    hit.get("screenOriginX").and_then(Value::as_f64),
                    hit.get("screenOriginY").and_then(Value::as_f64),
                )
            {
                top_screen_origin = Some((ox, oy));
            }
            if hit.get("transformed").and_then(Value::as_bool).unwrap_or(false) {
                return Err(DriverError::Unsupported("transformed or scaled iframe input"));
            }
            let child_raw = if let Some(fid) = hit.get("frameId").and_then(Value::as_i64).filter(|&id| id >= 0) {
                fid
            } else {
                let parent_fid = self.shared.frame_id(target_frame_id);
                let src = hit.get("src").and_then(Value::as_str).unwrap_or("");
                let name = hit.get("name").and_then(Value::as_str).unwrap_or("");
                let child = self.resolve_child_frame(&parent_fid, src, name).await.ok_or(DriverError::Stale)?;
                self.shared.parse_frame_id(&child)?
            };
            if !visited.insert(child_raw) {
                return Err(DriverError::Stale);
            }
            x -= hit.get("left").and_then(Value::as_f64).unwrap_or(0.0);
            y -= hit.get("top").and_then(Value::as_f64).unwrap_or(0.0);
            target_frame_id = child_raw;
        }
        Ok((target_frame_id, x, y, top_screen_origin))
    }

    pub(crate) async fn do_pointer(&self, event: PointerEvent) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let (x, y) = match &event {
            PointerEvent::Move { x, y, .. }
            | PointerEvent::Down { x, y, .. }
            | PointerEvent::Up { x, y, .. }
            | PointerEvent::Wheel { x, y, .. } => (*x, *y),
        };
        let (target_frame_id, local_x, local_y, top_screen_origin) = self.resolve_point_frame(x, y).await?;
        let screen = (target_frame_id != 0)
            .then_some(top_screen_origin)
            .flatten()
            .map(|(ox, oy)| ((ox + x).round(), (oy + y).round()));
        let payload = pointer_payload(&event, local_x, local_y, screen);
        if matches!(event, PointerEvent::Down { .. } | PointerEvent::Up { .. }) {
            self.send_input_rpc(target_frame_id, "pointer", payload, SideEffect::Click).await.into_result()?;
        } else {
            self.send_frame_rpc(target_frame_id, "pointer", payload).await?;
        }
        Ok(())
    }

    pub(crate) async fn do_key(&self, event: KeyEvent) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let target_frame_id = self.active_input_frame().await?;
        let res = self
            .send_input_rpc(
                target_frame_id,
                "key",
                json!({
                    "down": event.down,
                    "key": event.key,
                    "code": event.code,
                    "text": event.text,
                    "modifiers": event.modifiers.bits(),
                }),
                SideEffect::Press,
            )
            .await
            .into_result()?;
        if res.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(DriverError::Unsupported("this key input"));
        }
        Ok(())
    }

    pub(crate) async fn do_insert_text(&self, text: &str) -> DriverResult<()> {
        self.shared.ensure_open()?;
        let target_frame_id = self.active_input_frame().await?;
        let res = self
            .send_input_rpc(target_frame_id, "insertText", json!({ "text": text }), SideEffect::Type)
            .await
            .into_result()?;
        if res.get("ok").and_then(Value::as_bool) == Some(false) {
            return Err(DriverError::Unsupported("text input into an element that is not editable"));
        }
        Ok(())
    }

    pub(crate) async fn do_drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        steps: &[PointerStep],
        modifiers: Modifiers,
    ) -> DragDelivery {
        let resolved: DriverResult<_> = async {
            self.shared.ensure_open()?;
            let (from_frame, from_x, from_y, top_screen_origin) = self.resolve_point_frame(from.0, from.1).await?;
            let (to_frame, to_x, to_y, _) = self.resolve_point_frame(to.0, to.1).await?;
            if from_frame != to_frame {
                return Err(DriverError::Unsupported("cross-frame drag"));
            }
            Ok((from_frame, from_x, from_y, top_screen_origin, to_x, to_y))
        }
        .await;
        let (from_frame, from_x, from_y, top_screen_origin, to_x, to_y) = match resolved {
            Ok(v) => v,
            Err(err) => return DragDelivery::NotSent(err),
        };
        let dx = from.0 - from_x;
        let dy = from.1 - from_y;
        let step_json: Vec<Value> = steps.iter().map(|s| json!({ "x": s.x - dx, "y": s.y - dy })).collect();
        let mut payload = json!({
            "fromX": from_x,
            "fromY": from_y,
            "toX": to_x,
            "toY": to_y,
            "steps": step_json,
            "modifiers": modifiers.bits(),
        });
        if from_frame != 0
            && let Some((ox, oy)) = top_screen_origin
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("frameScreenX".into(), json!((ox + dx).round()));
            obj.insert("frameScreenY".into(), json!((oy + dy).round()));
        }
        // The content script runs `handleDrag` synchronously: HTML5 drags dispatch only DragEvents (never pressing a
        // mouse button), and non-draggable drags run down/move/up in one turn, so no button is left held to reconcile.
        let res = match self.send_input_rpc(from_frame, "drag", payload, SideEffect::Drag).await {
            Delivery::Acked(res) => res,
            Delivery::NotSent(err) => return DragDelivery::NotSent(err),
            Delivery::Uncertain { err, .. } => return DragDelivery::Uncertain { err, button_may_be_held: false },
        };
        match res.get("outcome").and_then(Value::as_str) {
            Some("dropped") => DragDelivery::Acked(DragOutcome::Dropped),
            Some("not_draggable") => DragDelivery::Acked(DragOutcome::NotDraggable),
            // Content already dispatched `dragstart` (and `dragenter`/`dragover`/`dragend` for `not_accepted`),
            // so page handlers may have acted, without pressing a mouse button.
            Some("cancelled") | Some("not_accepted") => DragDelivery::Uncertain {
                err: DriverError::Unsupported("a drag the page cancelled or did not accept"),
                button_may_be_held: false,
            },
            _ => DragDelivery::Uncertain {
                err: DriverError::Protocol("unexpected drag outcome".into()),
                button_may_be_held: false,
            },
        }
    }

    pub(crate) async fn do_viewport(&self) -> DriverResult<Viewport> {
        self.shared.ensure_open()?;
        let metrics = self.send_frame_rpc(0, "viewport", json!({})).await?;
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
        let mut params = json!({
            "tabId": self.shared.tab_id,
            "format": req_fmt,
            "quality": shot.quality,
        });
        if let ScreenshotArea::Clip { rect, .. } = shot.area {
            params["rect"] = json!({
                "x": rect.x,
                "y": rect.y,
                "width": rect.width,
                "height": rect.height,
            });
        }
        if (shot.scale - 1.0).abs() > 0.001 && shot.scale > 0.0 {
            let dpr = self.do_viewport().await.map(|v| v.device_pixel_ratio).unwrap_or(1.0);
            params["scale"] = json!(shot.scale * dpr);
        }
        let res = self
            .shared
            .transport
            .send("tabs.screenshot", params)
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
        let note = (shot.format == ImageFormat::Webp)
            .then(|| "returned PNG (Firefox WebExtension supports PNG/JPEG)".to_string());
        Ok(Image { bytes, format, note })
    }
}

/// Whether a Firefox extension `stale` RPC error came from a guard that ran before dispatching the action.
fn is_preflight_stale(message: &str) -> bool {
    message.starts_with("document changed before action ")
        || message.starts_with("content script unavailable in frame:")
}

fn post_send_stale(action: &str) -> DriverError {
    DriverError::Interrupted {
        message: format!("the frame changed while {action} was in flight; it may already have run"),
        reattached: false,
    }
}

fn pointer_payload(event: &PointerEvent, x: f64, y: f64, screen: Option<(f64, f64)>) -> Value {
    let mut payload = match event {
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
    };
    if let (Some((sx, sy)), Some(obj)) = (screen, payload.as_object_mut()) {
        obj.insert("screenX".into(), json!(sx));
        obj.insert("screenY".into(), json!(sy));
    }
    payload
}