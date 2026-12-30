//! Script evaluation, packaged isolated-world operation dispatch, handle lifecycle, and frame element lookups.
//!
//! Security boundary: arbitrary agent-supplied JavaScript is NEVER executed in Firefox's MV2 content-script
//! realm (`World::Isolated`), because content scripts share `browser.storage` with the extension background page.
//! Only browse's packaged built-in operations (`installHelpers`, `installInjected`, allowlisted `callHelper`,
//! `selectState`, `probe`, `platform`, and `packaged` for exact calls of `browse_page::packaged` scripts with JSON
//! arguments) are translated into named RPCs with structured data args.

use std::collections::HashMap;
use std::path::PathBuf;

use browse_core::{
    Arg, CallOptions, DriverError, DriverResult, Eval, Evaluated, FrameId, Realm, Receiver, RemoteRef, Returns, World,
};
use serde_json::{Value, json};

use crate::tab::FfExtTabDriver;
use crate::transport::RpcError;

pub(crate) const ISOLATED_EVAL_UNSUPPORTED: &str =
    "isolated eval (the Firefox WebExtension driver only runs page scripts with world: \"main\")";

const ENCODE_CALL_PREFIX: &str =
    "function (spec, ...handles) { const args = JSON.parse(spec).map((a) => \"h\" in a ? handles[a.h] : \"u\" in a ? undefined : a.v); return this.";
const ENCODE_CALL_SUFFIX: &str = "(...args) }";

/// Extracts the helper method name from browse-page's exact `encode_call` wrapper, rejecting everything else.
fn parse_encode_call_method(function: &str) -> Option<&str> {
    let rest = function.strip_prefix(ENCODE_CALL_PREFIX)?;
    let method = rest.strip_suffix(ENCODE_CALL_SUFFIX)?;
    let valid = !method.is_empty()
        && method.len() <= 64
        && method.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
        && !method.as_bytes()[0].is_ascii_digit();
    valid.then_some(method)
}

/// Recognizes browse-page's exact `select_state` inspection function (`browse-page/src/tools.rs`).
fn is_select_state_declaration(function: &str) -> bool {
    let compact: String = function.split_whitespace().collect::<Vec<_>>().join(" ");
    compact == "function (element) { if (!(element instanceof HTMLSelectElement)) return null; return { multiple: element.multiple, disabled: element.matches(\":disabled\"), selectedIndex: element.selectedIndex, options: Array.from(element.options).map((option, index) => ({ index, value: option.value, label: option.label, disabled: option.disabled || !!(option.parentElement && option.parentElement.nodeName === \"OPTGROUP\" && option.parentElement.disabled), hidden: !!option.hidden, })), }; }"
}

impl FfExtTabDriver {
    pub(crate) async fn do_evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.shared.ensure_open()?;
        let raw_fid = self.shared.parse_frame_id(&realm.frame)?;
        let doc = self.shared.current_doc(&realm.frame).ok_or(DriverError::Stale)?;

        match realm.world {
            World::Isolated => {
                // Only exact built-in packaged operations are permitted in the MV2 content script.
                let (action, payload) = if opts.returns == Returns::Ref && expression == browse_page::helpers_source() {
                    ("installHelpers", json!({}))
                } else if opts.returns == Returns::Json && !opts.await_promise && expression == "0" {
                    ("probe", json!({}))
                } else if opts.returns == Returns::Json && !opts.await_promise && expression == "navigator.platform" {
                    ("platform", json!({}))
                } else if opts.returns == Returns::Json
                    && let Some((script, args)) = browse_page::packaged::parse_call(expression)
                {
                    ("packaged", json!({ "name": script.name, "args": args, "awaitPromise": opts.await_promise }))
                } else {
                    return Err(DriverError::Unsupported(ISOLATED_EVAL_UNSUPPORTED));
                };

                let expected_token = self.shared.current_doc_token(&realm.frame);
                let mut payload_obj = payload;
                if let Some(ref tok) = expected_token
                    && let Some(map) = payload_obj.as_object_mut()
                {
                    map.insert("expectedDocToken".into(), json!(tok));
                }

                let res = self
                    .shared
                    .transport
                    .send(
                        "frame.rpc",
                        json!({
                            "tabId": self.shared.tab_id,
                            "frameId": raw_fid,
                            "action": action,
                            "payload": payload_obj,
                        }),
                    )
                    .await;
                match res {
                    Ok(raw) => {
                        let value = self.shared.verify_frame_reply(
                            &realm.frame,
                            doc,
                            expected_token.as_deref(),
                            raw,
                        )?;
                        Ok(Ok(self.decode_eval(&realm.frame, World::Isolated, doc, value)))
                    }
                    Err(e) if e.code == "js_error" => Ok(Err(e.into_js_error())),
                    Err(e) => Err(e.into_driver_error()),
                }
            }
            World::Main => {
                if opts.returns == Returns::Ref {
                    return Err(DriverError::Unsupported("MAIN world object handle"));
                }
                // MAIN-world evaluation requires verified document identity before execution.
                let expected_token = self.ensure_frame_doc_token(&realm.frame, doc).await?;
                let res = self
                    .shared
                    .transport
                    .send(
                        "frame.evalMain",
                        json!({
                            "tabId": self.shared.tab_id,
                            "frameId": raw_fid,
                            "isCall": false,
                            "code": expression,
                            "args": [],
                            "awaitPromise": opts.await_promise,
                            "expectedDocToken": expected_token,
                        }),
                    )
                    .await;
                match res {
                    Ok(raw) => {
                        let value = self.shared.verify_frame_reply(
                            &realm.frame,
                            doc,
                            Some(expected_token.as_str()),
                            raw,
                        )?;
                        Ok(Ok(self.decode_eval(&realm.frame, World::Main, doc, value)))
                    }
                    Err(e) if e.code == "js_error" => Ok(Err(e.into_js_error())),
                    Err(e) => Err(e.into_driver_error()),
                }
            }
        }
    }

    pub(crate) async fn do_call(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval {
        self.shared.ensure_open()?;
        let (frame, world, receiver_token, expected_doc) = match on {
            Receiver::Global(realm) => {
                let doc = self.shared.current_doc(&realm.frame).ok_or(DriverError::Stale)?;
                (realm.frame.clone(), realm.world, None, doc)
            }
            Receiver::Ref(r) => {
                let current = self.shared.current_doc(&r.frame).ok_or(DriverError::Stale)?;
                if current != r.document {
                    return Err(DriverError::Stale);
                }
                (r.frame.clone(), r.world, Some(r.token().to_string()), r.document)
            }
        };
        let raw_fid = self.shared.parse_frame_id(&frame)?;

        match world {
            World::Isolated => {
                let Some(recv_token) = receiver_token else {
                    return Err(DriverError::Unsupported(ISOLATED_EVAL_UNSUPPORTED));
                };
                let expected_token = self.shared.current_doc_token(&frame).ok_or(DriverError::Stale)?;

                let (action, mut payload) = if args.is_empty()
                    && let Some(frame_seq) = browse_page::parse_install_injected_frame_seq(function)
                {
                    (
                        "installInjected",
                        json!({
                            "receiverToken": recv_token,
                            "frameSeq": frame_seq,
                        }),
                    )
                } else if let Some(method) = parse_encode_call_method(function) {
                    let Some(Arg::Json(Value::String(spec_json))) = args.first() else {
                        return Err(DriverError::Unsupported(ISOLATED_EVAL_UNSUPPORTED));
                    };
                    let mut handle_tokens = Vec::with_capacity(args.len().saturating_sub(1));
                    for arg in &args[1..] {
                        match arg {
                            Arg::Ref(r) => {
                                if r.frame != frame || r.document != expected_doc {
                                    return Err(DriverError::Stale);
                                }
                                handle_tokens.push(r.token().to_string());
                            }
                            _ => return Err(DriverError::Unsupported(ISOLATED_EVAL_UNSUPPORTED)),
                        }
                    }
                    (
                        "callHelper",
                        json!({
                            "receiverToken": recv_token,
                            "method": method,
                            "specJson": spec_json,
                            "handleTokens": handle_tokens,
                            "returnsRef": opts.returns == Returns::Ref,
                            "awaitPromise": opts.await_promise,
                        }),
                    )
                } else if is_select_state_declaration(function)
                    && args.len() == 1
                    && let Arg::Ref(el) = &args[0]
                {
                    if el.frame != frame || el.document != expected_doc {
                        return Err(DriverError::Stale);
                    }
                    ("selectState", json!({ "elementToken": el.token() }))
                } else {
                    return Err(DriverError::Unsupported(ISOLATED_EVAL_UNSUPPORTED));
                };

                if let Some(map) = payload.as_object_mut() {
                    map.insert("expectedDocToken".into(), json!(expected_token));
                }

                let res = self
                    .shared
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
                    .await;
                match res {
                    Ok(raw) => {
                        let value = self.shared.verify_frame_reply(
                            &frame,
                            expected_doc,
                            Some(expected_token.as_str()),
                            raw,
                        )?;
                        Ok(Ok(self.decode_eval(&frame, World::Isolated, expected_doc, value)))
                    }
                    Err(e) if e.code == "js_error" => Ok(Err(e.into_js_error())),
                    Err(e) => Err(e.into_driver_error()),
                }
            }
            World::Main => {
                if opts.returns == Returns::Ref || receiver_token.is_some() {
                    return Err(DriverError::Unsupported("MAIN world object handle"));
                }
                let expected_token = self.ensure_frame_doc_token(&frame, expected_doc).await?;
                let mut tagged_args = Vec::with_capacity(args.len());
                for arg in args {
                    match arg {
                        Arg::Undefined => tagged_args.push(json!({ "kind": "undefined" })),
                        Arg::Json(v) => tagged_args.push(json!({ "kind": "json", "value": v })),
                        Arg::Ref(_) => return Err(DriverError::Unsupported("MAIN world ref argument")),
                    }
                }
                let res = self
                    .shared
                    .transport
                    .send(
                        "frame.evalMain",
                        json!({
                            "tabId": self.shared.tab_id,
                            "frameId": raw_fid,
                            "isCall": true,
                            "code": function,
                            "args": tagged_args,
                            "awaitPromise": opts.await_promise,
                            "expectedDocToken": expected_token,
                        }),
                    )
                    .await;
                match res {
                    Ok(raw) => {
                        let value = self.shared.verify_frame_reply(
                            &frame,
                            expected_doc,
                            Some(expected_token.as_str()),
                            raw,
                        )?;
                        Ok(Ok(self.decode_eval(&frame, World::Main, expected_doc, value)))
                    }
                    Err(e) if e.code == "js_error" => Ok(Err(e.into_js_error())),
                    Err(e) => Err(e.into_driver_error()),
                }
            }
        }
    }

    pub(crate) async fn do_release(&self, refs: Vec<RemoteRef>) {
        let mut by_frame: HashMap<i64, Vec<String>> = HashMap::new();
        for r in refs {
            if r.world == World::Isolated
                && self.shared.current_doc(&r.frame) == Some(r.document)
                && let Ok(fid) = self.shared.parse_frame_id(&r.frame)
            {
                by_frame.entry(fid).or_default().push(r.token().to_string());
            }
        }
        for (fid, tokens) in by_frame {
            self.shared.transport.fire_and_forget(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": fid,
                    "action": "release",
                    "payload": { "tokens": tokens },
                }),
            );
        }
    }

    pub(crate) fn do_adopt(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef> {
        if node.world == world {
            return Ok(node.clone());
        }
        Err(DriverError::Unsupported("cross-world handle adoption"))
    }

    pub(crate) async fn do_frame_element(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
        self.shared.ensure_open()?;
        let target_raw = self.shared.parse_frame_id(frame)?;
        let (parent, url, name) = {
            let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let info = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let parent = info.parent.clone().ok_or(DriverError::Stale)?;
            (parent, info.url.clone(), info.name.clone())
        };
        let parent_raw = self.shared.parse_frame_id(&parent)?;
        let parent_doc = self.shared.current_doc(&parent).ok_or(DriverError::Stale)?;
        let expected_token = self.ensure_frame_doc_token(&parent, parent_doc).await?;
        let payload = json!({
            "frameId": target_raw,
            "url": url,
            "name": name,
            "expectedDocToken": expected_token,
        });
        let raw = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": parent_raw,
                    "action": "findFrameElement",
                    "payload": payload,
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        let res = self.shared.verify_frame_reply(&parent, parent_doc, Some(expected_token.as_str()), raw)?;
        match self.decode_eval(&parent, World::Isolated, parent_doc, res) {
            Evaluated::Node(r) | Evaluated::Object(r) => Ok(r),
            Evaluated::Json(_) => Err(DriverError::Stale),
        }
    }

    pub(crate) async fn do_content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        self.shared.ensure_open()?;
        if self.shared.current_doc(&node.frame) != Some(node.document) {
            return Err(DriverError::Stale);
        }
        let raw_fid = self.shared.parse_frame_id(&node.frame)?;
        let expected_token = self.shared.current_doc_token(&node.frame).ok_or(DriverError::Stale)?;
        let payload = json!({ "token": node.token(), "expectedDocToken": expected_token });
        let raw = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": raw_fid,
                    "action": "iframeInfo",
                    "payload": payload,
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        let info = self.shared.verify_frame_reply(&node.frame, node.document, Some(expected_token.as_str()), raw)?;
        if !info.get("isIframe").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        if let Some(child_raw) = info.get("frameId").and_then(Value::as_i64).filter(|&id| id >= 0) {
            let child_fid = self.shared.frame_id(child_raw);
            let known = self.shared.state.lock().unwrap_or_else(|p| p.into_inner()).frames.contains_key(&child_fid);
            if known {
                return Ok(Some(child_fid));
            }
            let frames = self.refresh_frames().await?;
            return Ok(frames.iter().any(|f| f.id == child_fid).then_some(child_fid));
        }
        let src = info.get("src").and_then(Value::as_str).unwrap_or("");
        let name = info.get("name").and_then(Value::as_str).unwrap_or("");
        Ok(self.resolve_child_frame(&node.frame, src, name).await)
    }

    pub(crate) fn do_set_files(&self, _input: &RemoteRef, _paths: &[PathBuf]) -> DriverResult<()> {
        Err(DriverError::Unsupported("native file upload"))
    }
}