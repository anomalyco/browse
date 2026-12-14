//! Script evaluation, handle lifecycle, and frame element lookups for `FfExtTabDriver`.

use std::collections::HashMap;
use std::path::PathBuf;

use browse_core::{
    Arg, CallOptions, DriverError, DriverResult, Eval, Evaluated, FrameId, Realm, Receiver, RemoteRef, Returns, World,
};
use serde_json::{Value, json};

use crate::tab::FfExtTabDriver;
use crate::transport::RpcError;

impl FfExtTabDriver {
    pub(crate) async fn do_evaluate(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.shared.ensure_open()?;
        let raw_fid = self.shared.parse_frame_id(&realm.frame)?;
        let doc = self.shared.current_doc(&realm.frame).ok_or(DriverError::Stale)?;

        match realm.world {
            World::Isolated => {
                // Intercept browse's own bundled helpers script so the 110 KB setup source never crosses the wire
                // or gets `eval`-ed from RPC; the content script instantiates its pre-bundled `helpers-bundle.js`.
                let (action, payload) = if opts.returns == Returns::Ref && expression == browse_page::helpers_source() {
                    ("installHelpers", json!({}))
                } else {
                    (
                        "evaluate",
                        json!({
                            "expression": expression,
                            "returnsRef": opts.returns == Returns::Ref,
                            "awaitPromise": opts.await_promise,
                        }),
                    )
                };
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
                    Ok(value) => {
                        if self.shared.current_doc(&realm.frame) != Some(doc) {
                            return Err(DriverError::Stale);
                        }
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
                        }),
                    )
                    .await;
                match res {
                    Ok(value) => Ok(Ok(self.decode_eval(&realm.frame, World::Main, doc, value))),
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
                let mut encoded_args = Vec::with_capacity(args.len());
                for arg in args {
                    match arg {
                        Arg::Undefined => encoded_args.push(json!({ "kind": "undefined" })),
                        Arg::Json(v) => encoded_args.push(json!({ "kind": "json", "value": v })),
                        Arg::Ref(r) => {
                            if r.frame != frame || r.document != expected_doc {
                                return Err(DriverError::Stale);
                            }
                            encoded_args.push(json!({ "kind": "ref", "token": r.token() }));
                        }
                    }
                }
                let res = self
                    .shared
                    .transport
                    .send(
                        "frame.rpc",
                        json!({
                            "tabId": self.shared.tab_id,
                            "frameId": raw_fid,
                            "action": "call",
                            "payload": {
                                "receiverToken": receiver_token,
                                "functionDecl": function,
                                "args": encoded_args,
                                "returnsRef": opts.returns == Returns::Ref,
                                "awaitPromise": opts.await_promise,
                            }
                        }),
                    )
                    .await;
                match res {
                    Ok(value) => {
                        if self.shared.current_doc(&frame) != Some(expected_doc) {
                            return Err(DriverError::Stale);
                        }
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
                let mut json_args = Vec::with_capacity(args.len());
                for arg in args {
                    match arg {
                        Arg::Undefined => json_args.push(Value::Null),
                        Arg::Json(v) => json_args.push(v.clone()),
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
                            "args": json_args,
                            "awaitPromise": opts.await_promise,
                        }),
                    )
                    .await;
                match res {
                    Ok(value) => Ok(Ok(self.decode_eval(&frame, World::Main, expected_doc, value))),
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
        let (parent, url, name) = {
            let st = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let info = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let parent = info.parent.clone().ok_or(DriverError::Stale)?;
            (parent, info.url.clone(), info.name.clone())
        };
        let parent_raw = self.shared.parse_frame_id(&parent)?;
        let parent_doc = self.shared.current_doc(&parent).ok_or(DriverError::Stale)?;
        let res = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": parent_raw,
                    "action": "findFrameElement",
                    "payload": { "url": url, "name": name },
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        match self.decode_eval(&parent, World::Isolated, parent_doc, res) {
            Evaluated::Node(r) | Evaluated::Object(r) => Ok(r),
            Evaluated::Json(_) => Err(DriverError::Stale),
        }
    }

    pub(crate) async fn do_content_frame(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        self.shared.ensure_open()?;
        let raw_fid = self.shared.parse_frame_id(&node.frame)?;
        let info = self
            .shared
            .transport
            .send(
                "frame.rpc",
                json!({
                    "tabId": self.shared.tab_id,
                    "frameId": raw_fid,
                    "action": "iframeInfo",
                    "payload": { "token": node.token() },
                }),
            )
            .await
            .map_err(RpcError::into_driver_error)?;
        if !info.get("isIframe").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(None);
        }
        let src = info.get("src").and_then(Value::as_str).unwrap_or("");
        let name = info.get("name").and_then(Value::as_str).unwrap_or("");
        Ok(self.resolve_child_frame(&node.frame, src, name).await)
    }

    pub(crate) fn do_set_files(&self, _input: &RemoteRef, _paths: &[PathBuf]) -> DriverResult<()> {
        Err(DriverError::Unsupported("native file upload"))
    }
}