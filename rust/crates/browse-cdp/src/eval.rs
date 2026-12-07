//! Isolated/main-world script evaluation, DOM handle adoption, frame element lookup, and JS error parsing.

use std::time::Duration;

use browse_core::{Arg, CallOptions, DocumentId, DriverError, DriverResult, Eval, Evaluated, FrameId, JsError, Realm, Receiver, RemoteRef, Returns, World};
use serde_json::{Value, json};

use crate::wire::map_cdp_error;
use crate::{CdpTabDriver, Shared, str_of};

pub(crate) fn world_name() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("__b{:x}", (nanos as u64) ^ (std::process::id() as u64).rotate_left(17))
}

impl Shared {
    pub(crate) async fn isolated_context(&self, frame: &FrameId) -> DriverResult<(i64, DocumentId, Option<String>)> {
        {
            let st = self.state.lock().unwrap();
            let entry = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let doc = entry.frame.document;
            if let Some(&ctx) = st.isolated_worlds.get(&(frame.clone(), doc)) {
                return Ok((ctx, doc, entry.session.clone()));
            }
        }
        let _guard = self.world_lock.lock().await;
        let (doc, session) = {
            let st = self.state.lock().unwrap();
            let entry = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let doc = entry.frame.document;
            if let Some(&ctx) = st.isolated_worlds.get(&(frame.clone(), doc)) {
                return Ok((ctx, doc, entry.session.clone()));
            }
            (doc, entry.session.clone())
        };
        let created = self
            .cdp
            .send(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame.as_str(),
                    "worldName": self.world_name,
                    "grantUniveralAccess": true,
                }),
                session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        let context_id = created["executionContextId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not create an isolated world for the frame".into()))?;
        let mut st = self.state.lock().unwrap();
        let current_doc = st.frames.get(frame).map(|e| e.frame.document);
        if current_doc != Some(doc) {
            return Err(DriverError::Stale);
        }
        st.isolated_worlds.insert((frame.clone(), doc), context_id);
        Ok((context_id, doc, session))
    }

    pub(crate) fn invalidate_isolated(&self, frame: &FrameId) {
        self.state
            .lock()
            .unwrap()
            .isolated_worlds
            .retain(|(f, _), _| f != frame);
    }

    pub(crate) fn invalidate_main_document(&self, frame: &FrameId) {
        self.state.lock().unwrap().main_documents.retain(|(f, _), _| f != frame);
    }

    /// Releases a remote object without waiting for Chrome's answer.
    fn release_later(&self, object_id: String, session: Option<String>) {
        let cdp = self.cdp.clone();
        tokio::spawn(async move {
            let _ = cdp.send("Runtime.releaseObject", json!({ "objectId": object_id }), session.as_deref()).await;
        });
    }

    /// The frame's main-world `document` object, the receiver of main-world calls; fetched once per document and kept
    /// (never released) until the frame's document changes or a call finds it stale.
    pub(crate) async fn main_world_document_object(&self, frame: &FrameId) -> DriverResult<(String, DocumentId, Option<String>)> {
        {
            let st = self.state.lock().unwrap();
            let entry = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let doc = entry.frame.document;
            if let Some(object_id) = st.main_documents.get(&(frame.clone(), doc)) {
                return Ok((object_id.clone(), doc, entry.session.clone()));
            }
        }
        let (ctx, doc, session) = self.isolated_context(frame).await?;
        let doc_res = self
            .cdp
            .send(
                "Runtime.evaluate",
                json!({ "expression": "document", "contextId": ctx }),
                session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        let iso_id = str_of(&doc_res["result"], "objectId");
        if iso_id.is_empty() {
            return Err(DriverError::Stale);
        }
        let described = self
            .cdp
            .send("DOM.describeNode", json!({ "objectId": iso_id }), session.as_deref())
            .await
            .map_err(map_cdp_error);
        self.release_later(iso_id, session.clone());
        let described = described?;
        let backend = described["node"]["backendNodeId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not describe the frame document".into()))?;
        let resolved = self
            .cdp
            .send("DOM.resolveNode", json!({ "backendNodeId": backend }), session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the frame document in main world".into()));
        }
        let mut st = self.state.lock().unwrap();
        if st.frames.get(frame).map(|e| e.frame.document) != Some(doc) {
            drop(st);
            self.release_later(object_id, session);
            return Err(DriverError::Stale);
        }
        // A concurrent call may have cached one first: keep that one and drop ours.
        if let Some(cached) = st.main_documents.get(&(frame.clone(), doc)) {
            let cached = cached.clone();
            drop(st);
            self.release_later(object_id, session.clone());
            return Ok((cached, doc, session));
        }
        st.main_documents.insert((frame.clone(), doc), object_id.clone());
        Ok((object_id, doc, session))
    }
}

impl CdpTabDriver {
    pub(crate) async fn eval_expression(&self, realm: &Realm, expression: &str, opts: CallOptions) -> Eval {
        self.shared.ensure_page_enabled().await?;
        let return_by_value = opts.returns == Returns::Json;
        match realm.world {
            World::Isolated => {
                let (ctx, doc, session) = self.shared.isolated_context(&realm.frame).await?;
                let mut params = json!({
                    "expression": expression,
                    "contextId": ctx,
                    "returnByValue": return_by_value,
                    "awaitPromise": opts.await_promise,
                });
                if opts.user_activation {
                    params["userGesture"] = json!(true);
                }
                let result = self
                    .shared
                    .cdp
                    .send("Runtime.evaluate", params, session.as_deref())
                    .await
                    .map_err(|e| {
                        let mapped = map_cdp_error(e);
                        if matches!(mapped, DriverError::Stale) {
                            self.shared.invalidate_isolated(&realm.frame);
                        }
                        mapped
                    })?;
                Ok(parse_eval_result(&result, &realm.frame, World::Isolated, doc, return_by_value))
            }
            World::Main => {
                let (doc_obj, doc, session) = self.shared.main_world_document_object(&realm.frame).await?;
                let declaration = format!("function () {{ return ({expression}); }}");
                let mut params = json!({
                    "functionDeclaration": declaration,
                    "objectId": doc_obj,
                    "returnByValue": return_by_value,
                    "awaitPromise": opts.await_promise,
                    // Previews walk getters and proxies in the page for data nothing reads.
                    "generatePreview": false,
                });
                if opts.user_activation {
                    params["userGesture"] = json!(true);
                }
                let result = self
                    .shared
                    .cdp
                    .send("Runtime.callFunctionOn", params, session.as_deref())
                    .await
                    .map_err(|e| {
                        let mapped = map_cdp_error(e);
                        if matches!(mapped, DriverError::Stale) {
                            self.shared.invalidate_main_document(&realm.frame);
                        }
                        mapped
                    })?;
                Ok(parse_eval_result(&result, &realm.frame, World::Main, doc, return_by_value))
            }
        }
    }

    pub(crate) async fn call_function(&self, on: &Receiver, function: &str, args: &[Arg], opts: CallOptions) -> Eval {
        self.shared.ensure_page_enabled().await?;
        let return_by_value = opts.returns == Returns::Json;
        let encoded_args: Vec<Value> = args
            .iter()
            .map(|arg| match arg {
                Arg::Json(v) => json!({ "value": v }),
                Arg::Ref(r) => json!({ "objectId": r.token() }),
                Arg::Undefined => json!({}),
            })
            .collect();
        let mut params = json!({
            "functionDeclaration": function,
            "arguments": encoded_args,
            "returnByValue": return_by_value,
            "awaitPromise": opts.await_promise,
            // Previews walk getters and proxies in the page for data nothing reads.
            "generatePreview": false,
        });
        if opts.user_activation {
            params["userGesture"] = json!(true);
        }

        let (frame, world, doc, session, main_document) = match on {
            Receiver::Ref(handle) => {
                params["objectId"] = json!(handle.token());
                let session = self.shared.session_for(&handle.frame);
                (handle.frame.clone(), handle.world, handle.document, session, false)
            }
            Receiver::Global(realm) => match realm.world {
                World::Isolated => {
                    let (ctx, doc, session) = self.shared.isolated_context(&realm.frame).await?;
                    params["executionContextId"] = json!(ctx);
                    (realm.frame.clone(), World::Isolated, doc, session, false)
                }
                World::Main => {
                    let (doc_obj, doc, session) = self.shared.main_world_document_object(&realm.frame).await?;
                    params["objectId"] = json!(doc_obj);
                    (realm.frame.clone(), World::Main, doc, session, true)
                }
            },
        };

        let result = self
            .shared
            .cdp
            .send("Runtime.callFunctionOn", params, session.as_deref())
            .await
            .map_err(|e| {
                let mapped = map_cdp_error(e);
                if matches!(mapped, DriverError::Stale) && world == World::Isolated {
                    self.shared.invalidate_isolated(&frame);
                }
                if matches!(mapped, DriverError::Stale) && main_document {
                    self.shared.invalidate_main_document(&frame);
                }
                mapped
            })?;
        Ok(parse_eval_result(&result, &frame, world, doc, return_by_value))
    }

    pub(crate) async fn release_refs(&self, refs: Vec<RemoteRef>) {
        if refs.is_empty() {
            return;
        }
        let mut set = tokio::task::JoinSet::new();
        for handle in refs {
            let cdp = self.shared.cdp.clone();
            let session = self.shared.session_for(&handle.frame);
            let id = handle.token().to_string();
            set.spawn(async move {
                let _ = cdp
                    .send("Runtime.releaseObject", json!({ "objectId": id }), session.as_deref())
                    .await;
            });
        }
        let _ = tokio::time::timeout(Duration::from_millis(400), async {
            while set.join_next().await.is_some() {}
        })
        .await;
        set.detach_all();
    }

    pub(crate) async fn adopt_node(&self, node: &RemoteRef, world: World) -> DriverResult<RemoteRef> {
        if node.world == world {
            return Ok(node.clone());
        }
        let session = self.shared.session_for(&node.frame);
        let described = self
            .shared
            .cdp
            .send("DOM.describeNode", json!({ "objectId": node.token() }), session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let backend = described["node"]["backendNodeId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not describe the node".into()))?;
        let mut params = json!({ "backendNodeId": backend });
        let doc = match world {
            World::Main => self.shared.document_for(&node.frame),
            World::Isolated => {
                let (ctx, doc, _) = self.shared.isolated_context(&node.frame).await?;
                params["executionContextId"] = json!(ctx);
                doc
            }
        };
        let resolved = self
            .shared
            .cdp
            .send("DOM.resolveNode", params, session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the node in the target world".into()));
        }
        Ok(RemoteRef::new(node.frame.clone(), world, doc, object_id))
    }

    pub(crate) async fn frame_element_ref(&self, frame: &FrameId) -> DriverResult<RemoteRef> {
        let (parent, parent_session) = {
            let st = self.shared.state.lock().unwrap();
            let entry = st.frames.get(frame).ok_or(DriverError::Stale)?;
            let parent = entry.frame.parent.clone().ok_or_else(|| {
                DriverError::Protocol("The main frame has no owner element.".into())
            })?;
            let parent_entry = st.frames.get(&parent).ok_or(DriverError::Stale)?;
            (parent, parent_entry.session.clone())
        };
        let owner = self
            .shared
            .cdp
            .send(
                "DOM.getFrameOwner",
                json!({ "frameId": frame.as_str() }),
                parent_session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        let backend = owner["backendNodeId"]
            .as_i64()
            .ok_or_else(|| DriverError::Protocol("Chrome did not report the iframe element".into()))?;
        let (ctx, doc, _) = self.shared.isolated_context(&parent).await?;
        let resolved = self
            .shared
            .cdp
            .send(
                "DOM.resolveNode",
                json!({ "backendNodeId": backend, "executionContextId": ctx }),
                parent_session.as_deref(),
            )
            .await
            .map_err(map_cdp_error)?;
        let object_id = str_of(&resolved["object"], "objectId");
        if object_id.is_empty() {
            return Err(DriverError::Protocol("Chrome could not resolve the iframe element".into()));
        }
        Ok(RemoteRef::new(parent, World::Isolated, doc, object_id))
    }

    pub(crate) async fn content_frame_id(&self, node: &RemoteRef) -> DriverResult<Option<FrameId>> {
        let session = self.shared.session_for(&node.frame);
        let described = self
            .shared
            .cdp
            .send("DOM.describeNode", json!({ "objectId": node.token() }), session.as_deref())
            .await
            .map_err(map_cdp_error)?;
        let frame_id = str_of(&described["node"], "frameId");
        Ok((!frame_id.is_empty()).then(|| FrameId::from(frame_id)))
    }
}

fn parse_eval_result(
    value: &Value,
    frame: &FrameId,
    world: World,
    doc: DocumentId,
    return_by_value: bool,
) -> Result<Evaluated, Box<JsError>> {
    if let Some(details) = value.get("exceptionDetails") {
        return Err(Box::new(parse_js_error(details)));
    }
    let result = &value["result"];
    if !return_by_value
        && let Some(object_id) = result.get("objectId").and_then(Value::as_str)
        && !object_id.is_empty()
    {
        let handle = RemoteRef::new(frame.clone(), world, doc, object_id);
        return if result.get("subtype").and_then(Value::as_str) == Some("node") {
            Ok(Evaluated::Node(handle))
        } else {
            Ok(Evaluated::Object(handle))
        };
    }
    Ok(Evaluated::Json(result.get("value").cloned().unwrap_or(Value::Null)))
}

fn parse_js_error(details: &Value) -> JsError {
    let exception = &details["exception"];
    let class_name = exception.get("className").and_then(Value::as_str).map(str::to_string);
    let subtype = exception.get("subtype").and_then(Value::as_str);
    let description = exception.get("description").and_then(Value::as_str);
    let is_error = subtype == Some("error") || class_name.as_deref().is_some_and(|c| c.ends_with("Error"));

    let message = if is_error {
        let raw = description
            .map(str::to_string)
            .or_else(|| exception.get("value").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| str_of(details, "text"));
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim_start().starts_with("at ")).collect();
        let joined = lines.join("\n");
        let stripped = joined.strip_prefix("Uncaught ").unwrap_or(&joined).to_string();
        if stripped.is_empty() { "the page threw an exception".into() } else { stripped }
    } else if let Some(value) = exception.get("value") {
        format!("threw {}", serde_json::to_string(value).unwrap_or_default())
    } else if let Some(unserializable) = exception.get("unserializableValue").and_then(Value::as_str) {
        format!("threw {unserializable}")
    } else if exception.get("type").and_then(Value::as_str) == Some("undefined") {
        "threw undefined".into()
    } else if let Some(preview) = exception.pointer("/preview/properties").and_then(Value::as_array) {
        let fields: Vec<String> = preview
            .iter()
            .map(|p| format!("{}: {}", str_of(p, "name"), str_of(p, "value")))
            .collect();
        format!("threw {} {{ {} }}", class_name.as_deref().unwrap_or("Object"), fields.join(", "))
    } else {
        format!("threw {}", description.unwrap_or("a value"))
    };

    let stack = description.map(str::to_string);
    // A SyntaxError thrown while the code ran (JSON.parse, eval) has stack frames, even without a stackTrace (which
    // Chrome only reports with Runtime enabled); one from compiling the function has neither.
    let has_stack_trace = !details["stackTrace"].is_null() || description.is_some_and(|d| d.lines().any(|line| line.trim_start().starts_with("at ")));
    let is_compile_syntax_error = class_name.as_deref() == Some("SyntaxError") && !has_stack_trace;

    JsError {
        name: class_name,
        message,
        stack,
        thrown: exception.get("value").cloned(),
        url: details.get("url").and_then(Value::as_str).map(str::to_string),
        line: details.get("lineNumber").and_then(Value::as_i64),
        column: details.get("columnNumber").and_then(Value::as_i64),
        is_compile_syntax_error,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use crate::{Cdp, CdpError, CdpEvent};
    use tokio::sync::broadcast;

    use super::*;

    /// One main frame; records every command, and fails the next `Runtime.callFunctionOn` as stale when asked.
    #[derive(Default)]
    struct FakeCdp {
        sent: Mutex<Vec<String>>,
        resolved: Mutex<u32>,
        stale_next: Mutex<bool>,
    }

    #[async_trait]
    impl Cdp for FakeCdp {
        async fn send(&self, method: &str, _: Value, _: Option<&str>) -> Result<Value, CdpError> {
            self.sent.lock().unwrap().push(method.to_string());
            Ok(match method {
                "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "F", "loaderId": "L", "url": "about:blank" } } }),
                "Page.createIsolatedWorld" => json!({ "executionContextId": 7 }),
                "Runtime.evaluate" => json!({ "result": { "objectId": "iso-doc" } }),
                "DOM.describeNode" => json!({ "node": { "backendNodeId": 1 } }),
                "DOM.resolveNode" => {
                    let mut n = self.resolved.lock().unwrap();
                    *n += 1;
                    json!({ "object": { "objectId": format!("main-doc-{n}") } })
                }
                "Runtime.callFunctionOn" if std::mem::take(&mut *self.stale_next.lock().unwrap()) => {
                    return Err(CdpError::Protocol("Could not find object with given id".into()));
                }
                "Runtime.callFunctionOn" => json!({ "result": { "type": "number", "value": 1 } }),
                _ => json!({}),
            })
        }
        fn events(&self) -> broadcast::Receiver<CdpEvent> {
            broadcast::channel(1).1
        }
    }

    impl FakeCdp {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn main_world_calls_reuse_the_document_until_it_goes_stale() {
        let cdp = Arc::new(FakeCdp::default());
        let driver = CdpTabDriver::new(cdp.clone());
        let main = Receiver::Global(Realm { frame: FrameId::from("F"), world: World::Main });
        let opts = CallOptions { returns: Returns::Json, await_promise: true, user_activation: false };
        assert!(driver.call_function(&main, "function () { return 1 }", &[], opts).await.unwrap().is_ok());
        cdp.take();
        assert!(driver.call_function(&main, "function () { return 1 }", &[], opts).await.unwrap().is_ok());
        assert!(driver.eval_expression(&Realm { frame: FrameId::from("F"), world: World::Main }, "1", opts).await.unwrap().is_ok());
        assert_eq!(cdp.take(), ["Runtime.callFunctionOn", "Runtime.callFunctionOn"], "a warm main-world call is one command");

        *cdp.stale_next.lock().unwrap() = true;
        assert!(matches!(driver.call_function(&main, "function () {}", &[], opts).await, Err(DriverError::Stale)));
        cdp.take();
        assert!(driver.call_function(&main, "function () { return 1 }", &[], opts).await.unwrap().is_ok());
        let sent = cdp.take();
        assert!(sent.contains(&"DOM.resolveNode".to_string()), "a stale document is fetched again: {sent:?}");
        assert_eq!(*cdp.resolved.lock().unwrap(), 2);
    }

    #[test]
    fn only_a_syntax_error_from_compiling_counts_as_one() {
        let compile = json!({ "exception": { "className": "SyntaxError", "subtype": "error", "description": "SyntaxError: Unexpected token '*'" }, "lineNumber": 3, "columnNumber": 3 });
        assert!(parse_js_error(&compile).is_compile_syntax_error);
        // Without Runtime enabled, Chrome sends no stackTrace for an error thrown while the code ran.
        let thrown = json!({ "exception": { "className": "SyntaxError", "subtype": "error", "description": "SyntaxError: Unexpected end of JSON input\n    at JSON.parse (<anonymous>)\n    at <anonymous>:4:6" } });
        assert!(!parse_js_error(&thrown).is_compile_syntax_error);
    }
}
